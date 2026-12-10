//! Small local connection history. It records transport phases and observed
//! paths, never RPC bodies, membership tickets, proofs or private credentials.
use iroh::endpoint::Connection;
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}}, time::Instant};

const HISTORY_LIMIT: usize = 16;

#[derive(Clone, Serialize)]
struct Step {
    phase: &'static str,
    elapsed_ms: u64,
}

#[derive(Clone, Serialize)]
struct Record {
    id: u64,
    direction: &'static str,
    run_epoch: u64,
    request_id: Option<String>,
    started_at_ms: u64,
    elapsed_ms: u64,
    phase: &'static str,
    status: &'static str,
    /// Populated only after Iroh authenticates this peer, never from a hint.
    peer_endpoint: Option<String>,
    paths: Value,
    /// Unauthenticated dial inputs and candidate snapshots; never selected paths.
    dial_hint: Option<Value>,
    known_addresses: Vec<Value>,
    incoming_path: Option<Value>,
    close_reason: Option<String>,
    steps: Vec<Step>,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct Diagnostics {
    next_id: AtomicU64,
    records: Mutex<VecDeque<Record>>,
}

impl Diagnostics {
    pub(super) fn begin(self: &Arc<Self>, epoch: u64, direction: &'static str,
        request_id: Option<String>) -> Trace
    {
        let record = Record {
            id: self.next_id.fetch_add(1, Ordering::Relaxed) + 1,
            direction, run_epoch: epoch, request_id, started_at_ms: super::unix_ms(),
            elapsed_ms: 0, phase: "created", status: "running", peer_endpoint: None,
            paths: json!([]), dial_hint: None, known_addresses: Vec::new(),
            incoming_path: None, close_reason: None,
            steps: vec![Step { phase: "created", elapsed_ms: 0 }], error: None,
        };
        self.publish(record.clone());
        Trace { store: self.clone(), record, started: Instant::now(), connection: None, finished: false }
    }

    pub(super) fn snapshot(&self) -> Value {
        match self.records.lock() {
            Ok(records) => json!(&*records),
            Err(_) => json!({"unavailable":true}),
        }
    }

    fn publish(&self, record: Record) {
        if let Ok(mut records) = self.records.lock() {
            if let Some(old) = records.iter_mut().find(|old| old.id == record.id) {
                *old = record;
            } else {
                records.push_back(record);
                while records.len() > HISTORY_LIMIT { records.pop_front(); }
            }
        }
    }
}

pub(super) struct Trace {
    store: Arc<Diagnostics>,
    record: Record,
    started: Instant,
    connection: Option<Connection>,
    finished: bool,
}

impl Trace {
    fn sample(&self) -> Record {
        let mut record = self.record.clone();
        record.elapsed_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if let Some(connection) = &self.connection {
            let paths = crate::iroh_transport::paths(connection);
            // Closing a connection can remove all paths. Retain the last real
            // sample (whose own observation timestamp remains unchanged).
            if paths.as_array().is_some_and(|paths| !paths.is_empty()) { record.paths = paths; }
            record.close_reason = connection.close_reason().map(|reason|
                reason.to_string().chars().take(1024).collect());
        }
        record
    }

    pub(super) fn phase(&mut self, phase: &'static str) {
        self.record = self.sample();
        if self.record.phase != phase {
            self.record.phase = phase;
            self.record.steps.push(Step { phase, elapsed_ms: self.record.elapsed_ms });
        }
        self.store.publish(self.record.clone());
    }

    pub(super) fn dial(&mut self, observation: crate::iroh_transport::DialObservation) {
        use crate::iroh_transport::DialObservation;
        match observation {
            DialObservation::Phase(phase) => { self.phase(phase); return; }
            DialObservation::Hint(hint) => self.record.dial_hint = Some(hint),
            DialObservation::KnownAddresses(sample) => {
                if self.record.known_addresses.len() == 2 { self.record.known_addresses.remove(0); }
                self.record.known_addresses.push(sample);
            }
        }
        self.store.publish(self.sample());
    }

    pub(super) fn incoming(&mut self, incoming: &iroh::endpoint::Incoming) {
        self.record.incoming_path = Some(crate::iroh_transport::incoming_path(incoming));
        self.store.publish(self.sample());
    }

    pub(super) fn connection(&mut self, connection: &Connection) {
        self.record.peer_endpoint = Some(connection.remote_id().to_string());
        self.connection = Some(connection.clone());
        self.store.publish(self.sample());
    }

    pub(super) fn finish(&mut self, status: &'static str, error: Option<&str>) {
        self.record = self.sample();
        self.record.status = status;
        self.record.error = error.map(|value| value.chars().take(1024).collect());
        self.store.publish(self.record.clone());
        self.finished = true;
    }

    pub(super) fn snapshot(&self) -> Value { json!(self.sample()) }

    pub(super) fn paths(&self) -> Value { self.sample().paths }
}

impl Drop for Trace {
    fn drop(&mut self) {
        if !self.finished { self.finish("interrupted", Some("连接任务被取消或运行时已停止。")); }
    }
}
