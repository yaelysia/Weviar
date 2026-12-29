#![cfg(feature = "network")]
use std::{fs, path::Path, thread, time::{Duration, Instant}};
use serde_json::{json, Value};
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
    let mut invalid = target.clone();
    invalid.direct_addresses = vec!["127.0.0.1:0".into()];
    let rejected = call(&left, &invalid, "invalid-warm-hint");
    assert_eq!(rejected["response"]["error"]["execution"], "not_started");
    assert_direct_status(&call(&left, &target, "valid-warm-hint"), &target.member);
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

#[test]
fn control_pool_reclaims_idle_connections_when_calling_more_than_eight_members() {
    let temporary = tempfile::tempdir().unwrap();
    let host_dir = temporary.path().join("host");
    let host = NativeNode::open(host_dir.to_str().unwrap(), "pool host").unwrap();
    let owner = profile(&host);
    let identity = signer(&host_dir);
    let peers: Vec<_> = (0..9).map(|index| NativeNode::open(
        temporary.path().join(format!("peer-{index}")).to_str().unwrap(),
        &format!("pool peer {index}")).unwrap()).collect();
    let mut proof = Proof::create(owner.clone(), &identity).unwrap();
    for peer in &peers {
        proof = proof.changed(&MemberRef::from(&owner), Change::Include(profile(peer)), &identity).unwrap();
    }
    let encoded = serde_json::to_string(&proof).unwrap();
    host.install_roster(&encoded).unwrap();
    host.start(r#"{"direct_only":true}"#).unwrap();
    let mut targets = Vec::new();
    for (index, peer) in peers.iter().enumerate() {
        peer.install_roster(&encoded).unwrap();
        peer.start(r#"{"direct_only":true}"#).unwrap();
        let target = direct_target(peer);
        assert_direct_status(&call(&host,&target,&format!("pool-{index}")),&target.member);
        targets.push(target);
    }
    let state: Value = serde_json::from_str(&host.status().unwrap()).unwrap();
    assert!(state["connections"].as_array().unwrap().len() <= 8);
    assert_direct_status(&call(&host,&targets[0],"return-to-evicted-member"),&targets[0].member);
    host.stop().unwrap();
    for peer in peers { peer.stop().unwrap(); }
}

#[test]
fn network_notifications_keep_identity_and_platform_updates_stay_bounded() {
    let temporary = tempfile::tempdir().unwrap();
    let left_dir = temporary.path().join("left");
    let right_dir = temporary.path().join("right");
    let left = NativeNode::open(left_dir.to_str().unwrap(), "left network fixture").unwrap();
    let right = NativeNode::open(right_dir.to_str().unwrap(), "right network fixture").unwrap();
    let before = profile(&left);
    let notification: Value = serde_json::from_str(&left.network_changed().unwrap()).unwrap();
    assert_eq!(notification["submitted"], false);
    assert_eq!(notification["running"], false);

    // Both endpoints exist before adoption. The listener must consult the same
    // updated trust object rather than retaining its empty startup snapshot.
    left.start(r#"{"direct_only":true}"#).unwrap();
    right.start(r#"{"direct_only":true}"#).unwrap();
    let proof = Proof::create(before.clone(), &signer(&left_dir)).unwrap()
        .changed(&MemberRef::from(&before), Change::Include(profile(&right)), &signer(&left_dir)).unwrap();
    let encoded = serde_json::to_string(&proof).unwrap();
    left.install_roster(&encoded).unwrap();
    right.install_roster(&encoded).unwrap();
    let target = direct_target(&right);
    let first = call(&left, &target, "after-late-adoption");
    assert_direct_status(&first, &target.member);
    let phases: Vec<_> = first["transport"]["attempt"]["steps"].as_array().unwrap()
        .iter().filter_map(|step|step["phase"].as_str()).collect();
    assert!(phases.contains(&"address_resolve") && phases.contains(&"iroh_handshake"));

    right.update_platform_status(&json!({"device":{"model":"synthetic"},
        "battery":{"percent":61},"network":{"available":true,"validated":false},
        "resources":{"memory_total":4096},"sampled_at_ms":1234}).to_string()).unwrap();
    right.update_platform_status(r#"{"screen":{"locked":false}}"#).unwrap();
    assert!(right.update_platform_status(r#"{"member":"forged"}"#).is_err());
    assert!(right.update_platform_status(r#"{"owner_account":"other"}"#).is_err());
    assert!(right.update_platform_status(r#"{"capabilities":["shell"]}"#).is_err());
    let sampled = call(&left, &target, "platform-sample");
    assert_direct_status(&sampled, &target.member);
    assert_eq!(sampled["response"]["result"]["battery"]["percent"], 61);
    assert_eq!(sampled["response"]["result"]["screen"]["locked"], false);
    assert_eq!(sampled["response"]["result"]["endpoint"], target.member.endpoint);
    assert_eq!(sampled["response"]["owner_account"], "native-process");

    let state: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
    let epoch = state["connectivity"]["run_epoch"].clone();
    assert_eq!(state["connectivity"]["relay"]["connected"], false);
    assert!(state["connectivity"]["relay"]["entries"].as_array().unwrap().is_empty());
    let notification: Value = serde_json::from_str(&left.network_changed().unwrap()).unwrap();
    assert_eq!(notification["submitted"], true);
    assert_eq!(notification["run_epoch"], epoch);
    assert_eq!(profile(&left), before);
    let after = call(&left, &target, "after-network-notification");
    assert_direct_status(&after, &target.member);
    assert_eq!(after["transport"]["run_epoch"], epoch);
    let steps=after["transport"]["attempt"]["steps"].as_array().unwrap();
    assert!(steps.iter().any(|s|s["phase"]=="iroh_handshake"));
    assert!(!steps.iter().any(|s|s["phase"]=="rpc_reused" || s["phase"]=="quic_reused"));
    assert_eq!(after["transport"]["attempt"]["status"], "ok");
    left.stop().unwrap();
    right.stop().unwrap();
}

#[test]
fn stopping_during_tls_setup_keeps_evidence_and_cannot_fill_the_new_pool() {
    use tokio::io::AsyncReadExt;
    use weviar_core::{iroh_transport, tunnel};
    let temporary = tempfile::tempdir().unwrap();
    let left_dir = temporary.path().join("left");
    let peer_dir = temporary.path().join("delayed-peer");
    let left = NativeNode::open(left_dir.to_str().unwrap(), "restart fixture").unwrap();
    let peer = NativeNode::open(peer_dir.to_str().unwrap(), "delayed TLS fixture").unwrap();
    let local = profile(&left);
    let remote = profile(&peer);
    let proof = Proof::create(local.clone(), &signer(&left_dir)).unwrap()
        .changed(&MemberRef::from(&local), Change::Include(remote.clone()), &signer(&left_dir)).unwrap();
    left.install_roster(&serde_json::to_string(&proof).unwrap()).unwrap();
    let stored: Value = serde_json::from_slice(&fs::read(peer_dir.join("identity.json")).unwrap()).unwrap();
    let seed: [u8;32] = serde_json::from_value(stored["endpoint_seed"].clone()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let endpoint = runtime.block_on(iroh_transport::bind(seed, true)).unwrap();
    let target = runtime.block_on(async {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let addresses: Vec<_> = endpoint.addr().ip_addrs().take(8).map(ToString::to_string).collect();
            if !addresses.is_empty() {
                break CallTarget { member:MemberRef::from(&remote), direct_addresses:addresses,
                    relay_url:None, via_member:None };
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server_endpoint = endpoint.clone();
    let server = runtime.spawn(async move {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let connection = server_endpoint.accept().await.unwrap().await.unwrap();
                let mut stream = iroh_transport::accept_stream(&connection).await.unwrap();
                let mut magic = [0;4];
                stream.read_exact(&mut magic).await.unwrap();
                if magic != tunnel::NATIVE_MAGIC {
                    connection.close(0u32.into(), b"fixture only accepts native tunnel");
                    continue;
                }
                let _: tunnel::NativeTunnel = tunnel::read_frame(&mut stream, tunnel::HEADER_LIMIT).await.unwrap();
                arrived_tx.send(()).unwrap();
                let _ = release_rx.await;
                connection.close(0u32.into(), b"delayed fixture complete");
                break;
            }
        }).await.unwrap();
    });
    left.start(r#"{"direct_only":true}"#).unwrap();
    let first: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
    let old_epoch = first["connectivity"]["run_epoch"].clone();
    let caller = left.clone();
    let call_thread = thread::spawn(move || call(&caller, &target, "interrupted-tls-setup"));
    arrived_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
        if state["connection_diagnostics"].as_array().unwrap().iter()
            .any(|entry|entry["request_id"] == "interrupted-tls-setup" && entry["phase"] == "tls_connect") { break; }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    left.stop().unwrap();
    left.start(r#"{"direct_only":true}"#).unwrap();
    let _ = release_tx.send(());
    let result = call_thread.join().unwrap();
    assert_eq!(result["response"]["status"], "error", "{result}");
    assert_eq!(result["response"]["error"]["execution"], "not_started");
    assert_eq!(result["transport"]["attempt"]["phase"], "tls_connect");
    assert_eq!(result["transport"]["attempt"]["run_epoch"], old_epoch);
    assert_eq!(result["transport"]["attempt"]["peer_endpoint"], remote.endpoint);
    assert!(!result["transport"]["paths"].as_array().unwrap().is_empty());
    let now: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
    assert_ne!(now["connectivity"]["run_epoch"], old_epoch);
    assert!(now["connections"].as_array().unwrap().is_empty());
    assert_eq!(profile(&left), local);
    left.stop().unwrap();
    runtime.block_on(server).unwrap();
    runtime.block_on(endpoint.close());
}

#[test]
fn android_close_reaches_peer_while_input_or_inspect_waits_on_another_stream() {
    use std::sync::{Arc, Mutex, mpsc};
    use weviar_core::android_control::{AndroidControlContext, AndroidControlFuture, AndroidControlProvider, AndroidOperation};
    struct Provider { started:Mutex<mpsc::Sender<String>>, release:Arc<tokio::sync::Notify> }
    impl AndroidControlProvider for Provider {
        fn control(&self,_context:AndroidControlContext,operation:Value)->AndroidControlFuture {
            let method=operation["method"].as_str().unwrap().to_owned();
            if method=="status" {
                return Box::pin(async {Ok(json!({"supported":true,"granted":true,"enabled":true,"available":true,"locked":false}))});
            }
            self.started.lock().unwrap().send(method.clone()).unwrap();
            let release=self.release.clone();
            Box::pin(async move {
                release.notified().await;
                Ok(if method=="execute" {json!({"state":"cancelled"})}
                    else {json!({"observation_id":"fixture","nodes":[],"partial":true})})
            })
        }
        fn stop(&self) { self.release.notify_one(); }
    }
    fn android_call(node:&NativeNode,target:&CallTarget,id:&str,op:AndroidOperation,budget:u64)->Value {
        let request=RpcRequest::new(id.into(),RpcOperation::Android {operation:op},Duration::from_secs(budget));
        serde_json::from_str(&node.call(&serde_json::to_string(target).unwrap(),
            &serde_json::to_string(&request).unwrap()).unwrap()).unwrap()
    }
    let temp=tempfile::tempdir().unwrap();let left_dir=temp.path().join("left");let right_dir=temp.path().join("right");
    let left=NativeNode::open(left_dir.to_str().unwrap(),"control caller").unwrap();
    let right=NativeNode::open(right_dir.to_str().unwrap(),"control platform").unwrap();
    let local=profile(&left);let remote=profile(&right);let signer=signer(&left_dir);
    let proof=Proof::create(local.clone(),&signer).unwrap()
        .changed(&MemberRef::from(&local),Change::Include(remote),&signer).unwrap();
    let proof=serde_json::to_string(&proof).unwrap();
    left.install_roster(&proof).unwrap();right.install_roster(&proof).unwrap();
    let (tx,rx)=mpsc::channel();
    let release=Arc::new(tokio::sync::Notify::new());
    right.set_android_control_provider(Arc::new(Provider {started:Mutex::new(tx),release:release.clone()})).unwrap();
    right.start(r#"{"direct_only":true}"#).unwrap();left.start(r#"{"direct_only":true}"#).unwrap();
    let target=direct_target(&right);
    assert_direct_status(&call(&left,&target,"warm-pool"),&target.member);
    for kind in ["execute","inspect"] {
        let opened=android_call(&left,&target,&format!("open-{kind}"),AndroidOperation::Open,5);
        assert_eq!(opened["response"]["status"],"ok","{opened}");
        let session=opened["response"]["result"]["session_id"].as_str().unwrap().to_owned();
        let operation=if kind=="execute" {serde_json::from_value(json!({
            "method":"android.input.execute","session_id":session,"observation_id":"fixture",
            "actions":[{"kind":"tap","x":1,"y":2}]})).unwrap()}
            else {AndroidOperation::Inspect {max_nodes:1,max_depth:1,screenshot:true}};
        let caller=left.clone();let selected=target.clone();let id=format!("waiting-{kind}");
        let pending=thread::spawn(move||android_call(&caller,&selected,&id,operation,8));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),kind);
        let closed=android_call(&left,&target,&format!("close-{kind}"),AndroidOperation::Close {session_id:session},3);
        // Release even a failing regression so its synthetic request and node
        // cannot remain blocked after the assertion.
        if closed["response"]["status"]!="ok" {release.notify_one();}
        let finished=pending.join().unwrap();
        assert_eq!(closed["response"]["status"],"ok","close waited behind {kind}: {closed}");
        assert_eq!(closed["response"]["result"]["state"],"closed");
        for value in [&closed,&finished] {
            assert!(value["transport"]["attempt"]["steps"].as_array().unwrap().iter()
                .any(|step| step["phase"]=="quic_reused"), "{value}");
        }
        assert_eq!(finished["response"]["status"],"ok","{finished}");
        if kind=="execute" {assert_eq!(finished["response"]["result"]["state"],"cancelled");}
        assert_eq!(serde_json::from_str::<Value>(&right.android_control_status().unwrap()).unwrap()["active"],false);
    }
    left.stop().unwrap();right.stop().unwrap();
}

#[test]
fn capability_call_does_not_queue_behind_a_slow_answer() {
    use std::sync::{Arc, Mutex, mpsc};
    use weviar_core::assistant::{AssistantContext, AssistantFuture, AssistantOperation, AssistantProvider};
    struct Slow { started: Mutex<mpsc::Sender<()>>, release: Arc<tokio::sync::Notify> }
    impl AssistantProvider for Slow {
        fn call(&self, _: AssistantContext, _: AssistantOperation) -> AssistantFuture {
            self.started.lock().unwrap().send(()).unwrap();
            let release = self.release.clone();
            Box::pin(async move { release.notified().await; Ok(json!({"done":true})) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (left, right, target) = direct_pair(&dir);
    let (tx, started) = mpsc::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    right.set_assistant_provider(Arc::new(Slow { started: Mutex::new(tx), release: release.clone() })).unwrap();
    assert_direct_status(&call(&left, &target, "warm"), &target.member);
    let send = |node: &NativeNode, id: &str, operation| -> Value {
        let request = RpcRequest::new(id.into(), operation, Duration::from_secs(5));
        serde_json::from_str(&node.call(&serde_json::to_string(&target).unwrap(),
            &serde_json::to_string(&request).unwrap()).unwrap()).unwrap()
    };
    thread::scope(|scope| {
        let waiting = scope.spawn(|| send(&left, "slow", RpcOperation::Assistant { operation: AssistantOperation::Status {} }));
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        let answered = send(&left, "act", RpcOperation::CallCapability {
            id: "system.resources.get".into(), arguments: Default::default() });
        release.notify_one();
        // The peer answered while the first request was still open.
        assert_eq!(answered["response"]["error"]["code"], "unsupported_capability", "{answered}");
        assert_eq!(waiting.join().unwrap()["response"]["result"]["done"], true);
    });
    // The shared connection survives and serves the next call.
    let after = send(&left, "after", RpcOperation::DeviceStatus);
    assert!(after["transport"]["attempt"]["steps"].as_array().unwrap().iter()
        .any(|step| step["phase"] == "rpc_reused"), "{after}");
    left.stop().unwrap();
    right.stop().unwrap();
}

fn direct_pair(dir: &tempfile::TempDir) -> (std::sync::Arc<NativeNode>, std::sync::Arc<NativeNode>, CallTarget) {
    let state = dir.path().join("sender");
    let left = NativeNode::open(state.to_str().unwrap(), "sender").unwrap();
    let right = NativeNode::open(dir.path().join("receiver").to_str().unwrap(), "receiver").unwrap();
    let owner = profile(&left);
    let proof = Proof::create(owner.clone(), &signer(&state)).unwrap()
        .changed(&MemberRef::from(&owner), Change::Include(profile(&right)), &signer(&state)).unwrap();
    let encoded = serde_json::to_string(&proof).unwrap();
    for node in [&left,&right] {
        node.install_roster(&encoded).unwrap();
        node.start(r#"{"direct_only":true}"#).unwrap();
    }
    let target = direct_target(&right);
    (left,right,target)
}

#[test]
fn simultaneous_cold_reads_share_one_handshake_and_expired_http_uses_a_new_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (left,_right,target) = direct_pair(&dir);
    let round = std::sync::Barrier::new(4);
    let read = |i| {
        round.wait();
        call(&left,&target,&format!("burst-{i}"))
    };
    let results = std::thread::scope(|scope| {
        let jobs:Vec<_> = (0..4).map(|i|scope.spawn(move ||read(i))).collect();
        jobs.into_iter().map(|h|h.join().unwrap()).collect::<Vec<_>>()
    });
    let has = |v:&Value,phase:&str| v["transport"]["attempt"]["steps"].as_array().unwrap()
        .iter().any(|s|s["phase"]==phase);
    for v in &results {
        assert_direct_status(v,&target.member);
        assert_eq!(v["transport"]["multiplexed"],true);
    }
    assert_eq!(results.iter().filter(|v|has(v,"iroh_handshake")).count(),1);
    assert_eq!(results.iter().filter(|v|has(v,"rpc_reused")).count(),3);
    std::thread::sleep(Duration::from_millis(5100));
    let next = call(&left,&target,"new-stream");
    assert_direct_status(&next,&target.member);
    assert!(has(&next,"quic_reused") && has(&next,"tls_connect"));
    assert!(!has(&next,"iroh_handshake"));
}

#[allow(dead_code)]
#[path = "../examples/native_lab/storage.rs"]
mod files;

#[path = "path_study/mod.rs"]
mod path_study;

#[test]
fn withdrawing_a_blocked_read_keeps_the_sibling_and_transport_alive() {
    use tokio::io::AsyncReadExt;
    use weviar_core::storage::{DataOperation, DataRequest, DataState, ObjectRef};
    let dir = tempfile::tempdir().unwrap();
    let (left, right, target) = direct_pair(&dir);
    let root = files::register(&right, dir.path(), target.member.clone()).unwrap();
    let mut object: ObjectRef = serde_json::from_value(root["root"].clone()).unwrap();
    let size = 256 * 1024;
    object.object_id = files::seed(dir.path(), "input", size).unwrap()["object_id"].as_str().unwrap().into();
    let request = |name: &str| DataRequest::new(name.into(), DataOperation::Read {
        object: object.clone(), offset: 0, length: Some(size),
    }, Duration::from_secs(10));
    // Losing an unused offer must not dial. Withdrawal is never a way to
    // represent the result of a remote mutation.
    let unused = tokio::sync::oneshot::channel().1;
    assert!(left.data_get_cancellable(target.clone(), request("unused"),
        Box::new(tokio::io::sink()), unused).unwrap().is_none());
    let write = DataRequest::new("write".into(), DataOperation::Write {
        intent_id: "intent".into(), offset: 0, length: Some(size),
    }, Duration::from_secs(10));
    assert!(left.data_get_cancellable(target.clone(), write, Box::new(tokio::io::sink()),
        tokio::sync::oneshot::channel().1).is_err());
    let (cancel, signal) = tokio::sync::oneshot::channel();
    let (extra, mut rx) = tokio::io::duplex(1);
    let (normal, mut body) = tokio::io::duplex(4096);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    thread::scope(|scope| {
        let primary = scope.spawn(|| left.data_get(target.clone(), request("original"), Box::new(normal)));
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), body.read_u8()).await.unwrap().unwrap() });
        let helper = scope.spawn(|| left.data_get_cancellable(target.clone(), request("optional"), Box::new(extra), signal));
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(4), rx.read_u8()).await.unwrap().unwrap() });
        cancel.send(()).unwrap();
        assert!(helper.join().unwrap().unwrap().is_none());
        assert!(!primary.is_finished());
        let count = rt.block_on(tokio::io::copy(&mut body, &mut tokio::io::sink())).unwrap();
        assert_eq!(count + 1, size);
        assert_eq!(primary.join().unwrap().unwrap().state, DataState::Completed);
    });
    let after = left.data_get(target, request("following"), Box::new(tokio::io::sink())).unwrap();
    assert_eq!(after.bytes_transferred, size);
    let status: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
    assert!(!status["connection_diagnostics"].as_array().unwrap().iter()
        .any(|entry| matches!(entry["request_id"].as_str(), Some("unused" | "write"))));
    for id in ["optional", "following"] {
        let trace = status["connection_diagnostics"].as_array().unwrap().iter()
            .find(|entry| entry["request_id"] == id).unwrap();
        assert!(trace["steps"].as_array().unwrap().iter().any(|step| step["phase"] == "quic_reused"));
    }
}

// Only the original call supplies an address. Both runtimes then go away.
// No relay, external lookup, shared connection or address is available to the caller.
#[test]
fn paired_nodes_reconnect_without_lookup_after_both_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (left,right,mut target) = direct_pair(&dir);
    // A multi-homed runner may also advertise public addresses, which are
    // intentionally excluded from persistent local hints.
    let first = target.direct_addresses.iter().find(|addr| {
        addr.parse::<std::net::SocketAddr>().is_ok_and(|addr| match addr.ip() {
            std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
            std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
        })
    }).expect("local test interface").clone();
    target.direct_addresses = vec![first];
    assert_direct_status(&call(&left,&target,"first-contact"),&target.member);
    target.direct_addresses.clear();
    left.stop().unwrap();
    right.stop().unwrap();
    drop((left,right));
    let reopen = |name:&str| {
        let node = NativeNode::open(dir.path().join(name).to_str().unwrap(), name).unwrap();
        node.start(r#"{"direct_only":true}"#).unwrap();
        node
    };
    let _receiver = reopen("receiver");
    let sender = reopen("sender");
    let reply = call(&sender,&target,"after-both-restart");
    assert_eq!(reply["response"]["status"],"ok","{:?}",reply["response"]["error"]["code"]);
    assert_direct_status(&reply,&target.member);
}

#[test]
fn blocked_file_consumer_allows_another_file_and_control_and_drops_only_its_stream() {
    use tokio::io::AsyncReadExt;
    let dir = tempfile::tempdir().unwrap();
    let (left,right,target) = direct_pair(&dir);
    let root = files::register(&right,dir.path(),target.member.clone()).unwrap();
    let seed = files::seed(dir.path(),"fixture",512*1024).unwrap();
    let mut object = root["root"].clone();
    object["object_id"] = seed["object_id"].clone();
    let request = |id:&str| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        serde_json::from_value(json!({"protocol":1,"request_id":id,"deadline_unix_ms":now.as_millis()+10000,
            "operation":{"method":"read","object":object,"offset":0,"length":seed["size"]}})).unwrap()
    };
    let (writer,mut reader) = tokio::io::duplex(1);
    thread::scope(|scope| {
        let blocked = scope.spawn(||left.data_get(target.clone(),request("blocked"),Box::new(writer)));
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5),reader.read_u8()).await.unwrap().unwrap();
        });
        let other = files::get(&left,dir.path(),target.clone(),request("sibling"),"second").unwrap();
        assert_eq!(other["sha256"],seed["sha256"]);
        let status = call(&left,&target,"parallel-status");
        assert_direct_status(&status,&target.member);
        assert!(!blocked.is_finished());
        drop(reader);
        assert!(blocked.join().unwrap().is_err());
    });
    let after = files::get(&left,dir.path(),target,request("after"),"third").unwrap();
    assert_eq!(after["sha256"],seed["sha256"]);
    let state:Value = serde_json::from_str(&left.status().unwrap()).unwrap();
    for id in ["sibling","after"] {
        let record = state["connection_diagnostics"].as_array().unwrap().iter()
            .find(|record|record["request_id"]==id).unwrap();
        assert!(record["steps"].as_array().unwrap().iter().any(|step|step["phase"]=="quic_reused"));
    }
}
