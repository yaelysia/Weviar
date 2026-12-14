#![cfg(feature = "rpc")]
use std::{sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}}, time::Duration};
use bytes::Bytes;
use anyhow::{ensure, Result};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::{io::{AsyncReadExt, AsyncWriteExt, DuplexStream}, sync::Notify, time::timeout};
use weviar_core::{identity::{MemberRef, NativeAccess, Profile, SigningIdentity},
    ledger::{Change, Instance, Proof}, rpc::{self, Dispatcher, ErrorCode, ExecutionState,
        ReadContext, ReadFuture, ReadOnlyHandler, ReadOnlySnapshot, RpcClient, RpcOperation,
        RpcRequest, RpcResponse, SnapshotHandler},
    tls::{AuthenticatedIo, NativeCredentials, NativeTls, NativeTrust, validate_native_access},
    tunnel::{self, NativeTunnel, RelayChallenge, RelayRoute}};

type ClientIo = AuthenticatedIo<tokio_rustls::client::TlsStream<DuplexStream>>;
type ServerIo = AuthenticatedIo<tokio_rustls::server::TlsStream<DuplexStream>>;

struct Fixture {
    profiles: Vec<Profile>,
    credentials: Vec<NativeCredentials>,
    signer: SigningIdentity,
    proof: Proof,
}

impl Fixture {
    fn new() -> Self {
        let mut profiles = Vec::new();
        let mut credentials = Vec::new();
        for id in 1u8..=3 {
            let signer = SigningIdentity::from_seed(&[id; 32]).unwrap();
            let credential = NativeCredentials::generate().unwrap();
            let reference = MemberRef { endpoint: format!("{id:02x}").repeat(32),
                member: signer.member(), incarnation: format!("{id:02x}").repeat(16) };
            profiles.push(Profile::native(reference, format!("native fixture {id}"),
                credential.native_access().unwrap()).unwrap());
            credentials.push(credential);
        }
        let signer = SigningIdentity::from_seed(&[1; 32]).unwrap();
        let mut proof = Proof::create(profiles[0].clone(), &signer).unwrap();
        for profile in &profiles[1..] {
            proof = proof.changed(&MemberRef::from(&profiles[0]), Change::Include(profile.clone()), &signer).unwrap();
        }
        Self { profiles, credentials, signer, proof }
    }
    fn member(&self, index: usize) -> MemberRef { MemberRef::from(&self.profiles[index]) }
    fn trust(&self) -> NativeTrust { NativeTrust::from_verified_view(&self.proof.verify().unwrap()).unwrap() }
    fn tls(&self, index: usize, trust: NativeTrust) -> NativeTls {
        NativeTls::new(self.member(index), &self.credentials[index], trust).unwrap()
    }
    async fn pair(&self, trust: NativeTrust) -> (ClientIo, ServerIo) {
        let client = self.tls(0, trust.clone());
        let server = self.tls(1, trust);
        let (left, right) = tokio::io::duplex(256 * 1024);
        let source = self.member(0);
        let target = self.member(1);
        let (a, b) = tokio::join!(client.connect(left, &target), server.accept(right, &source));
        (a.unwrap(), b.unwrap())
    }
}

#[tokio::test(start_paused = true)]
async fn tls_connect_until_waits_for_delayed_stdio_within_call_deadline() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let client = fixture.tls(0, trust.clone());
    let server = fixture.tls(1, trust);
    let source = fixture.member(0);
    let target = fixture.member(1);
    let (left, right) = tokio::io::duplex(256 * 1024);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(45);
    let (connected, accepted) = tokio::join!(
        client.connect_until(left, &target, deadline),
        async {
            // The local pipe exists while its stdio transport is still dialing.
            tokio::time::sleep(Duration::from_secs(20)).await;
            server.accept(right, &source).await
        }
    );
    assert_eq!(connected.unwrap().session().peer(), &target);
    assert_eq!(accepted.unwrap().session().peer(), &source);
    assert!(started.elapsed() >= Duration::from_secs(20));
    assert!(tokio::time::Instant::now() < deadline);
}

#[tokio::test(start_paused = true)]
async fn tls_connect_until_expires_at_original_deadline() {
    let fixture = Fixture::new();
    let client = fixture.tls(0, fixture.trust());
    let target = fixture.member(1);
    let (left, _unready_transport) = tokio::io::duplex(256 * 1024);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(30);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let error = client.connect_until(left, &target, deadline).await.err().unwrap();
    assert!(error.to_string().contains("原生 TLS 连接超时"));
    assert_eq!(tokio::time::Instant::now(), deadline);
}

#[tokio::test(start_paused = true)]
async fn tls_connect_keeps_default_fifteen_second_deadline() {
    let fixture = Fixture::new();
    let client = fixture.tls(0, fixture.trust());
    let target = fixture.member(1);
    let (left, _unready_transport) = tokio::io::duplex(256 * 1024);
    let started = tokio::time::Instant::now();
    let error = client.connect(left, &target).await.err().unwrap();
    assert!(error.to_string().contains("原生 TLS 连接超时"));
    assert_eq!(started.elapsed(), Duration::from_secs(15));
}

fn snapshot_dispatcher() -> Arc<Dispatcher> {
    Arc::new(Dispatcher::new("fixture-account".into(), Arc::new(SnapshotHandler::new(ReadOnlySnapshot {
        device_status: json!({"platform": "synthetic", "sampled_at": 1}),
        capabilities: vec![json!({"id":"device.status","description":"fixture state","available":true})],
    }))).unwrap())
}

#[test]
fn reenrollment_rejects_a_resigned_certificate_using_a_retired_ca_key() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose,
        IsCa, Issuer, KeyPair, KeyUsagePurpose};
    use rustls::{pki_types::UnixTime, server::WebPkiClientVerifier, RootCertStore};

    let key = KeyPair::generate().unwrap();
    let certificate = |serial: u64| {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        params.serial_number = Some(serial.into());
        params.self_signed(&key).unwrap()
    };
    let old_ca = certificate(1);
    let new_ca = certificate(2);
    assert_ne!(old_ca.der(), new_ca.der());
    let issuer = Issuer::from_ca_cert_der(old_ca.der(),
        KeyPair::from_pem(&key.serialize_pem()).unwrap()).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["weviar.native".into()]).unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.use_authority_key_identifier_extension = true;
    let old_leaf = params.signed_by(&leaf_key, &issuer).unwrap();

    // Standard chain authentication intentionally identifies a trust anchor by
    // its issuer/key, not by the original CA certificate's full DER. This proves
    // why a ledger must reject historical key reuse even with different DER.
    let mut roots = RootCertStore::empty();
    roots.add(new_ca.der().clone()).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots),
        Arc::new(rustls::crypto::ring::default_provider())).build().unwrap();
    verifier.verify_client_cert(old_leaf.der(), &[], UnixTime::now()).unwrap();
    let old_access = NativeAccess { protocol: 1, ca_der: STANDARD.encode(old_ca.der()) };
    let new_access = NativeAccess { protocol: 1, ca_der: STANDARD.encode(new_ca.der()) };
    validate_native_access(&old_access).unwrap();
    validate_native_access(&new_access).unwrap();

    let fixture = Fixture::new();
    let reference = |id: u8| MemberRef {
        endpoint: format!("{id:02x}").repeat(32),
        member: SigningIdentity::from_seed(&[id; 32]).unwrap().member(),
        incarnation: format!("{id:02x}").repeat(16),
    };
    let old = Profile::native(reference(11), "old synthetic member".into(), old_access).unwrap();
    let replacement = Profile::native(reference(12), "new synthetic member".into(), new_access).unwrap();
    let proof = fixture.proof.changed(&fixture.member(0),
        Change::Include(old.clone()), &fixture.signer).unwrap();
    let proof = proof.changed(&fixture.member(0),
        Change::Remove(Instance::from(&old)), &fixture.signer).unwrap();
    assert!(proof.changed(&fixture.member(0), Change::Include(replacement), &fixture.signer).is_err(),
        "retirement must prevent re-enrollment with the same CA private key under a new certificate");
}

#[tokio::test]
async fn persistent_ca_renews_leaf_and_mtls_rpc_keeps_fixed_account() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let restored: NativeCredentials = serde_json::from_slice(
        &serde_json::to_vec(&fixture.credentials[0]).unwrap()).unwrap();
    assert_eq!(restored.native_access().unwrap(), fixture.credentials[0].native_access().unwrap());
    let client_tls = NativeTls::new(fixture.member(0), &restored, trust.clone()).unwrap();
    let server_tls = fixture.tls(1, trust.clone());
    let (left, right) = tokio::io::duplex(256 * 1024);
    let source = fixture.member(0);
    let target = fixture.member(1);
    let (client, server) = tokio::join!(client_tls.connect(left, &target), server_tls.accept(right, &source));
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(server.session().peer(), &source);
    assert_eq!(client.session().peer(), &target);
    let service = tokio::spawn(rpc::serve(server, snapshot_dispatcher(), trust.clone()));
    let mut client = RpcClient::connect(client, trust).await.unwrap();
    for (id, operation) in [
        ("status", RpcOperation::DeviceStatus),
        ("describe", RpcOperation::DescribeCapability { id: "device.status".into() }),
    ] {
        let response = client.call(RpcRequest::new(id.into(), operation, Duration::from_secs(3))).await.unwrap();
        assert_eq!(response.owner_account(), "fixture-account");
        assert_eq!(response.request_id(), id);
        let RpcResponse::Ok { result, .. } = response else { panic!("valid read rejected") };
        assert!(result.get("platform").is_some() || result["id"] == "device.status");
    }
    drop(client);
    let _ = timeout(Duration::from_secs(2), service).await.unwrap();

    // A persisted public CA cannot silently pair with another member's key.
    let mut broken = serde_json::to_value(&restored).unwrap();
    broken["ca_key_pem"] = serde_json::to_value(&fixture.credentials[2]).unwrap()["ca_key_pem"].clone();
    let broken: NativeCredentials = serde_json::from_value(broken).unwrap();
    assert!(NativeTls::new(fixture.member(0), &broken, fixture.trust()).is_err());
}

#[tokio::test]
async fn target_ca_pin_and_tunnel_source_are_both_enforced() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let client = fixture.tls(0, trust.clone());
    let different_server = fixture.tls(2, trust.clone());
    let (left, right) = tokio::io::duplex(256 * 1024);
    let source = fixture.member(0);
    let intended_target = fixture.member(1);
    let (outgoing, _) = tokio::join!(client.connect(left, &intended_target), different_server.accept(right, &source));
    assert!(outgoing.is_err(), "a different current member must not impersonate the selected target");

    let server = fixture.tls(1, trust.clone());
    let (left, right) = tokio::io::duplex(256 * 1024);
    let forged_source = fixture.member(2);
    let (_, incoming) = tokio::join!(client.connect(left, &intended_target), server.accept(right, &forged_source));
    assert!(incoming.is_err(), "a header must not override the TLS-authenticated member");

    let retired = fixture.proof.changed(&source, Change::Remove(Instance::from(&fixture.profiles[0])), &fixture.signer).unwrap();
    let server_trust = NativeTrust::from_verified_view(&retired.verify().unwrap()).unwrap();
    let server = fixture.tls(1, server_trust);
    let (left, right) = tokio::io::duplex(256 * 1024);
    let (_, incoming) = tokio::join!(client.connect(left, &intended_target), server.accept(right, &source));
    assert!(incoming.is_err(), "a revoked client CA must not authenticate a new connection");
}

#[tokio::test]
async fn retirement_closes_existing_idle_rpc_and_rejects_the_old_identity() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let (client, server) = fixture.pair(trust.clone()).await;
    let service = tokio::spawn(rpc::serve(server, snapshot_dispatcher(), trust.clone()));
    let mut client = RpcClient::connect(client, trust.clone()).await.unwrap();
    client.call(RpcRequest::new("before".into(), RpcOperation::DeviceStatus, Duration::from_secs(3))).await.unwrap();
    let retired = fixture.proof.changed(&fixture.member(0),
        Change::Remove(Instance::from(&fixture.profiles[0])), &fixture.signer).unwrap();
    trust.update_verified_view(&retired.verify().unwrap()).unwrap();
    let error = client.call(RpcRequest::new("after".into(), RpcOperation::DeviceStatus, Duration::from_secs(3)))
        .await.unwrap_err();
    assert_eq!(error.code, ErrorCode::MemberRevoked);
    assert_eq!(error.execution, ExecutionState::NotStarted);
    // The peer may observe either a revocation error or clean EOF first.
    let _ = timeout(Duration::from_secs(2), service).await.unwrap().unwrap();
}

struct CountingHandler { calls: Arc<AtomicUsize>, started: Arc<Notify>, block: bool }
impl ReadOnlyHandler for CountingHandler {
    fn call(&self, context: ReadContext, _: RpcOperation) -> ReadFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        if self.block { Box::pin(std::future::pending()) }
        else { Box::pin(async move { Ok(json!({"account":context.owner_account,"member":context.member})) }) }
    }
}

async fn raw_request(fixture: &Fixture, handler: Arc<dyn ReadOnlyHandler>, path: &str, body: Vec<u8>) -> RpcResponse {
    let trust = fixture.trust();
    let (client, server) = fixture.pair(trust.clone()).await;
    let dispatcher = Arc::new(Dispatcher::new("fixed-account".into(), handler).unwrap());
    let service = tokio::spawn(rpc::serve(server, dispatcher, trust));
    let (stream, _) = client.into_parts();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    let driver = tokio::spawn(connection);
    let request = Request::builder().method(Method::POST).uri(path).header("Host", "weviar.native")
        .header("Content-Type", "application/json").body(Full::new(Bytes::from(body))).unwrap();
    let response = sender.send_request(request).await.unwrap().into_body().collect().await.unwrap().to_bytes();
    let response = serde_json::from_slice(&response).unwrap();
    driver.abort();
    service.abort();
    response
}

#[tokio::test]
async fn rpc_rejects_account_injection_arbitrary_routes_deadlines_and_oversized_requests() {
    let fixture = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: Arc<dyn ReadOnlyHandler> = Arc::new(CountingHandler {
        calls: calls.clone(), started: Arc::new(Notify::new()), block: false });
    let request = RpcRequest::new("boundaries".into(), RpcOperation::DeviceStatus, Duration::from_secs(10));
    let mut injected = serde_json::to_value(&request).unwrap();
    injected["owner_account"] = "other-account".into();
    let response = raw_request(&fixture, handler.clone(), rpc::RPC_PATH, serde_json::to_vec(&injected).unwrap()).await;
    let RpcResponse::Error { error, .. } = response else { panic!("account selector accepted") };
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    let mut shell = serde_json::to_value(&request).unwrap();
    shell["operation"] = json!({"method":"shell.execute","command":"synthetic"});
    let response = raw_request(&fixture, handler.clone(), rpc::RPC_PATH, serde_json::to_vec(&shell).unwrap()).await;
    assert!(matches!(response, RpcResponse::Error { error: rpc::RpcError {code:ErrorCode::InvalidRequest,..}, .. }));

    let response = raw_request(&fixture, handler.clone(), "/api/manage", serde_json::to_vec(&request).unwrap()).await;
    assert!(matches!(response, RpcResponse::Error { error: rpc::RpcError {code:ErrorCode::InvalidRequest,..}, .. }));

    let mut expired = request.clone();
    expired.deadline_unix_ms = 1;
    let response = raw_request(&fixture, handler.clone(), rpc::RPC_PATH, serde_json::to_vec(&expired).unwrap()).await;
    assert!(matches!(response, RpcResponse::Error { error: rpc::RpcError {code:ErrorCode::DeadlineExceeded,
        execution:ExecutionState::NotStarted,..}, .. }));

    let response = raw_request(&fixture, handler, rpc::RPC_PATH, vec![b' '; rpc::MAX_REQUEST_BYTES + 1]).await;
    assert!(matches!(response, RpcResponse::Error { error: rpc::RpcError {code:ErrorCode::PayloadTooLarge,..}, .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "invalid calls must never enter the platform handler");
}

#[tokio::test(start_paused = true)]
async fn http_response_drain_waits_for_ack_and_receiver_close() {
    struct ConnectionGuard(Arc<AtomicBool>);
    impl Drop for ConnectionGuard {
        fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
    }
    let fixture = Fixture::new();
    for finish in ["peer_close", "cancel", "timeout", "revoke_ack", "revoke_close"] {
        let trust = fixture.trust();
        let (client, server) = fixture.pair(trust.clone()).await;
        let closed = Arc::new(AtomicBool::new(false));
        let guard = ConnectionGuard(closed.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let (ack_seen_tx, ack_seen_rx) = tokio::sync::oneshot::channel();
        let (peer_tx, peer_rx) = tokio::sync::oneshot::channel();
        let service_trust = trust.clone();
        let mut service = tokio::spawn(async move {
            let _connection_owner = guard;
            rpc::serve_and_drain(server, snapshot_dispatcher(), service_trust, async move {
                let _ = started_tx.send(());
                ack_rx.await?;
                let _ = ack_seen_tx.send(());
                Ok(())
            }, async move { peer_rx.await?; Ok(()) }).await
        });
        let (stream, _) = client.into_parts();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
        let driver = tokio::spawn(connection);
        let call = RpcRequest::new("final-response".into(), RpcOperation::DeviceStatus, Duration::from_secs(30));
        let request = Request::builder().method(Method::POST).uri(rpc::RPC_PATH)
            .header("Host", "weviar.native").header("Content-Type", "application/json").header("Connection", "close")
            .body(Full::new(Bytes::from(serde_json::to_vec(&call).unwrap()))).unwrap();
        let bytes = sender.send_request(request).await.unwrap().into_body().collect().await.unwrap().to_bytes();
        assert!(matches!(serde_json::from_slice::<RpcResponse>(&bytes).unwrap(), RpcResponse::Ok { .. }));
        started_rx.await.unwrap(); // The real HTTP serve completed successfully.
        assert!(!closed.load(Ordering::SeqCst), "response owner closed before ACK");
        if finish != "revoke_ack" {
            if finish == "timeout" { tokio::time::advance(Duration::from_secs(8)).await; }
            ack_tx.send(()).unwrap();
            ack_seen_rx.await.unwrap();
            assert!(!closed.load(Ordering::SeqCst), "ACK alone must not close unread application data");
        }
        match finish {
            "peer_close" => { peer_tx.send(()).unwrap(); service.await.unwrap().unwrap(); }
            "cancel" => { service.abort(); assert!(service.await.unwrap_err().is_cancelled()); }
            "revoke_ack" | "revoke_close" => {
                let retired = fixture.proof.changed(&fixture.member(0),
                    Change::Remove(Instance::from(&fixture.profiles[0])), &fixture.signer).unwrap();
                trust.update_verified_view(&retired.verify().unwrap()).unwrap();
                let error = timeout(Duration::from_millis(1), &mut service).await
                    .expect("revocation did not interrupt the response drain").unwrap().unwrap_err();
                assert!(error.to_string().contains("撤权"));
            }
            _ => {
                tokio::time::advance(Duration::from_secs(3)).await;
                let error = timeout(Duration::from_millis(1), &mut service).await
                    .expect("drain incorrectly granted a second ten-second budget").unwrap().unwrap_err();
                assert!(error.is::<tokio::time::error::Elapsed>());
            }
        }
        assert!(closed.load(Ordering::SeqCst));
        driver.abort(); let _ = driver.await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_http_service_skips_delivery_drain() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let (_client, server) = fixture.pair(trust.clone()).await;
    let retired = fixture.proof.changed(&fixture.member(0),
        Change::Remove(Instance::from(&fixture.profiles[0])), &fixture.signer).unwrap();
    trust.update_verified_view(&retired.verify().unwrap()).unwrap();
    let polled = Arc::new(AtomicBool::new(false));
    let observed = polled.clone();
    let result = timeout(Duration::from_secs(1), rpc::serve_and_drain(server, snapshot_dispatcher(), trust,
        async move { observed.store(true, Ordering::SeqCst); std::future::pending().await },
        std::future::pending())).await.expect("failed serve entered the delivery wait");
    assert!(result.is_err());
    assert!(!polled.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn cached_rpc_expires_before_idle_timeout_and_rejects_closed_driver() {
    let fixture = Fixture::new();
    for remote_closes in [false, true] {
        let trust = fixture.trust();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingHandler {
            calls: calls.clone(), started: Arc::new(Notify::new()), block: false });
        let dispatcher = Arc::new(Dispatcher::new("fixed-account".into(), handler).unwrap());
        let (client, server) = fixture.pair(trust.clone()).await;
        let service = tokio::spawn(rpc::serve(server, dispatcher, trust.clone()));
        let mut client = RpcClient::connect(client, trust).await.unwrap();
        client.call(RpcRequest::new("first".into(), RpcOperation::DeviceStatus,
            Duration::from_secs(3))).await.unwrap();
        assert!(client.is_reusable());
        if remote_closes {
            service.abort();
            timeout(Duration::from_secs(1), async {
                while client.is_reusable() { tokio::time::sleep(Duration::from_millis(1)).await; }
            }).await.expect("completed HTTP driver remained reusable");
        } else {
            // Retire locally before the peer's 10-second next-header deadline,
            // including the interval in which its close has not reached us yet.
            tokio::time::advance(Duration::from_secs(5)).await;
            assert!(!client.is_reusable());
            assert!(!service.is_finished(), "peer's idle timeout fired before the reuse window");
        }
        let error = client.call(RpcRequest::new("next".into(), RpcOperation::DeviceStatus,
            Duration::from_secs(3))).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ConnectionClosed);
        assert_eq!(error.execution, ExecutionState::NotStarted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        service.abort();
        let _ = service.await;
    }
}

#[tokio::test]
async fn interrupted_request_retires_connection_without_replay() {
    let fixture = Fixture::new();
    for cancel_future in [false, true] {
        let trust = fixture.trust();
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let handler = Arc::new(CountingHandler { calls: calls.clone(), started: started.clone(), block: true });
        let dispatcher = Arc::new(Dispatcher::new("fixed-account".into(), handler).unwrap());
        let (client, server) = fixture.pair(trust.clone()).await;
        let service = tokio::spawn(rpc::serve(server, dispatcher, trust.clone()));
        let mut client = RpcClient::connect(client, trust).await.unwrap();
        {
            let call = client.call(RpcRequest::new("once".into(), RpcOperation::DeviceStatus, Duration::from_secs(30)));
            tokio::pin!(call);
            tokio::select! {
                result = &mut call => panic!("handler did not start: {result:?}"),
                _ = started.notified() => {}
            }
            if !cancel_future {
                // NativeNode also owns an outer call deadline. Put this one
                // clearly before the server's deadline: identical deadlines
                // legitimately race a complete server Error response against
                // the client's timeout, which is not an interrupted stream.
                assert!(timeout(Duration::from_millis(50), &mut call).await.is_err());
            }
        }
        let error = client.call(RpcRequest::new("next".into(), RpcOperation::DeviceStatus, Duration::from_secs(2)))
            .await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ConnectionClosed);
        assert_eq!(error.execution, ExecutionState::NotStarted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        service.abort();
    }
}

#[test]
fn a_leaf_certificate_is_not_accepted_as_member_ca() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["weviar.native".into()]).unwrap().self_signed(&key).unwrap();
    let access = NativeAccess { protocol: 1, ca_der: STANDARD.encode(leaf.der()) };
    access.validate().unwrap();
    assert!(validate_native_access(&access).is_err());
}

#[tokio::test]
async fn signed_member_relay_forwards_end_to_end_tls_but_cannot_impersonate_either_endpoint() {
    // The two duplex pipes stand for the relay's two transport legs. The relay
    // understands WVR1/WVN1 only; the successful leg copies opaque TLS bytes.
    // mode 1 presents the relay's own server certificate as the target; mode 2
    // presents its own client certificate while claiming the original source.
    for mode in 0..3 {
        let fixture = Fixture::new();
        let trust = fixture.trust();
        let source_tls = fixture.tls(0, trust.clone());
        let target_tls = fixture.tls(1, trust.clone());
        let relay_tls = fixture.tls(2, trust.clone());
        let source = fixture.member(0);
        let target = fixture.member(1);
        let relay = fixture.member(2);
        let route = RelayRoute { source: source.clone(), relay: relay.clone(), destination: target.clone(),
            nonce: "ab".repeat(32) };
        route.validate().unwrap();
        let source_route = route.clone();
        let relay_route = route.clone();
        let source_signer = SigningIdentity::from_seed(&[1; 32]).unwrap();
        let relay_signer = SigningIdentity::from_seed(&[3; 32]).unwrap();
        let (mut source_io, mut relay_in) = tokio::io::duplex(256 * 1024);
        let (mut relay_out, mut target_io) = tokio::io::duplex(256 * 1024);
        let calls = Arc::new(AtomicUsize::new(0));
        let dispatcher = Arc::new(Dispatcher::new("target-account".into(), Arc::new(CountingHandler {
            calls: calls.clone(), started: Arc::new(Notify::new()), block: false,
        })).unwrap());
        let source_trust = trust.clone();
        let source_future = async move {
            source_io.write_all(&tunnel::RELAY_MAGIC).await?;
            tunnel::write_frame(&mut source_io, &source_route, tunnel::HEADER_LIMIT).await?;
            let challenge: RelayChallenge = tunnel::read_frame(&mut source_io, tunnel::HEADER_LIMIT).await?;
            ensure!(weviar_core::identity::hex_id(&challenge.nonce, 64), "bad relay challenge");
            weviar_core::identity::verify(&source_route.relay.member,
                &tunnel::relay_transcript("relay", &source_route, &challenge.nonce)?, &challenge.signature)?;
            let signature = source_signer.sign(&tunnel::relay_transcript("source", &source_route, &challenge.nonce)?);
            tunnel::write_frame(&mut source_io, &signature, tunnel::HEADER_LIMIT).await?;
            ensure!(tunnel::read_frame::<bool, _>(&mut source_io, 16).await?, "relay refused fixture");
            tunnel::write_native(&mut source_io, &NativeTunnel { version: 1,
                source: source_route.source.clone(), target: source_route.destination.clone() }).await?;
            let authenticated = source_tls.connect(source_io, &source_route.destination).await?;
            let mut client = RpcClient::connect(authenticated, source_trust).await?;
            ensure!(client.peer() == &source_route.destination, "relay replaced target identity");
            Ok::<_, anyhow::Error>(client.call(RpcRequest::new(format!("relay-{mode}"),
                RpcOperation::DeviceStatus, Duration::from_secs(3))).await?)
        };
        let relay_future = async move {
            let mut magic = [0; 4];
            relay_in.read_exact(&mut magic).await?;
            ensure!(magic == tunnel::RELAY_MAGIC, "wrong relay prefix");
            let route: RelayRoute = tunnel::read_frame(&mut relay_in, tunnel::HEADER_LIMIT).await?;
            route.validate()?;
            ensure!(route.source == relay_route.source && route.relay == relay_route.relay
                && route.destination == relay_route.destination && route.nonce == relay_route.nonce,
                "route changed");
            let nonce = "cd".repeat(32);
            let challenge = RelayChallenge { signature: relay_signer.sign(
                &tunnel::relay_transcript("relay", &route, &nonce)?), nonce: nonce.clone() };
            tunnel::write_frame(&mut relay_in, &challenge, tunnel::HEADER_LIMIT).await?;
            let signature: String = tunnel::read_frame(&mut relay_in, tunnel::HEADER_LIMIT).await?;
            weviar_core::identity::verify(&route.source.member,
                &tunnel::relay_transcript("source", &route, &nonce)?, &signature)?;
            tunnel::write_frame(&mut relay_in, &true, 16).await?;
            let header = tunnel::read_native(&mut relay_in).await?;
            ensure!(header.source == route.source && header.target == route.destination,
                "native header does not match signed relay route");
            if mode == 1 {
                let _wrong_server = relay_tls.accept(relay_in, &route.source).await?;
                return Ok::<_, anyhow::Error>(None);
            }
            tunnel::write_native(&mut relay_out, &header).await?;
            if mode == 2 {
                let _wrong_client = relay_tls.connect(relay_out, &route.destination).await?;
                return Ok(None);
            }
            Ok(Some(tokio::io::copy_bidirectional(&mut relay_in, &mut relay_out).await?))
        };
        let target_future = async move {
            let header = tunnel::read_native(&mut target_io).await?;
            ensure!(header.target == target, "wrong native target");
            let authenticated = target_tls.accept(target_io, &header.source).await?;
            ensure!(authenticated.session().peer() == &source, "relay replaced source identity");
            rpc::serve(authenticated, dispatcher, trust).await
        };
        let (source_result, relay_result, target_result): (Result<RpcResponse>, Result<Option<(u64, u64)>>, Result<()>) =
            timeout(Duration::from_secs(5), async { tokio::join!(source_future, relay_future, target_future) })
                .await.unwrap();
        if mode == 0 {
            let RpcResponse::Ok { result, owner_account, .. } = source_result.unwrap() else { panic!("relay RPC failed") };
            assert_eq!(owner_account, "target-account");
            assert_eq!(result["member"], serde_json::to_value(fixture.member(0)).unwrap());
            match relay_result {
                Ok(Some(bytes)) => assert!(bytes.0 > 0 && bytes.1 > 0),
                // The successful source future drops RpcClient and aborts its
                // HTTP driver. The opaque relay may then encounter BrokenPipe
                // while finishing a write/shutdown on the closed duplex leg.
                // Only accept that teardown error after the RPC above proved
                // the complete authenticated exchange; never mask other errors.
                Err(error) => assert!(error.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe),
                    "relay failed after RPC: {error:#}"),
                Ok(None) => panic!("honest relay did not forward TLS"),
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        } else {
            assert!(source_result.is_err());
            assert!(relay_result.is_err() || target_result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 0, "relay identity entered target business handler");
        }
    }
}

#[tokio::test]
async fn android_rpc_uses_authenticated_caller_and_revocation_ends_session() {
    use weviar_core::android_control::{AndroidControlContext, AndroidControlDispatcher,
        AndroidControlFuture, AndroidControlProvider, AndroidOperation};
    struct Provider {seen:std::sync::Mutex<Vec<AndroidControlContext>>,stops:AtomicUsize}
    impl AndroidControlProvider for Provider {
        fn control(&self, context:AndroidControlContext, operation:serde_json::Value)->AndroidControlFuture {
            self.seen.lock().unwrap().push(context);
            assert_eq!(operation["method"],"status");
            Box::pin(async {Ok(json!({"supported":true,"granted":true,"enabled":true,"available":true,"locked":false}))})
        }
        fn stop(&self) {self.stops.fetch_add(1,Ordering::SeqCst);}
    }
    let fixture=Fixture::new();let trust=fixture.trust();let temp=tempfile::tempdir().unwrap();
    let platform=Arc::new(Provider {seen:std::sync::Mutex::new(Vec::new()),stops:AtomicUsize::new(0)});
    let control=Arc::new(AndroidControlDispatcher::new(temp.path(),platform.clone()).unwrap());
    let dispatcher=snapshot_dispatcher();dispatcher.set_android_control(control.clone()).unwrap();
    let (client,server)=fixture.pair(trust.clone()).await;
    let service=tokio::spawn(rpc::serve(server,dispatcher,trust.clone()));
    let mut client=RpcClient::connect(client,trust.clone()).await.unwrap();
    let response=client.call(RpcRequest::new("android-open".into(),
        RpcOperation::Android {operation:AndroidOperation::Open},Duration::from_secs(3))).await.unwrap();
    assert!(matches!(response,RpcResponse::Ok {..}));
    let seen=platform.seen.lock().unwrap().clone();
    assert_eq!(seen.len(),1);assert_eq!(seen[0].member,fixture.member(0));
    assert_eq!(seen[0].owner_account,"fixture-account");assert_eq!(seen[0].request_id,"android-open");
    assert!(control.local_status().get("session_id").is_none());
    let proof=fixture.proof.changed(&fixture.member(0),
        Change::Remove(Instance::from(&fixture.profiles[0])),&fixture.signer).unwrap();
    trust.update_verified_view(&proof.verify().unwrap()).unwrap();
    let ended=timeout(Duration::from_secs(2),service).await.unwrap().unwrap().unwrap_err();
    assert!(ended.to_string().contains("撤权"),"{ended}");
    assert_eq!(control.local_status()["active"],false);
    assert_eq!(platform.stops.load(Ordering::SeqCst),1);
}
