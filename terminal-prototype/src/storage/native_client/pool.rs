//! Per-node short-read sessions. Only the read lane queues behind HTTP/1.
//! Writes, screen inspection, close and probes always get independent streams.
//! Consecutive screen operations take over an idle finished one, never a busy
//! one, so a tap does not repeat the TLS handshake of the previous screenshot.
use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::sync::{watch, Mutex as AsyncMutex};
use weviar_core::android_control::AndroidOperation;

#[derive(Clone)]
pub(crate) struct Timing {
    start: Instant,
    last: Instant,
    phase: &'static str,
    info: Value,
}

impl Timing {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            last: now,
            phase: "validate",
            info: json!({"rpc_reused":false}),
        }
    }
    pub(super) fn stage(&mut self, next: &'static str) {
        self.info["stages_us"][self.phase] = json!(self.last.elapsed().as_micros());
        self.phase = next;
        self.last = Instant::now();
    }
    pub(super) fn path(&mut self, route: u8, reused: bool) {
        self.info["route"] = json!(match route {
            b'D' | b'W' => "direct",
            b'R' => "relay",
            _ => "unknown",
        });
        self.info["quic_reused"] = json!(reused);
    }
    pub(super) fn nearby(&mut self, near: bool) {
        self.info["own_direct_path"] = json!(near);
    }
    pub(super) fn member_relay(&mut self, used: bool) {
        self.info["member_relay"] = json!(used);
    }
    pub(super) fn reused(&mut self) {
        self.info["rpc_reused"] = json!(true);
    }
    pub(crate) fn finish(mut self, result: &Result<Value>) -> Value {
        if let Err(error) = result {
            self.info["failed_at"] = json!(self.phase);
            if let Some(e) = error.downcast_ref::<RpcError>() {
                self.info["execution"] = json!(e.execution);
                self.info["error_code"] = json!(e.code);
            }
        }
        self.stage("end");
        self.info["total_us"] = json!(self.start.elapsed().as_micros());
        self.info["ok"] = json!(result.is_ok());
        self.info["submission"] = json!(if result.is_ok() {
            "confirmed"
        } else if self.info["execution"] == "unknown" {
            "unknown"
        } else if self.info["execution"] == "not_started"
            || self.info["stages_us"].get("rpc").is_none()
        {
            "not_started"
        } else {
            "unknown"
        });
        self.info
    }
}

type Key = (MemberRef, MemberRef, String);
#[derive(Default)]
pub(crate) struct Sessions(Mutex<BTreeMap<Key, Arc<Slot>>>);

struct Slot {
    idle: AsyncMutex<Option<Client>>,
    screen: Mutex<Vec<Client>>,
    retired: watch::Sender<bool>,
    failures: AtomicU64,
    expiry: Mutex<Option<tokio::time::Instant>>,
}

fn short_read(op: &RpcOperation) -> bool {
    match op {
        RpcOperation::Storage { operation } => !operation.is_mutation(),
        RpcOperation::Content { operation } => !operation.is_mutation(),
        RpcOperation::Android { operation } => matches!(
            operation,
            AndroidOperation::Status | AndroidOperation::Receipt { .. }
        ),
        RpcOperation::DeviceStatus => false,
        RpcOperation::ListCapabilities { .. } | RpcOperation::DescribeCapability { .. } => true,
        RpcOperation::CallCapability { .. } => false,
        RpcOperation::Assistant { operation } => matches!(
            operation,
            weviar_core::assistant::AssistantOperation::Status {}
                | weviar_core::assistant::AssistantOperation::List { .. }
                | weviar_core::assistant::AssistantOperation::Get { .. }
        ),
    }
}

fn screen_operation(op: &RpcOperation) -> bool {
    matches!(op, RpcOperation::Android { .. }) && !short_read(op)
}

impl Client {
    fn reusable(&self) -> bool {
        self.control.as_ref().is_some_and(|(_, rpc)| rpc.is_reusable())
    }
}

impl Sessions {
    pub(crate) fn forget(&self, endpoint: Option<&str>) {
        self.0.lock().unwrap().retain(|(_, peer, _), slot| {
            if endpoint.is_some_and(|id| peer.endpoint != id) {
                return true;
            }
            slot.retired.send_replace(true);
            slot.screen.lock().unwrap().clear();
            false
        });
    }

    fn slot(&self, key: Key) -> Result<Arc<Slot>> {
        let mut slots = self.0.lock().unwrap();
        if let Some(slot) = slots.get(&key) {
            return Ok(slot.clone());
        }
        if slots.len() >= 16 {
            let idle = slots
                .iter()
                .find(|(_, s)| Arc::strong_count(s) == 1)
                .map(|(k, _)| k.clone())
                .context("原生请求并发成员已达上限。")?;
            slots.remove(&idle);
        }
        let slot = Arc::new(Slot {
            idle: AsyncMutex::new(None),
            screen: Mutex::new(Vec::new()),
            retired: watch::channel(false).0,
            failures: AtomicU64::new(0),
            expiry: Mutex::new(None),
        });
        slots.insert(key, slot.clone());
        Ok(slot)
    }

    pub(crate) fn request(
        &self,
        state: &Path,
        target: &MemberRef,
        generation: &str,
        id: &str,
        operation: Value,
        trace: &mut Timing,
        verify: impl Fn() -> Result<()>,
    ) -> Result<Value> {
        let op: RpcOperation = serde_json::from_value(operation)
            .map_err(|e| before_submit(ErrorCode::InvalidRequest, e.into()))?;
        let seconds = match &op {
            RpcOperation::DeviceStatus => 45,
            RpcOperation::Assistant {
                operation:
                    weviar_core::assistant::AssistantOperation::Notify { .. }
                    | weviar_core::assistant::AssistantOperation::Withdraw { .. },
            } => 10,
            _ => 30,
        };
        let deadline = tokio::time::Instant::from_std(trace.start + Duration::from_secs(seconds));
        let profile = mesh::current_profile(state)
            .and_then(|p| p.context("本机尚未加入织域。"))
            .map_err(|e| before_submit(ErrorCode::MemberRevoked, e))?;
        let local = MemberRef::from(&profile);
        let slot = self
            .slot((local.clone(), target.clone(), generation.to_owned()))
            .map_err(|e| before_submit(ErrorCode::CapabilityUnavailable, e))?;
        let round = slot.failures.load(Ordering::Acquire);
        let screen = screen_operation(&op);
        let mut retired = slot.retired.subscribe();
        executor()?.block_on(async {
            trace.stage("queue");
            let mut lane = if short_read(&op) {
                let guard = tokio::time::timeout_at(deadline, slot.idle.lock())
                    .await
                    .map_err(|_| {
                        RpcError::before(ErrorCode::DeadlineExceeded, "原生请求排队超时。")
                    })?;
                if slot.failures.load(Ordering::Acquire) != round {
                    return Err(RpcError::before(
                        ErrorCode::ConnectionClosed,
                        "本轮原生连接建立失败。",
                    )
                    .into());
                }
                Some(guard)
            } else {
                None
            };
            trace.stage("prepare");
            verify().map_err(|e| before_submit(ErrorCode::MemberRevoked, e))?;
            if *retired.borrow() {
                return Err(RpcError::before(ErrorCode::MemberRevoked, "连接已失效。").into());
            }
            let ready = match lane.as_mut() {
                Some(guard) => guard.take(),
                None if screen => slot.finished_screen(),
                None => None,
            };
            let mut ready = ready.filter(Client::reusable);
            if let Some(client) = &mut ready {
                if client.outdated().await { ready = None; }
            }
            let mut client = match ready {
                Some(client) => client,
                None => Client::new(state, target.clone())
                    .map_err(|e| before_submit(ErrorCode::CapabilityUnavailable, e))?,
            };
            if client.local != local {
                return Err(RpcError::before(ErrorCode::MemberRevoked, "本机成员已变化。").into());
            }
            let result = {
                let future = client.control_until(id, op, deadline, trace);
                tokio::pin!(future);
                loop {
                    tokio::select! {
                        value = &mut future => break Some(value),
                        _ = retired.changed() => break None,
                        _ = tokio::time::sleep(Duration::from_secs(1)) =>
                            if verify().is_err() { break None; }
                    }
                }
            };
            let Some(result) = result else {
                let fail = if trace.phase == "rpc" {
                    RpcError::unknown
                } else {
                    RpcError::before
                };
                return Err(fail(ErrorCode::MemberRevoked, "原生请求所属连接已失效。").into());
            };
            if result.is_err() {
                if lane.is_some()
                    && matches!(
                        trace.phase,
                        "broker" | "spawn" | "member_relay" | "native_header" | "tls" | "http"
                    )
                {
                    slot.failures.fetch_add(1, Ordering::Release);
                }
                return result;
            }
            trace.stage("check");
            verify().map_err(|e| RpcError::unknown(ErrorCode::MemberRevoked, e.to_string()))?;
            trace.stage("cleanup");
            if client.reusable() {
                if let Some(mut guard) = lane {
                    *guard = Some(client);
                    slot.expire();
                    return result;
                }
                if screen {
                    let mut idle = slot.screen.lock().unwrap();
                    // A retirement drops this slot from the table first.
                    if idle.len() < 2 && !*slot.retired.borrow() {
                        idle.push(client);
                        drop(idle);
                        slot.expire();
                        return result;
                    }
                }
            }
            client.close_control().await;
            result
        })
    }
}

impl Slot {
    /// The most recent session has the most of its reuse window left.
    fn finished_screen(&self) -> Option<Client> {
        let mut idle = self.screen.lock().unwrap();
        idle.retain(Client::reusable);
        idle.pop()
    }

    // One timer per idle lane even when a directory produces a burst of reads.
    // A busy lane already owns the client and reschedules on success.
    fn expire(self: &Arc<Self>) {
        let mut due = tokio::time::Instant::now() + Duration::from_secs(5);
        if self.expiry.lock().unwrap().replace(due).is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep_until(due).await;
                let Some(slot) = weak.upgrade() else { return };
                let mut expiry = slot.expiry.lock().unwrap();
                if let Some(next) = *expiry {
                    if next > tokio::time::Instant::now() {
                        due = next;
                        continue;
                    }
                }
                *expiry = None;
                slot.screen.lock().unwrap().clear();
                if let Ok(mut guard) = slot.idle.try_lock() {
                    *guard = None;
                }
                return;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use weviar_core::android_control::{AndroidControlContext, AndroidControlDispatcher,
        AndroidControlFuture, AndroidControlProvider};
    use weviar_core::rpc::{self, Dispatcher, ReadOnlySnapshot, SnapshotHandler};

    /// The next connection that wants a stream. Questions about the direct path
    /// are answered on the way.
    async fn dialled(listener: &tokio::net::TcpListener, near: &std::sync::atomic::AtomicBool)
        -> Result<(tokio::net::TcpStream, [u8; 104])> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut header = [0; 104];
            socket.read_exact(&mut header).await?;
            if &header[..4] != b"WVQ1" { return Ok((socket, header)); }
            socket.write_all(if near.load(Ordering::SeqCst) { b"OW0" } else { b"O?0" }).await?;
        }
    }

    #[test]
    fn broker_reads_reuse_tls_and_generation_retirement_discards_the_session() -> Result<()> {
        let state = tempfile::tempdir()?;
        let peer = tempfile::tempdir()?;
        let local_keys = NativeCredentials::generate()?;
        let remote_keys = NativeCredentials::generate()?;
        let profile = |dir: &Path, byte: &str, keys: &NativeCredentials| -> Result<mesh::Profile> {
            Ok(mesh::Profile {
                endpoint: byte.repeat(64),
                member: mesh::local_member(dir)?,
                incarnation: byte.repeat(32),
                name: "fixture".into(),
                ssh_access: None,
                native_access: Some(keys.native_access()?),
            })
        };
        let state = state.path();
        let local = profile(state, "a", &local_keys)?;
        let remote = profile(peer.path(), "b", &remote_keys)?;
        node::write_json(&state.join("mesh/profile.json"), &json!(local))?;
        std::fs::create_dir_all(state.join("mesh/native"))?;
        node::write_json(
            &state
                .join("mesh/native")
                .join(format!("{}-{}.json", local.member, local.incarnation)),
            &json!(local_keys),
        )?;
        mesh::create(state, &local)?;
        mesh::admit(state, &remote)?;
        let trust = NativeTrust::from_verified_view(&mesh::export_snapshot(state)?.view)?;
        let source = MemberRef::from(&local);
        let target = MemberRef::from(&remote);
        let tls = NativeTls::new(target.clone(), &remote_keys, trust.clone())?;
        let runtime = executor()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let port = listener.local_addr()?.port();
        std::fs::write(
            state.join("network-broker-v1"),
            format!("WVN2 {port} {}", "ad".repeat(32)),
        )?;
        struct Screen;
        impl AndroidControlProvider for Screen {
            fn control(&self, _: AndroidControlContext, _: Value) -> AndroidControlFuture {
                Box::pin(async { Ok(json!({"supported":true,"granted":true,"enabled":true,"available":true,"locked":false})) })
            }
            fn stop(&self) {}
        }
        let handler = SnapshotHandler::new(ReadOnlySnapshot {
            device_status: json!({"platform":"fixture"}),
            capabilities: vec![json!({"id":"device.status"})],
        });
        let dispatcher = Arc::new(Dispatcher::new("fixture".into(), Arc::new(handler))?);
        dispatcher.set_android_control(Arc::new(AndroidControlDispatcher::new(peer.path(), Arc::new(Screen))?))?;
        let (accepted, wait) = std::sync::mpsc::channel();
        let near = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shorter = near.clone();
        let server = runtime.spawn(async move {
            let mut tasks = Vec::new();
            // One session for reads and one for screen operations. A direct
            // path then exists, but the broker opens one more session on its
            // previous connection before it changes over.
            for path in *b"DDRW" {
                let (mut socket, header) = dialled(&listener, &shorter).await?;
                ensure!(
                    matches!(&header[..4], b"WVN1" | b"WVH1")
                        && &header[36..100] == remote.endpoint.as_bytes(),
                    "wrong target"
                );
                ensure!(header[100] & 0x80 != 0, "the path in use was not asked for");
                socket.write_all(&[b'O', path, b'1']).await?;
                let mut magic = [0; 4];
                socket.read_exact(&mut magic).await?;
                ensure!(magic == tunnel::NATIVE_MAGIC, "missing native header");
                let header: NativeTunnel =
                    tunnel::read_frame(&mut socket, tunnel::HEADER_LIMIT).await?;
                header.validate()?;
                ensure!(
                    header.source == source && header.target == MemberRef::from(&remote),
                    "wrong binding"
                );
                let stream = tls.accept(socket, &source).await?;
                tasks.push(tokio::spawn(rpc::serve(stream, dispatcher.clone(), trust.clone())));
            }
            // The next request after local retirement must dial again.
            let (mut next, _) = dialled(&listener, &shorter).await?;
            next.write_all(b"E00").await?;
            let (mut stalled, _) = dialled(&listener, &shorter).await?;
            accepted.send(())?;
            // Retirement must close the socket without waiting for an ACK.
            assert_eq!(stalled.read(&mut [0; 1]).await?, 0);
            for task in tasks { let _ = task.await; }
            Ok::<_, anyhow::Error>(())
        });
        let pool = Sessions::default();
        let call = |id: &str, generation: &str, operation: Value| {
            let mut trace = Timing::new();
            let result = pool.request(
                state,
                &target,
                generation,
                id,
                operation,
                &mut trace,
                || Ok(()),
            );
            let info = trace.finish(&result);
            (result, info)
        };
        let read = |id: &str, generation: &str| call(id, generation, json!({"method":"capabilities.list"}));
        let barrier = std::sync::Barrier::new(4);
        let attempts = std::thread::scope(|scope| {
            let barrier = &barrier;
            let handles = ["a", "b", "c", "d"].map(|id| {
                scope.spawn(move || {
                    barrier.wait();
                    read(id, "one")
                })
            });
            handles.map(|job| job.join().unwrap())
        });
        let mut traces = Vec::new();
        for (response, trace) in attempts {
            response?;
            traces.push(trace);
        }
        assert_eq!(traces.iter().filter(|t| t["rpc_reused"] == true).count(), 3);
        let start = traces.iter().find(|t| t["rpc_reused"] == false).unwrap();
        assert_eq!(start["route"], "direct");
        assert_eq!(start["quic_reused"], true);
        assert!(start["stages_us"]["tls"].is_number());
        let (second, warm) = read("second", "one");
        second?;
        assert_eq!(warm["rpc_reused"], true);
        assert!(warm["stages_us"].get("broker").is_none());
        // A screen operation never waits for the read lane, but the next one
        // continues on the finished session instead of repeating TLS.
        let (opened, trace) = call("open", "one",
            json!({"method":"android","operation":{"method":"android.control.open"}}));
        assert_eq!(trace["rpc_reused"], false);
        let (closed, trace) = call("close", "one", json!({"method":"android","operation":{
            "method":"android.control.close","session_id":opened?["session_id"]}}));
        closed?;
        assert_eq!(trace["rpc_reused"], true);
        // Continuous use must not hold on to the longer path, not even after
        // a session that was meant for the direct one but did not get it.
        for (route, own) in [(Some("relay"), false), (Some("direct"), true), (None, true)] {
            near.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            let (opened, trace) = call("again", "one",
                json!({"method":"android","operation":{"method":"android.control.open"}}));
            assert_eq!(trace["rpc_reused"], route.is_none());
            if let Some(route) = route {
                assert_eq!((&trace["route"], &trace["own_direct_path"]), (&json!(route), &json!(own)));
            }
            // Closing continues on that session, however long this has taken.
            near.store(false, Ordering::SeqCst);
            call("end", "one", json!({"method":"android","operation":{
                "method":"android.control.close","session_id":opened?["session_id"]}})).0?;
        }
        pool.forget(Some(&target.endpoint));
        let (third, failed) = read("third", "two");
        assert!(third.is_err());
        assert_eq!(failed["failed_at"], "broker");
        assert_eq!(failed["execution"], "not_started");
        assert_eq!(failed["submission"], "not_started");
        assert!(!failed.to_string().contains(&target.endpoint));
        std::thread::scope(|scope| {
            let stalled = scope.spawn(|| read("fourth", "two"));
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            pool.forget(Some(&target.endpoint));
            let (result, trace) = stalled.join().unwrap();
            assert!(result.is_err());
            assert_eq!(trace["submission"], "not_started");
            assert_eq!(trace["failed_at"], "broker");
            assert_eq!(trace["error_code"], "member_revoked");
        });
        runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(3), server).await })???;
        Ok(())
    }

    #[test]
    fn only_short_reads_queue_on_the_shared_rpc_client() {
        assert!(!short_read(&RpcOperation::DeviceStatus));
        assert!(!short_read(&RpcOperation::Android {
            operation: AndroidOperation::Close {
                session_id: "x".into()
            }
        }));
        assert!(short_read(&RpcOperation::Android {
            operation: AndroidOperation::Status
        }));
        assert!(screen_operation(&RpcOperation::Android {
            operation: AndroidOperation::Close {
                session_id: "x".into()
            }
        }));
        assert!(!screen_operation(&RpcOperation::Android {
            operation: AndroidOperation::Status
        }));
        assert!(!screen_operation(&RpcOperation::DeviceStatus));
    }
}
