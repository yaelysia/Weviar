//! One structured request and its reply. A request that its target can recognize
//! again may use a second channel when the first one went silent or broke.
use super::{spare::{Channel, Event}, *};
use std::sync::mpsc::{self, RecvTimeoutError};

/// A channel that has been ready for a while answers within a round trip, a new
/// one also has to log in and start the remote helper.
const READY_ACK: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 6000 });
const FRESH_ACK: Duration = Duration::from_millis(if cfg!(test) { 2000 } else { 20000 });
const RETRY: Duration = Duration::from_millis(500);
const ATTEMPTS: usize = 3;
const MAX_REPLY: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(in crate::node) struct Plan {
    /// Time for connecting, executing and answering. MCP clients give up on a
    /// call after a minute, the node has to report before that.
    pub budget: Duration,
    /// Executing the same request again only returns the first outcome.
    pub repeatable: bool,
    /// The target confirms a complete request before acting on it.
    pub acknowledged: bool,
}

/// No reply arrived in time. The command may still be running.
#[derive(Debug)]
pub(in crate::node) struct Lost { pub received: bool }
impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("未及时收到目标账户的完整执行结果；写操作可能已受理，请查询原任务，勿盲目重试")
    }
}
impl std::error::Error for Lost {}

struct Attempt {
    channel: spare::Submitted,
    reply: Vec<u8>,
    received: bool,
    open: bool,
}

/// The helper prints one line. Anything blank before it is its confirmation.
fn complete(reply: &[u8]) -> bool {
    reply.iter().position(|b| !b.is_ascii_whitespace()).is_some_and(|start| reply[start..].contains(&b'\n'))
}

impl Peers {
    pub(super) fn exchange(&self, key: &Credential, wrapper: &str, request: Vec<u8>, plan: Plan) -> Result<Vec<u8>> {
        let deadline = Instant::now() + plan.budget;
        let revoked = || self.checked(&lock(&self.inner), &key.0, &key.1, &key.2).err();
        // Resolve the command first, a revoked pairing must not use a spare.
        let argv = self.ssh(&key.0, &key.1, &key.2)?;
        let (events, incoming) = mpsc::channel();
        let mut attempts: Vec<Attempt> = Vec::new();
        let mut next = Some(Instant::now());
        loop {
            if next.is_some_and(|at| Instant::now() >= at) {
                let ready = if attempts.is_empty() { self.spares.take(key, wrapper) } else { None };
                let channel = match ready { Some(channel) => channel, None => Channel::start(&argv, wrapper)? };
                let patience = if channel.age() > FRESH_ACK { READY_ACK } else { FRESH_ACK };
                let channel = channel.submit(request.clone(), attempts.len(), events.clone())?;
                attempts.push(Attempt { channel, reply: Vec::new(), received: false, open: true });
                // Connect the next channel while this request is already on its way.
                if attempts.len() == 1 { self.warm(key, wrapper); }
                next = (plan.repeatable && plan.acknowledged && attempts.len() < ATTEMPTS)
                    .then(|| Instant::now() + patience);
            }
            let received = attempts.iter().any(|attempt| attempt.received);
            let now = Instant::now();
            if now >= deadline { return Err(Lost { received }.into()); }
            // Confirmed requests are only repeated after their channel broke.
            if received && attempts.iter().any(|attempt| attempt.open && attempt.received) { next = None; }
            let until = next.unwrap_or(deadline).min(deadline).min(now + Duration::from_millis(50));
            let event = incoming.recv_timeout(until.saturating_duration_since(now));
            if let Some(error) = revoked() { return Err(error); }
            let (index, chunk) = match event {
                Ok(Event(index, chunk)) => (index, chunk),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => continue,
            };
            let attempt = &mut attempts[index];
            if let Some(chunk) = chunk {
                attempt.received = true;
                attempt.reply.extend_from_slice(&chunk);
                ensure!(attempt.reply.len() <= MAX_REPLY, "节点响应过大。");
                // Do not wait for the SSH process: a descendant of the remote
                // command can hold the channel open after the helper is done.
                if complete(&attempt.reply) { return Ok(std::mem::take(&mut attempt.reply)); }
                continue;
            }
            attempt.open = false;
            // A process that outlives its output has lost the connection as well.
            let (status, errors) = attempt.channel.finish()?;
            if status.is_some_and(|status| status.success()) && !attempt.reply.trim_ascii().is_empty() {
                return Ok(std::mem::take(&mut attempt.reply));
            }
            let transport = status.is_none_or(|status| status.code() == Some(255));
            if transport {
                if let Some(notice) = super::super::super::mesh_gateway::locked_account(&errors) { bail!("{notice}"); }
            }
            // An unreachable target gets one more try, a running command the rest.
            if transport && plan.repeatable && attempts.len() < if received { ATTEMPTS } else { 2 } {
                next = Some(Instant::now() + RETRY);
            } else if !attempts.iter().any(|attempt| attempt.open) {
                // An exhausted transport can lose every reply after execution,
                // just like a deadline. Preserve the caller's receipt path.
                if plan.acknowledged && (transport || received) {
                    return Err(Lost { received }.into());
                }
                bail!("目标账户的 Workbench 结构化执行组件不可用或连接中断，请检查实际状态");
            }
        }
    }
}
