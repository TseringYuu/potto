#[cfg(target_os = "macos")]
pub mod macos_menu;
pub mod protocol;
#[cfg(feature = "dev-cli")]
pub mod session;
#[cfg(feature = "dev-cli")]
pub mod watcher;
pub mod window;

use crate::core::manifest::AppManifest;
use crate::core::pak::PakArchive;
use crate::core::policy::PermissionPolicy;
use crate::sys::events::EventBus;
#[cfg(feature = "dev-cli")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "dev-cli")]
use serde_json::Value;
#[cfg(feature = "dev-cli")]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(feature = "dev-cli")]
use std::collections::VecDeque;
#[cfg(feature = "dev-cli")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "dev-cli")]
use std::sync::Mutex;
use tokio::sync::oneshot;

pub const PROTOCOL_SCHEME: &str = "potto";

/// Sanitizes an app ID into a valid lowercase DNS hostname so each Potto app runs in its own
/// isolated WebView origin (`localStorage`, `IndexedDB`, `CacheStorage` never leak across apps).
pub fn sanitize_origin_host(app_id: &str) -> String {
    let mut labels: Vec<String> = Vec::new();
    for raw_label in app_id.split('.') {
        let cleaned: String = raw_label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = cleaned.trim_matches('-');
        if !trimmed.is_empty() {
            let truncated = if trimmed.len() > 63 {
                trimmed[..63].trim_end_matches('-')
            } else {
                trimmed
            };
            if !truncated.is_empty() {
                labels.push(truncated.to_string());
            }
        }
    }
    if labels.is_empty() {
        "app".to_string()
    } else {
        labels.join(".")
    }
}

pub fn app_origin_for_id(app_id: &str) -> String {
    let host = sanitize_origin_host(app_id);
    #[cfg(target_os = "windows")]
    {
        // wry's WebView2 custom protocol workaround intercepts `https://{scheme}.*`
        format!("https://{PROTOCOL_SCHEME}.{host}.localhost")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("{PROTOCOL_SCHEME}://{host}")
    }
}

#[cfg(feature = "dev-cli")]
pub fn socket_path_for_dir(app_dir: &Path) -> PathBuf {
    let canon = app_dir.canonicalize().unwrap_or_else(|_| app_dir.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    let hash = hex::encode(hasher.finalize());
    std::env::temp_dir().join(format!("potto-{}.sock", &hash[..12]))
}

#[cfg(feature = "dev-cli")]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SessionCommand {
    Ping,
    Eval,
    Inspect { screenshot: Option<String> },
    Act { action: Value },
    Events { wait_ms: u64 },
    PushEvent { event: Value },
    Stop,
}

#[cfg(feature = "dev-cli")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: Value,
}

#[cfg(feature = "dev-cli")]
impl SessionReply {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            error: None,
            data,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: Value::Null,
        }
    }
}

pub enum HostEvent {
    #[cfg(feature = "dev-cli")]
    SessionCall {
        command: SessionCommand,
        reply: oneshot::Sender<SessionReply>,
    },
    WebViewIpc {
        raw: String,
    },
    EvalScript {
        script: String,
    },
    SetTitle {
        title: String,
    },
    Resize {
        width: u32,
        height: u32,
    },
    SetZoom {
        scale: f64,
    },
    SetCloseGuard {
        enabled: bool,
    },
    StartDragging,
    ToggleMaximize,
    CloseWindow,
    QueryFullscreen {
        reply: oneshot::Sender<bool>,
    },
    #[cfg(feature = "dev-cli")]
    DevReload,
    #[cfg(feature = "dev-cli")]
    BootTimeout {
        epoch: u64,
    },
}

pub struct SharedAppState {
    #[allow(dead_code)]
    pub app_dir: PathBuf,
    pub manifest: AppManifest,
    pub policy: PermissionPolicy,
    pub events: Arc<EventBus>,
    pub pak: Option<Arc<PakArchive>>,
    pub import_map: BTreeMap<String, String>,
    pub session_token: String,
    #[allow(dead_code)]
    pub reload_epoch: u64,
    pub headless: bool,
    #[cfg(feature = "dev-cli")]
    pub mock_dialogs: Arc<Mutex<VecDeque<Option<PathBuf>>>>,
    #[cfg(feature = "dev-cli")]
    pub failed_requests: Arc<Mutex<Vec<(u16, String)>>>,
}
