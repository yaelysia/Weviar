use std::collections::BTreeMap;
use base64::{engine::general_purpose::STANDARD, Engine};
use weviar_core::{identity::{MemberRef, NativeAccess, Profile, SigningIdentity, verify},
    ledger::{Change, Checkpoint, Instance, Proof, Signed}};

// Fixed v1 bytes and signature, produced independently from a synthetic seed.
// This is deliberately not a round-trip-only assertion: changing both serde
// paths must not silently change a historical checkpoint's digest or signature.
const V1_CHECKPOINT: &str = r#"{"domain":"","parents":[],"actor":{"member":"ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c","incarnation":"22222222222222222222222222222222"},"change":{"create":{"endpoint":"1111111111111111111111111111111111111111111111111111111111111111","member":"ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c","incarnation":"22222222222222222222222222222222","ssh_user":"fixture","public_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMD","host_keys":["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE"],"name":"fixture"}}}"#;
const V1_ID: &str = "f58081f6d60756afe38f10db13a728e9c4d6907b120f69900431e737a78d5d8a";
const V1_SIGNATURE: &str = "eDrTNtR4eQjwCuhGXDKC7+PCy0b0SqGqpm2GE/hveew/usL2cC0Q0W7/YyyTlRjm4mcAyV4PCWGqRws0XHSpDA==";

#[test]
fn token_bytes_keep_leading_zeroes_and_lowercase_only() {
    use weviar_core::identity::{hex, hex_id, random_hex};
    let bytes: Vec<_> = (0..=255).collect();
    assert_eq!(hex(&bytes), bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
    assert!(hex_id(&random_hex::<16>().unwrap(), 32));
    assert!(!hex_id("00aF", 4) && !hex_id("0a", 4) && !hex_id("０a", 4));
}

fn legacy() -> (Proof, Profile, SigningIdentity) {
    let checkpoint: Checkpoint = serde_json::from_str(V1_CHECKPOINT).unwrap();
    let Change::Create(profile) = &checkpoint.change else { panic!("fixture") };
    let profile = profile.clone();
    let signed = Signed { checkpoint, signature: V1_SIGNATURE.into() };
    let proof = Proof {version:1,domain:V1_ID.into(),entries:BTreeMap::from([(V1_ID.into(),signed)])};
    (proof, profile, SigningIdentity::from_seed(&[7;32]).unwrap())
}

fn native_access() -> NativeAccess {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
    let key=KeyPair::generate().unwrap();
    let mut params=CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca=IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages=vec![KeyUsagePurpose::KeyCertSign,KeyUsagePurpose::DigitalSignature];
    let ca=params.self_signed(&key).unwrap();
    NativeAccess {protocol:1,ca_der:STANDARD.encode(ca.der())}
}

fn mobile(seed:u8, endpoint:u8, incarnation:u8) -> (Profile,SigningIdentity) {
    let signer=SigningIdentity::from_seed(&[seed;32]).unwrap();
    let member=MemberRef {endpoint:format!("{endpoint:02x}").repeat(32),member:signer.member(),
        incarnation:format!("{incarnation:02x}").repeat(16)};
    (Profile::native(member,"mobile fixture".into(),native_access()).unwrap(),signer)
}

#[test]
fn v1_canonical_checkpoint_and_signature_are_unchanged() {
    let (proof,profile,_) = legacy();
    let entry=&proof.entries[V1_ID];
    assert_eq!(serde_json::to_string(&entry.checkpoint).unwrap(),V1_CHECKPOINT);
    assert_eq!(entry.id().unwrap(),V1_ID);
    assert_eq!(proof.verify().unwrap().active(),vec![profile.clone()]);
    let mut old=serde_json::to_value(&profile).unwrap();
    old["control_port"]=18769.into();
    let same:Profile=serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_vec(&same).unwrap(),serde_json::to_vec(&profile).unwrap());
    old["unexpected"]=true.into();
    assert!(serde_json::from_value::<Profile>(old).is_err());
}

#[test]
fn desktop_ca_upgrade_preserves_history_and_admits_a_member_without_ssh() {
    let (legacy,desktop,signer)=legacy();
    let old_bytes=serde_json::to_vec(&legacy.entries[V1_ID]).unwrap();
    let access=native_access();
    let upgraded=legacy.changed(&MemberRef::from(&desktop),Change::NativeAccess(access.clone()),&signer).unwrap();
    assert_eq!(upgraded.version,2);
    assert_eq!(upgraded.domain,legacy.domain);
    assert_eq!(serde_json::to_vec(&upgraded.entries[V1_ID]).unwrap(),old_bytes);
    let effective=upgraded.verify().unwrap().active().pop().unwrap();
    assert_eq!(effective.ssh_access,desktop.ssh_access);
    assert_eq!(effective.native_access,Some(access));
    let mut downgraded=upgraded.clone();
    downgraded.version=1;
    assert!(downgraded.verify().is_err());
    let (phone,_) = mobile(8,8,8);
    let joined=upgraded.changed(&MemberRef::from(&desktop),Change::Include(phone.clone()),&signer).unwrap();
    let restored:Proof=serde_json::from_slice(&serde_json::to_vec(&joined).unwrap()).unwrap();
    assert!(restored.verify().unwrap().active().contains(&phone));
    assert!(phone.ssh_access.is_none());
    assert!(!serde_json::to_string(&phone).unwrap().contains("ssh_user"));
    assert!(serde_json::to_value(&phone).unwrap().get("ssh_access").is_none());
}

#[test]
fn native_ca_is_fixed_for_the_current_member_incarnation() {
    let (legacy,desktop,signer)=legacy();
    let first=native_access();
    let changed=legacy.changed(&MemberRef::from(&desktop),Change::NativeAccess(first),&signer).unwrap();
    assert!(changed.changed(&MemberRef::from(&desktop),Change::NativeAccess(native_access()),&signer).is_err());
    let (phone,phone_signer)=mobile(9,9,9);
    let joined=changed.changed(&MemberRef::from(&desktop),Change::Include(phone.clone()),&signer).unwrap();
    assert!(joined.changed(&MemberRef::from(&phone),Change::NativeAccess(native_access()),&signer).is_err());
    let removed=joined.changed(&MemberRef::from(&desktop),Change::Remove(Instance::from(&phone)),&signer).unwrap();
    assert!(!removed.verify().unwrap().active().contains(&phone));
    assert!(removed.changed(&MemberRef::from(&phone),Change::NativeAccess(phone.native_access.clone().unwrap()),&phone_signer).is_err());
    let mut replay=removed.clone();
    replay.union(&joined).unwrap();
    assert!(!replay.verify().unwrap().active().contains(&phone));
}

#[test]
fn concurrent_ca_conflict_does_not_block_an_unrelated_members_retirement() {
    let (legacy,desktop,signer)=legacy();
    let (other,other_signer)=mobile(10,10,10);
    let base=legacy.changed(&MemberRef::from(&desktop),Change::Include(other.clone()),&signer).unwrap();
    let first=native_access();
    let second=native_access();
    let a=base.changed(&MemberRef::from(&desktop),Change::NativeAccess(first.clone()),&signer).unwrap();
    let b=base.changed(&MemberRef::from(&desktop),Change::NativeAccess(second.clone()),&signer).unwrap();
    let mut union=a;
    union.union(&b).unwrap();
    let view=union.verify().unwrap();
    assert_eq!(view.active(),vec![other.clone()]);
    assert_eq!(view.conflicted().len(),1);
    let retired=union.changed(&MemberRef::from(&other),Change::Remove(Instance::from(&desktop)),&other_signer).unwrap();
    assert_eq!(retired.verify().unwrap().active(),vec![other.clone()]);
    let (mut replacement,_)=mobile(12,12,12);
    for old_access in [first,second] {
        replacement.native_access=Some(old_access);
        assert!(retired.changed(&MemberRef::from(&other),Change::Include(replacement.clone()),&other_signer).is_err());
    }
}

#[test]
fn concurrent_members_cannot_share_a_ca_key_under_different_certificates() {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
    let key=KeyPair::generate().unwrap();
    let issue=|serial:u64| {
        let mut p=CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca=IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages=vec![KeyUsagePurpose::KeyCertSign,KeyUsagePurpose::DigitalSignature];
        p.serial_number=Some(serial.into());
        NativeAccess {protocol:1,ca_der:STANDARD.encode(p.self_signed(&key).unwrap().der())}
    };
    let (base,desktop,signer)=legacy();
    let (mut first,_)=mobile(13,13,13);
    let (mut second,_)=mobile(14,14,14);
    first.native_access=Some(issue(1));
    second.native_access=Some(issue(2));
    assert_ne!(first.native_access,second.native_access);
    assert_eq!(first.native_access.as_ref().unwrap().ca_key_id().unwrap(),second.native_access.as_ref().unwrap().ca_key_id().unwrap());
    let mut a=base.changed(&MemberRef::from(&desktop),Change::Include(first),&signer).unwrap();
    let b=base.changed(&MemberRef::from(&desktop),Change::Include(second),&signer).unwrap();
    a.union(&b).unwrap();
    let view=a.verify().unwrap();
    assert_eq!(view.active(),vec![desktop]);
    assert_eq!(view.conflicted().len(),2);
}

#[test]
fn native_identity_can_create_a_domain_and_reload_its_signing_seed() {
    let (phone,signer)=mobile(11,11,11);
    let loaded=SigningIdentity::from_seed(&signer.seed()).unwrap();
    assert_eq!(loaded.member(),phone.member);
    let signature=loaded.sign(b"member handshake fixture");
    verify(&phone.member,b"member handshake fixture",&signature).unwrap();
    assert!(verify(&phone.member,b"different handshake",&signature).is_err());
    assert!(SigningIdentity::from_seed(&[0;31]).is_err());
    let domain=Proof::create(phone.clone(),&loaded).unwrap();
    assert_eq!(domain.version,2);
    assert_eq!(domain.verify().unwrap().active(),vec![phone]);
}
