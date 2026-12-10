#![cfg(feature = "network")]
use std::{fs, path::Path, thread, time::{Duration, Instant}};
use serde_json::Value;
use weviar_core::{identity::{MemberRef, Profile, SigningIdentity}, ledger::{Change, Instance, Proof},
    network::{CallTarget, NativeNode}, rpc::{RpcOperation, RpcRequest}};

fn profile(node: &NativeNode) -> Profile {
    let state: Value = serde_json::from_str(&node.status().unwrap()).unwrap();
    serde_json::from_value(state["profile"].clone()).unwrap()
}

// Read only this test's synthetic private state to play the local admission UI.
// Production admission remains outside the remote RPC surface.
fn signer(directory: &Path) -> SigningIdentity {
    let stored: Value = serde_json::from_slice(&fs::read(directory.join("identity.json")).unwrap()).unwrap();
    let seed: Vec<u8> = serde_json::from_value(stored["signing_seed"].clone()).unwrap();
    SigningIdentity::from_seed(&seed).unwrap()
}

fn direct_target(node: &NativeNode) -> CallTarget {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state: Value = serde_json::from_str(&node.status().unwrap()).unwrap();
        let profile: Profile = serde_json::from_value(state["profile"].clone()).unwrap();
        let addresses: Vec<String> = state["endpoint"]["direct_addrs"].as_array()
            .into_iter().flatten().filter_map(Value::as_str).take(8).map(str::to_owned).collect();
        if !addresses.is_empty() {
            assert_eq!(state["endpoint"]["endpoint_id"], profile.endpoint);
            assert!(state["endpoint"]["relay_url"].is_null());
            return CallTarget { member: MemberRef::from(&profile), direct_addresses: addresses,
                relay_url: None, via_member: None };
        }
        assert!(Instant::now() < deadline, "direct-only endpoint published no local address");
        thread::sleep(Duration::from_millis(20));
    }
}

fn call(node: &NativeNode, target: &CallTarget, id: &str) -> Value {
    let request = RpcRequest::new(id.into(), RpcOperation::DeviceStatus, Duration::from_secs(10));
    serde_json::from_str(&node.call(&serde_json::to_string(target).unwrap(),
        &serde_json::to_string(&request).unwrap()).unwrap()).unwrap()
}

fn assert_direct_status(value: &Value, target: &MemberRef) {
    assert_eq!(value["response"]["status"], "ok", "{value}");
    assert_eq!(value["response"]["result"]["member"], serde_json::to_value(target).unwrap());
    let paths = value["transport"]["paths"].as_array().unwrap();
    assert!(paths.iter().any(|p| p["selected"] == true && p["kind"] == "direct"), "{paths:?}");
    assert!(paths.iter().all(|p| p["kind"] != "relay"));
}

// Deliberately a normal test: each node owns its runtime, just like a synchronous
// Android/desktop platform entry. Nested tokio runtimes would hide that contract.
#[test]
fn direct_native_nodes_survive_identity_reload_and_apply_retirement() {
    let temporary = tempfile::tempdir().unwrap();
    let left_dir = temporary.path().join("left");
    let right_dir = temporary.path().join("right");
    let left = NativeNode::open(left_dir.to_str().unwrap(), "left synthetic node").unwrap();
    let right = NativeNode::open(right_dir.to_str().unwrap(), "right synthetic node").unwrap();
    let left_profile = profile(&left);
    let right_profile = profile(&right);
    let left_signer = signer(&left_dir);
    let proof = Proof::create(left_profile.clone(), &left_signer).unwrap()
        .changed(&MemberRef::from(&left_profile), Change::Include(right_profile), &left_signer).unwrap();
    let encoded = serde_json::to_string(&proof).unwrap();
    left.install_roster(&encoded).unwrap();
    right.install_roster(&encoded).unwrap();

    right.start(r#"{"direct_only":true}"#).unwrap();
    let target = direct_target(&right);
    let before_start = call(&left, &target, "not-started");
    assert_eq!(before_start["response"]["error"]["code"], "connection_closed");
    assert_eq!(before_start["response"]["error"]["execution"], "not_started");

    left.start(r#"{"direct_only":true}"#).unwrap();
    assert_direct_status(&call(&left, &target, "first-read"), &target.member);
    left.stop().unwrap();
    drop(left);

    let restarted = NativeNode::open(left_dir.to_str().unwrap(), "left synthetic node").unwrap();
    assert_eq!(profile(&restarted), left_profile, "reload must keep member, endpoint, incarnation and CA");
    restarted.start(r#"{"direct_only":true}"#).unwrap();
    assert_direct_status(&call(&restarted, &target, "after-restart"), &target.member);

    let retired = proof.changed(&MemberRef::from(&left_profile),
        Change::Remove(Instance::from(&left_profile)), &left_signer).unwrap();
    let encoded = serde_json::to_string(&retired).unwrap();
    right.install_roster(&encoded).unwrap();
    restarted.install_roster(&encoded).unwrap();
    let rejected = call(&restarted, &target, "after-retirement");
    assert_eq!(rejected["response"]["error"]["code"], "member_revoked");
    assert_eq!(rejected["response"]["error"]["execution"], "not_started");
    let state: Value = serde_json::from_str(&restarted.status().unwrap()).unwrap();
    assert_eq!(state["membership"], "not_active");
    assert!(state["connections"].as_array().unwrap().is_empty());
    restarted.stop().unwrap();
    right.stop().unwrap();
    drop(restarted);
    drop(right);
    let private_identity = left_dir.join("identity.json");
    fs::remove_file(&private_identity).unwrap();
    assert!(NativeNode::open(left_dir.to_str().unwrap(), "left synthetic node").is_err(),
        "a retained signed roster must not silently acquire a replacement private identity");
    assert!(!private_identity.exists());
}
