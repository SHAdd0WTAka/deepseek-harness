//! In-process plugin/event bus. Listeners subscribe by topic and receive
//! payloads asynchronously; subscriptions are disposers, mirroring Cordis
//! `ctx.on()` effects for the Rust runtime.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, broadcast};

use crate::util::now_ms;

#[derive(Debug, Clone)]
pub struct EventEnvelope {
    pub topic: String,
    pub time: u64,
    pub payload: serde_json::Value,
}

#[derive(Clone, Default)]
pub struct EventBus {
    sender: Arc<Mutex<Option<broadcast::Sender<EventEnvelope>>>>,
    capacity: usize,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            sender: Arc::new(Mutex::new(None)),
            capacity: 2048,
        }
    }

    async fn tx(&self) -> broadcast::Sender<EventEnvelope> {
        let mut guard = self.sender.lock().await;
        if let Some(tx) = guard.as_ref() {
            return tx.clone();
        }
        let (tx, _) = broadcast::channel(self.capacity);
        *guard = Some(tx.clone());
        tx
    }

    /// Publish one fire-and-forget event.
    pub async fn emit(&self, topic: impl Into<String>, payload: serde_json::Value) {
        let tx = self.tx().await;
        let _ = tx.send(EventEnvelope {
            topic: topic.into(),
            time: now_ms(),
            payload,
        });
    }

    /// Subscribe to every event; callers filter by topic prefix.
    pub async fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx().await.subscribe()
    }
}

/// A simple topic-keyed hook table used by tool and agent extension points
/// (parallel to `ctx.on` / `ctx.waterfall`). Hooks are synchronous transforms
/// over JSON values and return `None` to delegate to the next listener.
pub type HookFn = Arc<dyn Fn(serde_json::Value) -> Option<serde_json::Value> + Send + Sync>;

#[derive(Clone, Default)]
pub struct HookRegistry {
    hooks: Arc<std::sync::RwLock<HashMap<String, Vec<HookFn>>>>,
}

impl HookRegistry {
    pub fn on(&self, topic: &str, hook: HookFn) -> HookDisposer {
        let mut guard = self.hooks.write().unwrap();
        guard.entry(topic.to_string()).or_default().push(hook);
        let hooks = self.hooks.clone();
        let key = topic.to_string();
        let index = guard.get(topic).map(|v| v.len() - 1).unwrap_or(0);
        let id = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        HookDisposer {
            hooks,
            key,
            index,
            disposed: id,
        }
    }

    /// Run the first hook that claims the value, else return the input.
    pub fn waterfall(&self, topic: &str, value: serde_json::Value) -> serde_json::Value {
        let guard = self.hooks.read().unwrap();
        if let Some(list) = guard.get(topic) {
            for hook in list.iter().rev() {
                if let Some(result) = hook(value.clone()) {
                    return result;
                }
            }
        }
        value
    }

    pub fn topics(&self) -> Vec<String> {
        self.hooks.read().unwrap().keys().cloned().collect()
    }
}

pub struct HookDisposer {
    hooks: Arc<std::sync::RwLock<HashMap<String, Vec<HookFn>>>>,
    key: String,
    index: usize,
    disposed: Arc<std::sync::atomic::AtomicBool>,
}

impl HookDisposer {
    pub fn dispose(self) {
        if self.disposed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut guard = self.hooks.write().unwrap();
        if let Some(list) = guard.get_mut(&self.key) {
            if self.index < list.len() {
                list.remove(self.index);
            }
        }
    }
}
