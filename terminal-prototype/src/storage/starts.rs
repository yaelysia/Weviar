//! Copies that are still being checked: what they are waiting for, how long
//! each step took, and whether somebody cancelled them before they started.
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Quick starts need no explanation.
const SLOW: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct Starts(Mutex<HashMap<String, Start>>);

struct Start {
    holders: usize,
    cancelled: bool,
    begun: Instant,
    steps: Vec<(&'static str, Instant)>,
}

/// Preparing the dispatch and preparing the copy itself share one record when
/// both happen on this node.
pub(crate) struct Stage {
    starts: Arc<Starts>,
    id: String,
}

impl Starts {
    pub(crate) fn enter(self: &Arc<Self>, id: &str) -> Stage {
        self.0.lock().unwrap().entry(id.to_owned()).or_insert_with(|| Start {
            holders: 0, cancelled: false, begun: Instant::now(), steps: Vec::new(),
        }).holders += 1;
        Stage { starts: Arc::clone(self), id: id.to_owned() }
    }

    pub(crate) fn cancel(&self, id: &str) {
        if let Some(start) = self.0.lock().unwrap().get_mut(id) { start.cancelled = true; }
    }

    pub(crate) fn current(&self, id: &str) -> Option<&'static str> {
        self.0.lock().unwrap().get(id)?.steps.last().map(|(name, _)| *name)
    }
}

impl Stage {
    fn read<T>(&self, f: impl FnOnce(&mut Start) -> T) -> T {
        f(self.starts.0.lock().unwrap().get_mut(&self.id).expect("held by this stage"))
    }

    pub(crate) fn at(&self, name: &'static str) {
        self.read(|start| start.steps.push((name, Instant::now())));
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.read(|start| start.cancelled)
    }

    /// Called right before something is published that can start a worker.
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.cancelled(), "复制已在准备期间取消，没有开始。");
        Ok(())
    }

    /// Milliseconds of each step, if the start was slow enough to matter.
    pub(crate) fn slow(&self) -> Option<Value> {
        self.read(|start| (start.begun.elapsed() >= SLOW).then(|| start.times(Instant::now())))
    }
}

impl Start {
    fn times(&self, now: Instant) -> Value {
        let ends = self.steps.iter().skip(1).map(|(_, at)| *at).chain([now]);
        let mut times = serde_json::Map::new();
        for ((name, at), end) in self.steps.iter().zip(ends) {
            let spent = end.saturating_duration_since(*at).as_millis() as u64;
            let sum = times.get(*name).and_then(Value::as_u64).unwrap_or(0) + spent;
            times.insert((*name).to_owned(), json!(sum));
        }
        Value::Object(times)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let mut starts = self.starts.0.lock().unwrap();
        if let Some(start) = starts.get_mut(&self.id) {
            start.holders -= 1;
            if start.holders == 0 { starts.remove(&self.id); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_add_up_and_a_cancelled_start_is_forgotten_with_its_last_holder() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let start = Start { holders: 1, cancelled: false, begun: now,
            steps: vec![("路径", at(0)), ("准备", at(300)), ("路径", at(1000))] };
        assert_eq!(start.times(at(1500)), json!({"路径":800,"准备":700}));

        let starts = Arc::new(Starts::default());
        let outer = starts.enter("copy");
        let inner = starts.enter("copy");
        inner.at("检查");
        starts.cancel("copy");
        assert!(outer.check().is_err() && outer.slow().is_none());
        drop(inner);
        assert_eq!((outer.cancelled(), starts.current("copy")), (true, Some("检查")));
        drop(outer);
        assert_eq!(starts.current("copy"), None);
        assert!(starts.enter("copy").check().is_ok());
    }
}
