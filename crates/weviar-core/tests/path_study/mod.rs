//! Opt-in experiments only. Synthetic identities, no public lookup or relays.
//! Emit timings and protocol stages only, never addresses or member data.
use super::*;
use weviar_core::storage::{DataOperation, DataRequest, DataState, ObjectRef};

mod paired;

fn read(id: &str, object: &ObjectRef, offset: u64, size: u64) -> DataRequest {
    DataRequest::new(
        id.into(),
        DataOperation::Read {
            object: object.clone(),
            offset,
            length: Some(size),
        },
        Duration::from_secs(5),
    )
}

// Two freshly started members without external discovery. Is a member ID
// sufficient? Repeat on the very same instance with a known local address.
#[test]
#[ignore = "local research, run with --ignored --nocapture"]
fn cold_discovery() {
    for sample in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let (left, _right, target) = direct_pair(&dir);
        let mut id_only = target.clone();
        id_only.direct_addresses.clear();
        for (kind, candidate) in [
            ("id_only", &id_only),
            ("hint", &target),
            ("warm_rpc", &id_only),
            ("new_dial", &id_only),
        ] {
            if kind == "new_dial" {
                left.network_changed().unwrap();
            }
            let req = RpcRequest::new(kind.into(), RpcOperation::DeviceStatus, Duration::from_secs(2));
            let start = Instant::now();
            let reply: Value = serde_json::from_str(
                &left
                    .call(
                        &serde_json::to_string(candidate).unwrap(),
                        &serde_json::to_string(&req).unwrap(),
                    )
                    .unwrap(),
            )
            .unwrap();
            let us = start.elapsed().as_micros();
            let ok = reply["response"]["status"] == "ok";
            let has = |step: &str| {
                reply["transport"]["attempt"]["steps"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|s| s["phase"] == step))
            };
            if ok {
                assert_direct_status(&reply, &target.member);
            }
            if kind == "hint" {
                assert!(ok);
            }
            println!(
                "STUDY {}",
                json!({"test":"discovery","sample":sample,"kind":kind,
                "ok":ok,"code":reply["response"]["error"]["code"],"us":us,
                "handshake":has("iroh_handshake"),"rpc_reused":has("rpc_reused")})
            );
        }
    }
}

// Check whether a status preflight warms the actual file transport.
// A new pair per arm avoids carrying candidates or cached connections over.
#[test]
#[ignore = "local research, run with --ignored --nocapture"]
fn warm_which_channel() {
    const SIZE: u64 = 128 * 1024;
    for sample in 0..8 {
        let mut modes = ["cold", "status", "data", "changed"];
        modes.rotate_left(sample % 4);
        for kind in modes {
            let dir = tempfile::tempdir().unwrap();
            let (left, right, target) = direct_pair(&dir);
            let root = files::register(&right, dir.path(), target.member.clone()).unwrap();
            let mut object: ObjectRef = serde_json::from_value(root["root"].clone()).unwrap();
            let mut fetch = |name: &str, id: String| {
                object.object_id = id;
                let start = Instant::now();
                let r = left
                    .data_get(
                        target.clone(),
                        read(name, &object, 0, SIZE),
                        Box::new(tokio::io::sink()),
                    )
                    .unwrap();
                let elapsed = start.elapsed().as_micros();
                assert_eq!(r.state, DataState::Completed);
                assert_eq!(r.bytes_transferred, SIZE);
                elapsed
            };
            let fixture = |name| {
                files::seed(dir.path(), name, SIZE).unwrap()["object_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let (a, b) = (fixture("first"), fixture("second"));
            let prepare = Instant::now();
            match kind {
                "status" => assert_direct_status(&call(&left, &target, "status"), &target.member),
                "data" | "changed" => {
                    fetch("warm", a);
                }
                _ => {}
            }
            if kind == "changed" {
                left.network_changed().unwrap();
            }
            let prep_us = prepare.elapsed().as_micros();
            let us = fetch("measure", b);
            let state: Value = serde_json::from_str(&left.status().unwrap()).unwrap();
            let trace = state["connection_diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["request_id"] == "measure")
                .unwrap();
            let has = |phase: &str| {
                trace["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["phase"] == phase)
            };
            println!(
                "STUDY {}",
                json!({"test":"warm","sample":sample,"kind":kind,"us":us,
                "prep_us":prep_us,"reuse":has("quic_reused"),"handshake":has("iroh_handshake"),
                "tls":has("tls_connect")})
            );
        }
    }
}
