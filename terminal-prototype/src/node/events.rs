//! One sampler for all node-panel subscriptions. Debounced events wake it
//! immediately; a slow consumer receives a delta from its own last frame.
use super::service::Node;
use crate::panel::PanelFrame;
use bytes::Bytes;
use http_body_util::StreamBody;
use hyper::body::Frame;
use serde_json::{Map, Value};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio_stream::wrappers::ReceiverStream;

const CLIENTS: usize = 6;
const HEARTBEAT: Bytes = Bytes::from_static(b": heartbeat\n\n");
type Item = Result<Frame<Bytes>, Infallible>;
pub type Body = StreamBody<ReceiverStream<Item>>;

struct Publication {
    frame: PanelFrame,
    full: OnceLock<Bytes>,
    patch: Mutex<Option<(Weak<Publication>, Bytes)>>,
}
impl Publication {
    fn new(frame: PanelFrame) -> Self {
        Self {
            frame,
            full: OnceLock::new(),
            patch: Mutex::new(None),
        }
    }
    fn event(&self, previous: Option<&Arc<Self>>) -> Bytes {
        let Some(prev) = previous else {
            return self
                .full
                .get_or_init(|| Bytes::from(self.frame.event(None)))
                .clone();
        };
        let mut cached = self.patch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((from, bytes)) = cached.as_ref() {
            if from.ptr_eq(&Arc::downgrade(prev)) {
                return bytes.clone();
            }
        }
        let bytes = Bytes::from(self.frame.event(Some(&prev.frame)));
        *cached = Some((Arc::downgrade(prev), bytes.clone()));
        bytes
    }
}

pub struct Events {
    slots: Arc<Semaphore>,
    wake: Notify,
    current: watch::Sender<Option<Arc<Publication>>>,
    stop: watch::Sender<bool>,
}
struct Subscription {
    events: Arc<Events>,
    permit: Option<OwnedSemaphorePermit>,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.events.wake.notify_one();
    }
}

struct Producer {
    value: Option<Map<String, Value>>,
    frame: Option<Arc<Publication>>,
}
impl Producer {
    fn empty() -> Self {
        Self {
            value: None,
            frame: None,
        }
    }
    fn capture(&mut self, value: Value) -> bool {
        let Value::Object(map) = value else {
            return self.clear();
        };
        let next = PanelFrame::capture(
            self.frame.as_ref().map(|f| &f.frame),
            self.value.as_ref(),
            &map,
        );
        let changed = if let Some(frame) = next {
            self.frame = Some(Arc::new(Publication::new(frame)));
            true
        } else {
            false
        };
        self.value = Some(map);
        changed
    }
    fn clear(&mut self) -> bool {
        self.value = None;
        self.frame.take().is_some()
    }
}

impl Events {
    pub fn start(node: Arc<Node>) -> Arc<Self> {
        let (current, _) = watch::channel(None);
        let (stop, _) = watch::channel(false);
        let hub = Arc::new(Self {
            slots: Arc::new(Semaphore::new(CLIENTS)),
            wake: Notify::new(),
            current,
            stop,
        });
        let task = hub.clone();
        tokio::spawn(async move {
            task.sample(node).await;
        });
        hub
    }
    pub fn wake(&self) {
        self.wake.notify_one();
    }
    pub fn close(&self) {
        self.stop.send_replace(true);
        self.wake();
    }
    pub fn subscribe(self: &Arc<Self>) -> Option<Body> {
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return None;
        }
        let permit = self.slots.clone().try_acquire_owned().ok()?;
        let subscription = Subscription {
            events: self.clone(),
            permit: Some(permit),
        };
        let mut updates = self.current.subscribe();
        let (tx, rx) = mpsc::channel(1);
        self.wake();
        tokio::spawn(async move {
            let _subscription = subscription;
            let mut previous: Option<Arc<Publication>> = None;
            loop {
                let capacity = tokio::select! {result=tx.reserve()=>match result{Ok(v)=>v,Err(_)=>break},_=stop.changed()=>break};
                let value = updates.borrow_and_update().clone();
                let bytes = match &value {
                    Some(cur) if previous.as_ref().is_none_or(|p| !Arc::ptr_eq(cur, p)) => {
                        cur.event(previous.as_ref())
                    }
                    _ => HEARTBEAT,
                };
                if value.is_some() {
                    previous = value;
                }
                capacity.send(Ok(Frame::data(bytes)));
                tokio::select! {
                    _=tx.closed()=>break,
                    _=stop.changed()=>break,
                    result=updates.changed()=>if result.is_err(){break;},
                    _=tokio::time::sleep(Duration::from_secs(12))=>{},
                }
            }
        });
        Some(StreamBody::new(ReceiverStream::new(rx)))
    }
    async fn sample(&self, node: Arc<Node>) {
        let mut producer = Producer::empty();
        while !*self.stop.borrow() {
            if self.slots.available_permits() == CLIENTS {
                if producer.clear() {
                    self.current.send_replace(None);
                }
                self.wake.notified().await;
                continue;
            }
            let node = node.clone();
            let sample = tokio::task::spawn_blocking(move || {
                let (changed, active) = match node.events_panel() {
                    Ok((value, active)) => (producer.capture(value), active),
                    Err(_) => (producer.clear(), true),
                };
                (producer, changed, active)
            })
            .await;
            let active = match sample {
                Ok((next, changed, active)) => {
                    producer = next;
                    if changed {
                        self.current.send_replace(producer.frame.clone());
                    }
                    active
                }
                Err(_) => {
                    producer = Producer::empty();
                    self.current.send_replace(None);
                    true
                }
            };
            tokio::select! {
                _=self.wake.notified()=>{},
                _=tokio::time::sleep(Duration::from_secs(if active{1}else{5}))=>{},
            }
        }
        self.current.send_replace(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn unchanged_fields_and_slow_consumers_share_immutable_encodings() {
        let mut p = Producer::empty();
        assert!(p.capture(json!({"x":"一","y":[1]})));
        let first = p.frame.clone().unwrap();
        assert!(!p.capture(json!({"y":[1],"x":"一"})));
        assert!(p.capture(json!({"x":"二","y":[2]})));
        let middle = p.frame.clone().unwrap();
        assert!(p.capture(json!({"x":"一","y":[2]})));
        let last = p.frame.clone().unwrap();
        let bytes = last.event(Some(&first));
        assert_eq!(&bytes[..], b"event: patch\ndata: {\"y\":[2]}\n\n");
        assert_eq!(bytes.as_ptr(), last.event(Some(&first)).as_ptr());
        assert_ne!(bytes, last.event(Some(&middle)));
        assert!(p.clear());
    }
}
