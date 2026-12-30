use super::*;
use crate::{identity::{Profile, SigningIdentity}, ledger::{Change, Proof},
    tls::{NativeCredentials, NativeTls}};
use serde_json::json;
use std::{sync::atomic::{AtomicUsize, Ordering}, task::Poll};
use tokio::io::DuplexStream;

type ServerIo = AuthenticatedIo<tokio_rustls::server::TlsStream<DuplexStream>>;

async fn client_pair() -> (RpcClient, ServerIo, NativeTrust) {
    let members = [1u8, 2].map(|id| {
        let signer = SigningIdentity::generate().unwrap();
        let credentials = NativeCredentials::generate().unwrap();
        let member = MemberRef { endpoint: format!("{id:02x}").repeat(32),
            member: signer.member(), incarnation: format!("{id:02x}").repeat(16) };
        let profile = Profile::native(member, "readiness fixture".into(),
            credentials.native_access().unwrap()).unwrap();
        (profile, credentials, signer)
    });
    let proof = Proof::create(members[0].0.clone(), &members[0].2).unwrap()
        .changed(&MemberRef::from(&members[0].0), Change::Include(members[1].0.clone()), &members[0].2).unwrap();
    let trust = NativeTrust::from_verified_view(&proof.verify().unwrap()).unwrap();
    let source = MemberRef::from(&members[0].0);
    let target = MemberRef::from(&members[1].0);
    let client = NativeTls::new(source.clone(), &members[0].1, trust.clone()).unwrap();
    let server = NativeTls::new(target.clone(), &members[1].1, trust.clone()).unwrap();
    let (left, right) = tokio::io::duplex(256 * 1024);
    let (left, right) = tokio::join!(client.connect(left, &target), server.accept(right, &source));
    (RpcClient::connect(left.unwrap(), trust.clone()).await.unwrap(), right.unwrap(), trust)
}

fn request(id: &str) -> RpcRequest {
    RpcRequest::new(id.into(), RpcOperation::DeviceStatus, Duration::from_secs(3))
}

#[test]
fn shared_deadline_preserves_control_cap_and_data_budget() {
    use crate::storage::{DataOperation, DataRequest};
    let mut control = RpcRequest::new("rpc".into(), RpcOperation::DeviceStatus, Duration::MAX);
    let write = DataOperation::Write { intent_id: "upload".into(), offset: 0, length: None };
    let mut data = DataRequest::new("data".into(), write, Duration::MAX);
    assert_eq!(control.deadline_unix_ms, u64::MAX);
    assert_eq!(data.deadline_unix_ms, u64::MAX);
    assert_eq!(control.validate().unwrap(), MAX_CALL_TIME);
    assert!(data.validate().unwrap() > MAX_CALL_TIME);
    control.deadline_unix_ms = 0;
    data.deadline_unix_ms = 0;
    for error in [control.validate().unwrap_err(), data.validate().unwrap_err()] {
        assert_eq!((error.code, error.execution), (ErrorCode::DeadlineExceeded, ExecutionState::NotStarted));
    }
}

#[tokio::test]
async fn capability_calls_are_bounded_and_refused_where_no_catalogue_is_served() {
    let call = |id: &str| RpcRequest::new("call".into(),
        RpcOperation::CallCapability { id: id.into(), arguments: Map::new() }, Duration::from_secs(3));
    call("agent.codex.sessions").validate().unwrap();
    for id in ["", "../manage", "a b", &"x".repeat(129)] {
        assert_eq!(call(id).validate().unwrap_err().code, ErrorCode::InvalidRequest, "{id}");
    }
    let parse = |operation| serde_json::from_value::<RpcOperation>(operation);
    assert!(parse(json!({"method":"capabilities.call","id":"system.resources.get"})).is_ok());
    assert!(parse(json!({"method":"capabilities.call","id":"system.resources.get","account":"other"})).is_err());
    assert!(parse(json!({"method":"capabilities.call","id":"system.resources.get","arguments":[]})).is_err());
    let context = CallContext { member: MemberRef { endpoint: "a".repeat(64), member: "b".repeat(64),
        incarnation: "c".repeat(32) }, owner_account: "phone".into(),
        deadline: std::time::Instant::now() + Duration::from_secs(3) };
    let error = SnapshotHandler::new(ReadOnlySnapshot::default())
        .call(context, call("system.resources.get").operation).await.unwrap_err();
    assert_eq!((error.code, error.execution), (ErrorCode::UnsupportedCapability, ExecutionState::NotStarted));
}

fn wire(request: &RpcRequest) -> Request<Full<Bytes>> {
    Request::builder().method(Method::POST).uri(RPC_PATH)
        .header("Host", "weviar.native").header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(request).unwrap()))).unwrap()
}

struct Counting { calls: Arc<AtomicUsize>, block_second: bool }
impl NodeHandler for Counting {
    fn call(&self, _: CallContext, _: RpcOperation) -> CallFuture {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let block = self.block_second && count == 2;
        Box::pin(async move {
            if block { std::future::pending::<()>().await; }
            Ok(json!({"count":count}))
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn reused_rpc_waits_for_dispatcher_readiness_without_replay() {
    let (mut client, server, trust) = client_pair().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let dispatcher = Arc::new(Dispatcher::new("fixture".into(),
        Arc::new(Counting { calls: calls.clone(), block_second: false })).unwrap());
    let service = tokio::spawn(serve(server, dispatcher, trust));
    // Consume Hyper's dispatch permit without polling its driver. The next
    // call must await readiness, not convert this live state into a close.
    let first = client.sender.send_request(wire(&request("first")));
    assert!(!client.sender.is_ready());
    let next = client.call(request("next"));
    tokio::pin!(next);
    assert!(std::future::poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx))).await.is_pending());
    let (first, next) = tokio::join!(async {
        first.await.unwrap().into_body().collect().await.unwrap().to_bytes()
    }, &mut next);
    assert_eq!(serde_json::from_slice::<RpcResponse>(&first).unwrap().request_id(), "first");
    assert_eq!(next.unwrap().request_id(), "next");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    service.abort();
    let _ = service.await;
}

#[tokio::test(flavor = "current_thread")]
async fn assistant_dispatch_requires_registration_and_keeps_request_identity() {
    use crate::assistant::{
        AssistantContext, AssistantDispatcher, AssistantFuture, AssistantOperation,
        AssistantProvider,
    };
    use std::sync::{Arc, Mutex};

    struct Provider {
        seen: Arc<Mutex<Vec<(String, String, String)>>>,
    }
    impl AssistantProvider for Provider {
        fn call(&self, context: AssistantContext, operation: AssistantOperation) -> AssistantFuture {
            let seen = self.seen.clone();
            seen.lock().unwrap().push((
                context.member.endpoint.clone(),
                context.owner_account.clone(),
                context.request_id.clone(),
            ));
            Box::pin(async move {
                operation.validate()?;
                Ok(json!({"accepted": true}))
            })
        }
    }

    let (mut client, server, trust) = client_pair().await;
    let base = Arc::new(
        Dispatcher::new(
            "fixture-account".into(),
            Arc::new(Counting {
                calls: Arc::new(AtomicUsize::new(0)),
                block_second: false,
            }),
        )
        .unwrap(),
    );
    let service = tokio::spawn(serve(server, base.clone(), trust));
    let request = RpcRequest::new(
        "phone-status".into(),
        RpcOperation::Assistant {
            operation: AssistantOperation::Status {},
        },
        Duration::from_secs(3),
    );
    let response = client.call(request.clone()).await.unwrap();
    let RpcResponse::Error { error, .. } = response else {
        panic!("unregistered assistant call unexpectedly succeeded");
    };
    assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    assert_eq!(error.execution, ExecutionState::NotStarted);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = Arc::new(
        Dispatcher::new(
            "fixture-account".into(),
            Arc::new(Counting {
                calls: Arc::new(AtomicUsize::new(0)),
                block_second: false,
            }),
        )
        .unwrap(),
    );
    dispatcher
        .set_assistant(Arc::new(AssistantDispatcher::new(Arc::new(Provider {
            seen: seen.clone(),
        }))))
        .unwrap();
    // Replace the shared server's dispatcher by serving a fresh authenticated pair.
    service.abort();
    let _ = service.await;
    let (mut client, server, trust) = client_pair().await;
    let service = tokio::spawn(serve(server, dispatcher, trust));
    let result = client.call(request).await.unwrap();
    let RpcResponse::Ok { result, owner_account, .. } = result else {
        panic!("registered assistant call failed");
    };
    assert_eq!(owner_account, "fixture-account");
    assert_eq!(result, json!({"accepted": true}));
    let rows = seen.lock().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "01".repeat(32));
    assert_eq!(rows[0].1, "fixture-account");
    assert_eq!(rows[0].2, "phone-status");

    let invalid = RpcRequest::new(
        "bad-send".into(),
        RpcOperation::Assistant {
            operation: AssistantOperation::Send {
                session: None,
                text: " ".into(),
            },
        },
        Duration::from_secs(3),
    );
    let error = client.call(invalid).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(seen.lock().unwrap().len(), 1);
    service.abort();
    let _ = service.await;
}

#[tokio::test(start_paused = true)]
async fn readiness_failure_or_timeout_does_not_submit() {
    for close in [false, true] {
        let (mut client, _server, _trust) = client_pair().await;
        // Keep the first response receiver alive while no server consumes it.
        let _first = client.sender.send_request(wire(&request("first")));
        assert!(!client.sender.is_ready());
        let abort = client.driver.abort_handle();
        let request = request("not-submitted");
        let budget = request.validate().unwrap();
        let started = Instant::now();
        let next = client.call(request);
        tokio::pin!(next);
        assert!(std::future::poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx))).await.is_pending());
        if close {
            abort.abort();
        } else {
            // A runnable HTTP driver can prevent paused time from auto-advancing.
            tokio::time::advance(budget).await;
        }
        let error = next.await.unwrap_err();
        assert_eq!(error.execution, ExecutionState::NotStarted);
        assert_eq!(error.code, if close { ErrorCode::ConnectionClosed } else { ErrorCode::DeadlineExceeded });
        if !close { assert!(started.elapsed() <= budget, "readiness exceeded the original budget"); }
    }
}

#[tokio::test(start_paused = true)]
async fn readiness_wait_keeps_original_call_deadline() {
    let (mut client, server, trust) = client_pair().await;
    let first = client.sender.send_request(wire(&request("first")));
    assert!(!client.sender.is_ready());
    let request = request("next");
    let budget = request.validate().unwrap();
    let started = Instant::now();
    let next = client.call(request);
    tokio::pin!(next);
    assert!(std::future::poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx))).await.is_pending());
    // Advance the controlled clock while readiness is blocked, then let the
    // first response drain. Sending must not restore the time already spent.
    let waited = Duration::from_secs(2);
    tokio::time::advance(waited).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let dispatcher = Arc::new(Dispatcher::new("fixture".into(),
        Arc::new(Counting { calls: calls.clone(), block_second: true })).unwrap());
    let service = tokio::spawn(serve(server, dispatcher, trust));
    let (_, result) = tokio::join!(async {
        first.await.unwrap().into_body().collect().await.unwrap()
    }, &mut next);
    let error = result.unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    assert_eq!(error.execution, ExecutionState::Unknown);
    assert!(started.elapsed() >= waited);
    assert!(started.elapsed() <= budget, "sending restarted the original deadline");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    service.abort();
    let _ = service.await;
}
