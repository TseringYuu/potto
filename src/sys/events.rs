use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

const MAX_EVENTS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEvent {
    pub seq: u64,
    pub ts_ms: u128,
    pub action: String,
    pub payload: Value,
}

pub struct EventBus {
    queue: Mutex<(u64, VecDeque<AppEvent>)>,
    notify: Notify,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new((0, VecDeque::new())),
            notify: Notify::new(),
        }
    }

    pub fn push(&self, action: String, payload: Value) -> AppEvent {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let mut guard = self.queue.lock().unwrap();
        guard.0 += 1;
        let evt = AppEvent {
            seq: guard.0,
            ts_ms,
            action,
            payload,
        };
        if guard.1.len() >= MAX_EVENTS {
            guard.1.pop_front();
        }
        guard.1.push_back(evt.clone());
        drop(guard);
        self.notify.notify_waiters();
        evt
    }

    #[cfg(feature = "dev-cli")]
    pub fn drain(&self) -> Vec<AppEvent> {
        let mut guard = self.queue.lock().unwrap();
        guard.1.drain(..).collect()
    }

    #[cfg(feature = "dev-cli")]
    pub async fn wait_and_drain(&self, wait_ms: u64) -> Vec<AppEvent> {
        let initial = self.drain();
        if !initial.is_empty() || wait_ms == 0 {
            return initial;
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(wait_ms.min(30_000)),
            self.notify.notified(),
        )
        .await;
        self.drain()
    }
}

pub fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    if method != "events.emit" {
        return Err((
            "UNKNOWN_METHOD",
            format!("unknown events method '{method}'"),
        ));
    }
    let action = required_str(params, "action")?.to_string();
    let payload = params.get("payload").cloned().unwrap_or(Value::Null);

    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    guard
        .policy
        .check_events()
        .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
    let evt = guard.events.push(action, payload);
    Ok(json!({ "ok": true, "seq": evt.seq }))
}
