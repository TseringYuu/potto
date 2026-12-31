#[cfg(target_os = "macos")]
pub mod macos_hooks;
#[cfg(target_os = "macos")]
pub mod macos_hotkey;
#[cfg(target_os = "macos")]
pub mod macos_menu;
pub mod navigation;
pub mod protocol;
#[cfg(feature = "dev-cli")]
pub mod session;
pub mod standalone;
#[cfg(feature = "dev-cli")]
pub mod watcher;
pub mod window;
pub mod windows_chrome;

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
use std::sync::{Arc, Mutex};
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
    let canon = app_dir
        .canonicalize()
        .unwrap_or_else(|_| app_dir.to_path_buf());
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
impl SessionCommand {
    /// Whether the page itself has to answer.
    pub fn needs_page(&self) -> bool {
        match self {
            Self::Inspect { .. } => true,
            Self::Act { action } => !matches!(
                action.get("op").and_then(Value::as_str),
                Some("resize" | "mock_dialog")
            ),
            _ => false,
        }
    }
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
        label: String,
        raw: String,
    },
    /// A new document replaced the previous one in this window (reload or navigation). Arrives
    /// before any message from the new document.
    PageCommitted {
        label: String,
    },
    /// A file the page asked for has been read in the background.
    AssetReady {
        responder: wry::RequestAsyncResponder,
        response: http::Response<std::borrow::Cow<'static, [u8]>>,
    },
    EvalScript {
        label: Option<String>,
        script: String,
    },
    SetTitle {
        label: String,
        title: String,
    },
    Resize {
        label: String,
        width: u32,
        height: u32,
    },
    SetZoom {
        label: String,
        scale: f64,
    },
    SetCloseGuard {
        label: String,
        enabled: bool,
    },
    StartDragging {
        label: String,
    },
    ToggleMaximize {
        label: String,
    },
    CloseWindow {
        label: String,
    },
    /// The user wants to quit, but a window has a close guard.
    #[cfg(target_os = "macos")]
    QuitRequested,
    QueryFullscreen {
        label: String,
        reply: oneshot::Sender<bool>,
    },
    OpenWindow {
        options: serde_json::Value,
        reply: oneshot::Sender<Result<serde_json::Value, String>>,
    },
    ListWindows {
        reply: oneshot::Sender<Vec<String>>,
    },
    FocusWindow {
        label: String,
        reply: oneshot::Sender<bool>,
    },
    EmitWindowMessage {
        from: String,
        target: String,
        event: String,
        payload: serde_json::Value,
    },
    SetCustomMenu {
        menus: Vec<serde_json::Value>,
        reply: oneshot::Sender<bool>,
    },
    SetTray {
        title: Option<String>,
        tooltip: Option<String>,
        icon_bytes: Option<Vec<u8>>,
        items: Option<Vec<serde_json::Value>>,
        reply: oneshot::Sender<bool>,
    },
    RemoveTray {
        reply: oneshot::Sender<bool>,
    },
    RegisterShortcut {
        accelerator: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    UnregisterShortcut {
        accelerator: String,
        reply: oneshot::Sender<bool>,
    },
    ListShortcuts {
        reply: oneshot::Sender<Vec<String>>,
    },
    MenuClick {
        id: String,
    },
    TrayClick {
        id: String,
    },
    GlobalShortcut {
        accelerator: String,
    },
    /// The native WebView renderer/content process crashed or was killed by OS memory pressure.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    RendererProcessTerminated,
    #[cfg(feature = "dev-cli")]
    DevReload,
    /// Time to see whether the page has started.
    #[cfg(feature = "dev-cli")]
    BootCheck {
        epoch: u64,
    },
}

pub struct SharedAppState {
    #[allow(dead_code)]
    pub app_dir: PathBuf,
    pub manifest: AppManifest,
    pub policy: PermissionPolicy,
    pub db_conn: Arc<Mutex<Option<(PathBuf, rusqlite::Connection)>>>,
    pub events: Arc<EventBus>,
    pub pak: Option<Arc<PakArchive>>,
    pub import_map: BTreeMap<String, String>,
    pub session_token: String,
    #[allow(dead_code)]
    pub reload_epoch: u64,
    pub headless: bool,
    /// Where file reads for the page run.
    pub io: tokio::runtime::Handle,
    #[cfg(feature = "dev-cli")]
    pub mock_dialogs: Arc<Mutex<VecDeque<Option<PathBuf>>>>,
    #[cfg(feature = "dev-cli")]
    pub failed_requests: Arc<Mutex<Vec<(u16, String)>>>,
    #[cfg(feature = "dev-cli")]
    pub renderer_crashes: Arc<Mutex<Vec<String>>>,
}
