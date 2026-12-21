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

pub fn app_origin() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "https://potto.localhost"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "potto://localhost"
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
