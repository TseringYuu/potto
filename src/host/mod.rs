pub mod protocol;
pub mod session;
pub mod watcher;
pub mod window;

use crate::core::manifest::AppManifest;
use crate::core::pak::PakArchive;
use crate::core::policy::PermissionPolicy;
use crate::sys::events::EventBus;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

pub fn socket_path_for_dir(app_dir: &Path) -> PathBuf {
    let canon = app_dir.canonicalize().unwrap_or_else(|_| app_dir.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    let hash = hex::encode(hasher.finalize());
    std::env::temp_dir().join(format!("potto-{}.sock", &hash[..12]))
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: Value,
}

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
    DevReload,
}

pub struct SharedAppState {
    pub app_dir: PathBuf,
    pub manifest: AppManifest,
    pub policy: PermissionPolicy,
    pub events: Arc<EventBus>,
    pub pak: Option<Arc<PakArchive>>,
    pub import_map: BTreeMap<String, String>,
    pub session_token: String,
    pub reload_epoch: u64,
    pub headless: bool,
}
