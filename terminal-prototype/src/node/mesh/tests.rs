use super::*;
use weviar_core::identity::hash;
use serde_json::json;

use super::fixture::key;

fn participant(state:&Path, endpoint:u8, generation:u8)->Profile {
    let incarnation=hex(&[generation;16]);
    let member=if current_profile(state).unwrap().is_some_and(|p|p.incarnation!=incarnation) {
        let pk8=Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key=Ed25519KeyPair::from_pkcs8(pk8.as_ref()).unwrap();
        let member=hex(key.public_key().as_ref());
        durable_replace(&signing_path(state,&member).unwrap(),pk8.as_ref()).unwrap();
        member
    } else {local_member(state).unwrap()};
    let p=Profile{
        endpoint:hex(&[endpoint;32]),member,incarnation,
        ssh_access:Some(SshAccess {user:"fixture".into(),control_port:18769, public_key:key(endpoint.wrapping_add(generation)),
            host_keys:vec![key(endpoint)]}), native_access:None, name:format!("fixture-{endpoint}"),
    };
    super::super::write_json(&directory(state).join("profile.json"),&json!(p)).unwrap();
    p
}

#[test]
fn wire_snapshot_preserves_v1_digest_and_shares_the_encoded_value() {
    let a = tempfile::tempdir().unwrap();
    let p = participant(a.path(), 9, 1);
    create(a.path(), &p).unwrap();
    let proof = decode(&export(a.path()).unwrap()).unwrap();
    let old_value = serde_json::to_value(&proof).unwrap();
    let snapshot = checked(proof).unwrap();
    let copies = std::thread::scope(|scope| {
        let threads = (0..8).map(|_| scope.spawn(|| snapshot.wire().unwrap())).collect::<Vec<_>>();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect::<Vec<_>>()
    });
    let first = &copies[0];
    assert!(copies.iter().all(|next| Arc::ptr_eq(&first.value, &next.value)));
    assert!(copies.iter().all(|next| Arc::ptr_eq(&first.view, &next.view)));
    assert_eq!(*first.value, old_value);
    assert_eq!(first.digest, hash(&serde_json::to_vec(&old_value).unwrap()));
    let history = history_of(&snapshot);
    assert_eq!(history, &[p]);
    assert!(std::ptr::eq(history, history_of(&snapshot)));
}

#[test]
fn cached_roster_allows_atomic_replacement_and_reads_the_new_proof() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let pa = participant(a.path(), 10, 1);
    let pb = participant(b.path(), 20, 1);
    seed(a.path(), &pa).unwrap();
    seed(b.path(), &pb).unwrap();

    let consent = migration_consent(b.path(), &domain(a.path()).unwrap().unwrap()).unwrap();
    assert_eq!(active(a.path()).unwrap(), vec![pa.clone()]);
    unify_migration(a.path(), &consent, &pb.endpoint).unwrap();
    let roster = active(a.path()).unwrap();
    assert_eq!(roster.len(), 2);
    assert!(roster.contains(&pa) && roster.contains(&pb));
    let before=export_snapshot(a.path()).unwrap();
    retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
    let after=export_snapshot(a.path()).unwrap();
    assert_ne!(before.digest,after.digest);
    assert!(!Arc::ptr_eq(&before.view,&after.view));
    assert!(before.view.active().contains(&pb));
    assert!(!after.view.active().contains(&pb));
}

#[test]
fn offline_roster_is_portable_and_old_retirement_does_not_revoke_rejoin() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),10,1);
    let pb=participant(b.path(),20,1);
    let pc=participant(c.path(),30,1);
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    admit(a.path(),&pc).unwrap();
    let admission=export(a.path()).unwrap();
    adopt(c.path(),&admission,&pc).unwrap();
    // Only B and C are available. No direct SSH trust or original issuer
    // is needed to validate the transferable state.
    assert_eq!(preview(b.path(),&export(c.path()).unwrap()).unwrap().len(),3);
    merge(b.path(),&export(c.path()).unwrap()).unwrap();
    retire(b.path(),&pc.endpoint,&pc.incarnation).unwrap();
    let withdrawal=removal_proof(b.path(),&pc).unwrap().unwrap();
    assert!(verify_departure(&withdrawal, &[&pa, &pc], false).unwrap());
    assert!(!verify_departure(&withdrawal, &[&pa, &pb], false).unwrap());
    assert!(!verify_departure(&withdrawal, &[&pc], true).unwrap());
    assert!(self_departure_proof(b.path(),&pc).unwrap().is_none());
    merge(c.path(),&withdrawal).unwrap();
    assert!(!active(c.path()).unwrap().contains(&pc));
    merge(c.path(),&admission).unwrap();
    let old_signature=sign(c.path(),b"session").unwrap();
    let new_pc=participant(c.path(),30,2);
    assert!(!verify_departure(&withdrawal, &[&new_pc], false).unwrap());
    assert_ne!(new_pc.member,pc.member);
    assert!(verify(&new_pc.member,b"session",&old_signature).is_err());
    let mut old_control=new_pc.clone();
    old_control.member=pc.member.clone();
    assert!(admission_offer(b.path(),&pb,&old_control).is_err());
    let mut old_login=new_pc.clone();
    old_login.ssh_access.as_mut().unwrap().public_key=pc.ssh().unwrap().public_key.clone();
    assert!(admission_offer(b.path(),&pb,&old_login).is_err());
    admit(b.path(),&new_pc).unwrap();
    adopt(c.path(),&export(b.path()).unwrap(),&new_pc).unwrap();
    merge(c.path(),&withdrawal).unwrap();
    assert!(active(c.path()).unwrap().contains(&new_pc));
    assert!(!active(c.path()).unwrap().contains(&pc));
    assert!(retire(b.path(),&new_pc.endpoint,&pc.incarnation).is_ok());
    assert!(active(b.path()).unwrap().contains(&new_pc));
    retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
    merge(c.path(),&export(b.path()).unwrap()).unwrap();
    assert!(active(c.path()).unwrap().contains(&new_pc));
    assert!(!active(c.path()).unwrap().contains(&pa));
}

#[test]
fn provisional_admission_does_not_grant_access_until_committed() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    create(a.path(),&pa).unwrap();
    let before=export(a.path()).unwrap();
    let offer=admission_offer(a.path(),&pa,&pb).unwrap();
    assert_eq!(export(a.path()).unwrap(),before);
    assert!(!active(a.path()).unwrap().contains(&pb));
    adopt(b.path(),&offer,&pb).unwrap();
    merge(a.path(),&export(b.path()).unwrap()).unwrap();
    assert!(active(a.path()).unwrap().contains(&pb));
    retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
    merge(a.path(),&export(b.path()).unwrap()).unwrap();
    assert!(admission_offer(a.path(),&pa,&pb).is_err());
}

#[test]
fn changed_control_port_reaches_offline_member_and_keeps_key_identity() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    let previous=export(b.path()).unwrap();
    assert!(update_control_port(a.path(),19876).unwrap());
    assert!(!update_control_port(a.path(),19876).unwrap());
    let local=current_profile(a.path()).unwrap().unwrap();
    assert!(local.same_enrollment(&pa));
    assert_eq!(local.ssh().unwrap().control_port,19876);
    merge(b.path(),&export(a.path()).unwrap()).unwrap();
    merge(a.path(),&previous).unwrap();
    for state in [a.path(),b.path()] {
        let changed=last_profile(state,&pa.endpoint).unwrap().unwrap();
        assert_eq!(changed.ssh().unwrap().control_port,19876);
        assert_eq!(changed.ssh().unwrap().public_key,pa.ssh().unwrap().public_key);
        assert_eq!(changed.ssh().unwrap().host_keys,pa.ssh().unwrap().host_keys);
    }
}

#[test]
fn independent_withdrawals_survive_offline_merge_and_remain_portable() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    let pc=participant(c.path(),3,1);
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    admit(a.path(),&pc).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    adopt(c.path(),&export(a.path()).unwrap(),&pc).unwrap();
    retire(b.path(),&pc.endpoint,&pc.incarnation).unwrap();
    retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
    let left=export(b.path()).unwrap();
    let right=export(a.path()).unwrap();
    merge(b.path(),&right).unwrap();
    merge(a.path(),&left).unwrap();
    for state in [a.path(),b.path()] {
        assert_eq!(active(state).unwrap(),vec![pa.clone()]);
        let removal=removal_proof(state,&pc).unwrap().unwrap();
        assert!(verify_removal(&removal,&pc).unwrap());
        merge(c.path(),&removal).unwrap();
        assert!(!active(c.path()).unwrap().contains(&pc));
    }
}

#[test]
fn ordinary_capacity_preserves_retirement_and_offline_delivery() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    let pc=participant(c.path(),3,1);
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    let mut full=decode(&export(a.path()).unwrap()).unwrap();
    let mut parents=full.heads();
    let members=BTreeSet::from([Instance::from(&pa),Instance::from(&pb)]);
    while full.entries.len()<ledger::CHANGE_LIMIT {
        let receipt=signed(a.path(),Checkpoint {domain:full.domain.clone(),
            parents,actor:Instance::from(&pa),change:Change::Confirm {members:members.clone()}}).unwrap();
        let id=receipt.id().unwrap();
        full.entries.insert(id.clone(),receipt);
        parents=BTreeSet::from([id]);
    }
    save(a.path(),&full).unwrap();
    let published=export(a.path()).unwrap();
    adopt(b.path(),&published,&pb).unwrap();
    assert_eq!(export(b.path()).unwrap(),published);
    // A change independently signed against the penultimate slot must
    // still merge, even though the union now exceeds the issuance limit.
    let mut other=full.clone();
    let tip=other.heads().into_iter().next().unwrap();
    other.entries.remove(&tip);
    let event=signed(b.path(),Checkpoint{domain:other.domain.clone(),parents:other.heads(),
        actor:Instance::from(&pb),change:Change::ControlPort(20817)}).unwrap();
    other.entries.insert(event.id().unwrap(),event);
    merge(a.path(),&serde_json::to_value(other).unwrap()).unwrap();
    assert_eq!(active(a.path()).unwrap().iter().find(|p|p.member==pb.member).unwrap().ssh().unwrap().control_port,20817);
    assert!(admission_offer(a.path(),&pa,&pc).is_err());
    retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
    let proof=removal_proof(a.path(),&pb).unwrap().unwrap();
    assert!(verify_removal(&proof,&pb).unwrap());
    merge(b.path(),&proof).unwrap();
    assert_eq!(active(b.path()).unwrap(),vec![pa]);
}

#[test]
fn conflicting_enrollments_are_visible_for_recovery_without_granting_access() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();
    let d=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    let pc=participant(c.path(),3,1);
    let mut pd=participant(d.path(),4,2);
    pd.endpoint=pc.endpoint.clone();
    pd.incarnation=pc.incarnation.clone();
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    admit(a.path(),&pc).unwrap();
    admit(b.path(),&pd).unwrap();
    merge(a.path(),&export(b.path()).unwrap()).unwrap();
    let (_,live,_,conflicts)=roster(a.path()).unwrap().unwrap();
    assert!(conflicts.contains(&pc) && conflicts.contains(&pd));
    assert!(!live.contains(&pc) && !live.contains(&pd));
    assert!(retire(a.path(),&pd.endpoint,&pd.incarnation).is_err());
    retire_with_member(a.path(),&pd.endpoint,&pd.incarnation,Some(&pd.member)).unwrap();
    let (_,live,_,conflicts)=roster(a.path()).unwrap().unwrap();
    assert!(conflicts.is_empty());
    assert!(live.contains(&pc) && !live.contains(&pd));
}

#[test]
fn full_host_key_wire_structure_is_checked_before_pinning() {
    let short=b"\0\0\0\x07ssh-rsaX";
    assert!(!key_line(&format!("ssh-rsa {}",STANDARD.encode(short)),false));
    let rsa=b"\0\0\0\x07ssh-rsa\0\0\0\x03\x01\x00\x01\0\0\0\x02\0\x90";
    assert!(key_line(&format!("ssh-rsa {}",STANDARD.encode(rsa)),false));
    assert!(!key_line(&format!("ssh-rsa {}",STANDARD.encode(rsa)),true));
    let mut trailing=rsa.to_vec();
    trailing.push(0);
    assert!(!key_line(&format!("ssh-rsa {}",STANDARD.encode(trailing)),false));
}

#[test]
fn ended_receipt_only_authenticates_the_withdrawn_generation() {
    let a=tempfile::tempdir().unwrap();
    let p=participant(a.path(),1,1);
    create(a.path(),&p).unwrap();
    assert!(ended_receipt(a.path(),&p.endpoint,&p.member,&p.incarnation).unwrap().is_none());
    retire(a.path(),&p.endpoint,&p.incarnation).unwrap();
    let proof=self_departure_proof(a.path(),&p).unwrap().unwrap();
    assert!(verify_self_departure(&proof,&p).unwrap());
    let receipt=ended_receipt(a.path(),&p.endpoint,&p.member,&p.incarnation).unwrap().unwrap();
    verify_ended_receipt(&p,&receipt).unwrap();
    let next=participant(a.path(),1,2);
    cleanup_rotated_keys(a.path(),&next).unwrap();
    assert!(!directory(a.path()).join("member.pk8").exists());
    assert!(verify_ended_receipt(&next,&receipt).is_err());
    assert!(verify(&p.member,b"member-session",&receipt).is_err());
    assert_eq!(ended_receipt(a.path(),&p.endpoint,&p.member,&p.incarnation).unwrap(),Some(receipt));
}

#[test]
fn a_missing_committed_ledger_cannot_reenable_legacy_connections() {
    let state=tempfile::tempdir().unwrap();
    let p=participant(state.path(),1,1);
    assert_eq!(domain(state.path()).unwrap(),None);
    create(state.path(),&p).unwrap();
    fs::remove_file(directory(state.path()).join("ledger.json")).unwrap();
    assert!(domain(state.path()).is_err());
    assert!(active(state.path()).is_err());
    assert!(create(state.path(),&p).is_err());
}

#[test]
fn missing_signing_key_does_not_silently_replace_an_enrolled_identity() {
    let node=tempfile::tempdir().unwrap();
    let local=participant(node.path(),1,1);
    create(node.path(),&local).unwrap();
    fs::remove_file(directory(node.path()).join("member.pk8")).unwrap();
    assert!(local_member(node.path()).is_err());
    assert!(sign(node.path(),b"member-session").is_err());
    assert!(!directory(node.path()).join("member.pk8").exists());
    assert!(active(node.path()).unwrap().contains(&local));
}

#[test]
fn independent_additions_merge_and_unauthorized_state_is_rejected(){
    let a=tempfile::tempdir().unwrap();let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();let d=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);let pb=participant(b.path(),2,1);
    let pc=participant(c.path(),3,1);let pd=participant(d.path(),4,1);
    create(a.path(),&pa).unwrap();admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    admit(a.path(),&pc).unwrap();admit(b.path(),&pd).unwrap();
    let a_branch=export(a.path()).unwrap();let b_branch=export(b.path()).unwrap();
    merge(a.path(),&b_branch).unwrap();merge(b.path(),&a_branch).unwrap();
    // Different nodes may attest the same roster independently. A final
    // anti-entropy exchange carries those receipts without creating more.
    merge(a.path(),&export(b.path()).unwrap()).unwrap();
    merge(b.path(),&export(a.path()).unwrap()).unwrap();
    assert_eq!(export(a.path()).unwrap(),export(b.path()).unwrap());
    assert_eq!(active(b.path()).unwrap().len(),4);
    let mut bad=a_branch;
    let changes=bad["entries"].as_object_mut().unwrap();
    changes.values_mut().next().unwrap()["signature"]="invalid".into();
    assert!(adopt(c.path(),&bad,&pc).is_err());
    assert!(adopt(c.path(),&b_branch,&pc).is_err());
    create(c.path(),&pc).unwrap();
    assert!(merge(b.path(),&export(c.path()).unwrap()).is_err());
    let sig=sign(b.path(),b"challenge").unwrap();
    assert!(verify(&pb.member,b"challenge",&sig).is_ok());
    assert!(verify(&pa.member,b"challenge",&sig).is_err());
    assert!(verify_prefixed(&pb.member,ledger::CONTEXT,b"challenge",&sig).is_err());
}

#[test]
fn independent_roster_confirmation_survives_retirement_of_the_original_terminal() {
    let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
    let e=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
    let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
    let pe=participant(e.path(),50,1);
    create(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap(); admit(a.path(),&pd).unwrap();
    let old_roster=export(a.path()).unwrap();
    adopt(b.path(),&old_roster,&pb).unwrap(); adopt(d.path(),&old_roster,&pd).unwrap();

    admit(a.path(),&pc).unwrap();
    let c_joined=export(a.path()).unwrap();
    adopt(c.path(),&c_joined,&pc).unwrap();
    admit(c.path(),&pe).unwrap();
    // D independently verified the complete roster with C and E. A can
    // now disappear permanently. B has not yet seen either enrollment.
    merge(d.path(),&export(c.path()).unwrap()).unwrap();
    let seen_by_d=export(d.path()).unwrap();
    retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
    let withdrawal=export(b.path()).unwrap();
    merge(b.path(),&c_joined).unwrap();
    merge(b.path(),&seen_by_d).unwrap();
    merge(d.path(),&withdrawal).unwrap();
    for node in [b.path(), d.path()] {
        let roster=active(node).unwrap();
        assert!(roster.contains(&pc) && roster.contains(&pe));
        assert!(!roster.contains(&pa));
    }
}

#[test]
fn disconnected_migration_cohorts_converge_through_one_legacy_owner_channel() {
    let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
    let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
    seed(a.path(),&pa).unwrap(); seed(b.path(),&pb).unwrap();
    admit(a.path(),&pc).unwrap(); adopt(c.path(),&export(a.path()).unwrap(),&pc).unwrap();
    admit(b.path(),&pd).unwrap(); adopt(d.path(),&export(b.path()).unwrap(),&pd).unwrap();
    // A alone can SSH to B. B returns consent; no SSH from B to A.
    let offer=migration_consent(b.path(),&domain(a.path()).unwrap().unwrap()).unwrap();
    assert!(unify_migration(a.path(),&offer,&pc.endpoint).is_err());
    unify_migration(a.path(),&offer,&pb.endpoint).unwrap();
    let merged=export(a.path()).unwrap();
    // The bridge endpoints need not be online when C and D meet later.
    merge(b.path(),&merged).unwrap();
    merge(d.path(),&export(b.path()).unwrap()).unwrap();
    merge(c.path(),&export(d.path()).unwrap()).unwrap();
    assert_eq!(active(c.path()).unwrap().len(),4);
    assert_eq!(domain(c.path()).unwrap(),domain(d.path()).unwrap());
    retire(d.path(),&pb.endpoint,&pb.incarnation).unwrap();
    let later=export(d.path()).unwrap();
    merge(c.path(),&later).unwrap();
    assert!(active(c.path()).unwrap().contains(&pa));
    assert!(active(c.path()).unwrap().contains(&pd));
    assert!(!active(c.path()).unwrap().contains(&pb));
    assert!(verify_removal(&removal_proof(c.path(),&pb).unwrap().unwrap(),&pb).unwrap());
    assert!(admit(c.path(),&pb).is_err());
}

#[test]
fn late_legacy_union_does_not_block_receiving_a_concurrent_withdrawal() {
    let a=tempfile::tempdir().unwrap();
    let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),1,1);
    let pb=participant(b.path(),2,1);
    let pc=participant(c.path(),3,1);
    seed(a.path(),&pa).unwrap();
    admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    seed(c.path(),&pc).unwrap();
    let offer=migration_consent(c.path(),&domain(a.path()).unwrap().unwrap()).unwrap();
    unify_migration(a.path(),&offer,&pc.endpoint).unwrap();
    let union=export(a.path()).unwrap();
    retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
    let withdrawal=export(b.path()).unwrap();
    // The connection established in the isolated cohort cannot attach
    // its unknown root through an unwitnessed withdrawn installation.
    merge(b.path(),&union).unwrap();
    assert_eq!(active(b.path()).unwrap(),vec![pb.clone()]);
    // The installation that accepted the union still learns it has been
    // retired. It cannot reject the withdrawal to keep the old SSH grant.
    merge(a.path(),&withdrawal).unwrap();
    assert!(!active(a.path()).unwrap().contains(&pa));
    assert!(active(a.path()).unwrap().contains(&pc));
}

#[test]
fn unrelated_roots_are_not_authority_and_explicit_domains_do_not_coalesce() {
    let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
    create(a.path(),&pa).unwrap(); seed(b.path(),&pb).unwrap();
    assert!(merge(a.path(),&export(b.path()).unwrap()).is_err());
    assert!(merge(b.path(),&export(a.path()).unwrap()).is_err());
    let original=domain(a.path()).unwrap().unwrap();
    let offer=migration_consent(a.path(),&domain(b.path()).unwrap().unwrap()).unwrap();
    unify_migration(b.path(),&offer,&pa.endpoint).unwrap();
    assert_eq!(domain(b.path()).unwrap().unwrap(),original);
    let c=tempfile::tempdir().unwrap(); let pc=participant(c.path(),30,1);
    create(c.path(),&pc).unwrap();
    let offer=migration_consent(c.path(),&original).unwrap();
    assert!(unify_migration(b.path(),&offer,&pc.endpoint).is_err());
}

#[test]
fn stale_signer_cannot_authorize_after_withdrawal_and_departure_proof_is_scoped(){
    let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
    let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
    let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
    let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
    create(a.path(),&pa).unwrap();admit(a.path(),&pb).unwrap();
    adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
    retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
    assert!(export_for(a.path(),&pa,&pb.endpoint,&pb.member,&pb.incarnation).is_err());
    admit(b.path(),&pd).unwrap();
    let before=export(a.path()).unwrap();
    assert!(merge_from_active(a.path(),&export(b.path()).unwrap(),&pb.endpoint,&pb.member,&pb.incarnation).is_err());
    assert_eq!(export(a.path()).unwrap(),before);
    merge(a.path(),&export(b.path()).unwrap()).unwrap();
    assert!(!active(a.path()).unwrap().contains(&pd));
    admit(a.path(),&pc).unwrap();
    let proof=removal_proof(a.path(),&pb).unwrap().unwrap();
    assert!(!serde_json::to_string(&proof).unwrap().contains(&pc.member));
    assert_eq!(checked(decode(&proof).unwrap()).unwrap().view.active(), vec![pa]);
}

#[test]
fn offline_project_edits_merge_per_registration_and_deletions_survive_replay() {
    use super::super::projects;
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (pa, pb) = (participant(a.path(), 1, 1), participant(b.path(), 2, 1));
    create(a.path(), &pa).unwrap();
    admit(a.path(), &pb).unwrap();
    adopt(b.path(), &export(a.path()).unwrap(), &pb).unwrap();

    let first = projects::edit(a.path(), "project-create", &json!({
        "name":"工具集","device_id":pa.endpoint,"path":a.path()
    })).unwrap().0;
    let pid = first["project_id"].as_str().unwrap();
    let did = &first["directory_id"];
    let start = projects::snapshot(a.path(), &pa, &pb).unwrap().table.clone();
    projects::incorporate(b.path(), &pb, &pa, start.clone()).unwrap();
    let edit = |dir: &Path, action: &str, devices: &Profile, path: &str| {
        projects::edit(dir, action, &json!({
            "project_id":pid,"directory_id":did,"device_id":devices.endpoint,"path":path,
            "member":devices.member,"incarnation":devices.incarnation,"name":"已改名"
        })).unwrap()
    };
    edit(a.path(), "project-directory-add", &pa, a.path().join("assets").to_str().unwrap());
    edit(a.path(), "project-directory-remove", &pa, "");
    edit(b.path(), "project-directory-update", &pb, b.path().join("modified").to_str().unwrap());
    let scripts = b.path().join("scripts");
    edit(b.path(), "project-directory-add", &pb, scripts.to_str().unwrap());
    edit(b.path(), "project-rename", &pb, "");
    let left = projects::snapshot(a.path(), &pa, &pb).unwrap().table.clone();
    let right = projects::snapshot(b.path(), &pb, &pa).unwrap().table.clone();
    projects::incorporate(a.path(), &pa, &pb, right).unwrap();
    let merged = projects::snapshot(a.path(), &pa, &pb).unwrap().table.clone();
    projects::incorporate(b.path(), &pb, &pa, left).unwrap();
    let other = projects::snapshot(b.path(), &pb, &pa).unwrap().table.clone();
    let mut wire = Vec::new();
    merged.send(&mut wire).unwrap();
    assert!(projects::Catalog::receive(&mut &wire[..wire.len()-1]).is_err());
    let decoded = projects::Catalog::receive(&mut wire.as_slice()).unwrap();
    assert!(merged == decoded && decoded == other);
    assert!(!projects::incorporate(a.path(), &pa, &pb, start.clone()).unwrap());
    let project = &projects::list(a.path(), &[], "本机", None).unwrap()["projects"][0];
    assert_eq!(project["name"], "已改名");
    let dirs = project["directories"].as_array().unwrap();
    assert_eq!(dirs.len(), 2);
    assert!(dirs.iter().all(|d| d["id"] != *did));
    let remote = dirs.iter().find(|d| d["device_id"] == pb.endpoint.as_str()).unwrap();
    assert_eq!(remote["path"], scripts.to_str().unwrap());
    assert_eq!(remote["active"], true);
    assert_eq!(remote["available"], false);

    retire(a.path(), &pb.endpoint, &pb.incarnation).unwrap();
    assert!(projects::incorporate(a.path(), &pa, &pb, start.clone()).is_err());
    merge(b.path(), &export(a.path()).unwrap()).unwrap();
    let replacement = participant(b.path(), 2, 2);
    admit(a.path(), &replacement).unwrap();
    adopt(b.path(), &export(a.path()).unwrap(), &replacement).unwrap();
    let registered = projects::list(a.path(), &[], "本机", None).unwrap();
    let old = registered["projects"][0]["directories"].as_array().unwrap().iter()
        .find(|d| d["device_id"] == replacement.endpoint.as_str()).unwrap();
    assert_eq!(old["member"], pb.member);
    assert_eq!(old["active"], false);
    assert_eq!(projects::list(b.path(), &[], "新身份", None).unwrap()["projects"], json!([]));
    projects::edit(a.path(), "project-remove", &json!({"project_id":pid})).unwrap();
    projects::incorporate(a.path(), &pa, &replacement, start).unwrap();
    assert_eq!(projects::list(a.path(), &[], "本机", None).unwrap()["projects"], json!([]));
}

#[test]
fn project_retries_preserve_identity_and_the_accepted_enrollment() {
    use super::super::projects;
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (local, remote) = (participant(a.path(), 1, 1), participant(b.path(), 2, 1));
    create(a.path(), &local).unwrap();
    admit(a.path(), &remote).unwrap();

    let create = json!({"request_id":"a".repeat(32),"local_incarnation":local.incarnation,
        "device_id":local.endpoint,"path":a.path(),"name":"项目"});
    let (first, changed) = projects::edit(a.path(), "project-create", &create).unwrap();
    assert!(changed);
    assert_eq!(projects::edit(a.path(), "project-create", &create).unwrap(), (first.clone(), false));
    let mut stale = create.clone();
    stale["local_incarnation"] = "0".repeat(32).into();
    assert!(projects::edit(a.path(), "project-create", &stale).is_err());
    stale = create.clone();
    stale["name"] = "其他项目".into();
    assert!(projects::edit(a.path(), "project-create", &stale).is_err());
    let mut add = json!({"request_id":"b".repeat(32),"project_id":first["project_id"],
        "device_id":remote.endpoint,"path":r"D:\source"});
    let (extra, changed) = projects::edit(a.path(), "project-directory-add", &add).unwrap();
    assert!(changed);
    assert_eq!(projects::edit(a.path(), "project-directory-add", &add).unwrap(), (extra.clone(), false));
    let peer = json!({"endpoint":remote.endpoint,"mesh_member":remote.member,"mesh_incarnation":remote.incarnation,
        "result":{"node":{"endpoint":remote.endpoint},"resources":{"sampled_at":1}}, "last_checked":"2000-01-01T00:00:00Z"});
    let mut peers = [peer];
    let selected = first["project_id"].as_str();
    let project = |peers: &[Value]| projects::list(a.path(), peers, "本机", selected).unwrap()["projects"][0].clone();
    assert_eq!(project(&peers)["directories"].as_array().unwrap().len(), 2);
    let online = |peers: &[Value]| project(peers)["directories"].as_array().unwrap().iter()
        .find(|d| d["id"] == extra["directory_id"]).unwrap()["device_online"].clone();
    assert_eq!(online(&peers), false);
    peers[0]["confirmed_via"]=json!("control");
    assert_eq!(online(&peers), true);
    peers[0]["confirmed_via"]=Value::Null;
    peers[0]["last_checked"]=json!(chrono::Utc::now().to_rfc3339());
    assert_eq!(online(&peers), true);
    let result = std::mem::take(&mut peers[0]["result"]);
    assert_eq!(online(&peers), false);
    peers[0]["result"] = result;
    peers[0]["mesh_incarnation"] = "0".repeat(32).into();
    assert_eq!(online(&peers), false);
    assert_eq!(projects::list(a.path(), &peers, "本机", Some("missing")).unwrap()["projects"], json!([]));

    assert!(projects::edit(a.path(), "project-directory-remove", &extra).unwrap().1);
    assert!(!projects::edit(a.path(), "project-directory-remove", &extra).unwrap().1);
    assert!(projects::edit(a.path(), "project-directory-add", &add).is_err());
    add["device_id"] = local.endpoint.clone().into();
    add["path"] = "relative/directory".into();
    add["request_id"] = "d".repeat(32).into();
    assert!(projects::edit(a.path(), "project-directory-add", &add).is_err());
    assert!(projects::edit(a.path(), "project-remove", &first).unwrap().1);
    assert!(!projects::edit(a.path(), "project-remove", &first).unwrap().1);
    assert!(projects::edit(a.path(), "project-create", &create).is_err());
}

#[test]
fn a_project_with_all_concurrently_removed_directories_can_be_repaired_without_revival() {
    use super::super::projects;
    let (a, b, c) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (pa, pb, pc) = (participant(a.path(), 1, 1), participant(b.path(), 2, 1), participant(c.path(), 3, 1));
    create(a.path(), &pa).unwrap();
    admit(a.path(), &pb).unwrap();
    admit(a.path(), &pc).unwrap();
    let roster = export(a.path()).unwrap();
    adopt(b.path(), &roster, &pb).unwrap();
    adopt(c.path(), &roster, &pc).unwrap();

    let first = projects::edit(a.path(), "project-create", &json!({"device_id":pa.endpoint,"path":a.path(),"name":"保留项目"})).unwrap().0;
    let pid = &first["project_id"];
    let second = projects::edit(a.path(), "project-directory-add", &json!({"project_id":pid,"device_id":pb.endpoint,"path":b.path()})).unwrap().0;
    let original = projects::snapshot(a.path(), &pa, &pb).unwrap().table.clone();
    projects::incorporate(b.path(), &pb, &pa, original.clone()).unwrap();
    projects::incorporate(c.path(), &pc, &pa, original.clone()).unwrap();

    projects::edit(a.path(), "project-directory-remove", &first).unwrap();
    projects::edit(b.path(), "project-directory-remove", &second).unwrap();
    let third = projects::edit(c.path(), "project-directory-add", &json!({"project_id":pid,"device_id":pc.endpoint,"path":c.path()})).unwrap().0;
    let x = projects::snapshot(a.path(), &pa, &pb).unwrap().table.clone();
    let y = projects::snapshot(b.path(), &pb, &pa).unwrap().table.clone();
    let z = projects::snapshot(c.path(), &pc, &pa).unwrap().table.clone();
    projects::incorporate(a.path(), &pa, &pb, y.clone()).unwrap();
    assert!(!projects::incorporate(a.path(), &pa, &pb, original).unwrap());
    let view = |state: &Path| projects::list(state, &[], "本机", pid.as_str()).unwrap()["projects"][0].clone();
    assert_eq!(view(a.path())["id"], *pid);
    assert_eq!(view(a.path())["needs_directory"], true);
    assert_eq!(view(a.path())["directories"], json!([]));

    projects::incorporate(a.path(), &pa, &pc, z).unwrap();
    projects::incorporate(c.path(), &pc, &pb, y).unwrap();
    projects::incorporate(c.path(), &pc, &pa, x).unwrap();
    assert!(projects::snapshot(a.path(), &pa, &pc).unwrap().table.clone() == projects::snapshot(c.path(), &pc, &pa).unwrap().table.clone());
    let restored = view(a.path());
    assert_eq!(restored["needs_directory"], false);
    assert_eq!(restored["directories"].as_array().unwrap().len(), 1);
    assert_eq!(restored["directories"][0]["id"], third["directory_id"]);
}
