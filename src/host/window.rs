#[cfg(feature = "dev-cli")]
use crate::core::deps;
use crate::core::manifest::{AppManifest, TitlebarStyle};
use crate::core::pak::{PakArchive, StandaloneLock, LOCK_FILE_NAME};
use crate::core::policy::{resolve_app_data_dir, PermissionPolicy};
use crate::host::navigation::{is_own_page, Gatekeeper};
use crate::host::protocol::handle_protocol_request;
#[cfg(feature = "dev-cli")]
use crate::host::protocol::INSPECT_JS;
#[cfg(feature = "dev-cli")]
use crate::host::session::spawn_socket_server;
#[cfg(feature = "dev-cli")]
use crate::host::watcher::spawn_dev_watcher;
use crate::host::{app_origin_for_id, HostEvent, SharedAppState, PROTOCOL_SCHEME};
#[cfg(feature = "dev-cli")]
use crate::host::{SessionCommand, SessionReply};
#[cfg(feature = "dev-cli")]
use crate::platform;
use crate::sys::dispatch_sys_rpc;
use crate::sys::events::EventBus;
use anyhow::anyhow;
use serde_json::{json, Value};
#[cfg(feature = "dev-cli")]
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap};
#[cfg(feature = "dev-cli")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "dev-cli")]
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use std::time::Duration;
#[cfg(feature = "dev-cli")]
use std::time::Instant;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{
    ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget,
};
use tao::window::{Window, WindowBuilder, WindowId};
#[cfg(feature = "dev-cli")]
use tokio::sync::oneshot;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wry::WebViewBuilderExtWindows;
use wry::{WebView, WebViewBuilder};

#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS, WindowBuilderExtMacOS};

const MAX_WINDOWS: usize = 12;

struct WindowSlot {
    window: Window,
    webview: WebView,
    has_page: bool,
    close_guard: bool,
    last_fullscreen: bool,
}

#[derive(Default)]
struct WindowManager {
    slots: HashMap<String, WindowSlot>,
    id_to_label: HashMap<WindowId, String>,
}

impl WindowManager {
    fn insert(&mut self, label: String, window: Window, webview: WebView) {
        let id = window.id();
        let last_fullscreen = window.fullscreen().is_some();
        self.id_to_label.insert(id, label.clone());
        self.slots.insert(
            label,
            WindowSlot {
                window,
                webview,
                has_page: false,
                close_guard: false,
                last_fullscreen,
            },
        );
    }

    /// Closes a window and ends everything its page had started.
    fn close(&mut self, label: &str) {
        if let Some(slot) = self.slots.remove(label) {
            self.id_to_label.remove(&slot.window.id());
            crate::sys::release_page(label);
            self.update_quit_guard();
        }
    }

    /// Gives a window a new web view, which starts over with nothing left of the previous page.
    #[cfg(feature = "dev-cli")]
    fn replace_webview(
        &mut self,
        label: &str,
        build: impl FnOnce(&Window) -> anyhow::Result<WebView>,
    ) -> anyhow::Result<()> {
        let slot = self
            .slots
            .remove(label)
            .ok_or_else(|| anyhow!("{label} window closed"))?;
        self.id_to_label.remove(&slot.window.id());
        crate::sys::release_page(label);
        // On Windows, a window can only take the next web view once this one is gone.
        drop(slot.webview);
        let webview = build(&slot.window)?;
        self.insert(label.to_string(), slot.window, webview);
        self.update_quit_guard();
        Ok(())
    }

    fn set_close_guard(&mut self, label: &str, enabled: bool) {
        if let Some(slot) = self.slots.get_mut(label) {
            slot.close_guard = enabled;
            self.update_quit_guard();
        }
    }

    fn update_quit_guard(&self) {
        #[cfg(target_os = "macos")]
        crate::host::macos_hooks::require_consent_to_quit(
            self.slots.values().any(|slot| slot.close_guard),
        );
    }

    /// Lets the page of a guarded window decide whether to close. Returns `false` if the window
    /// has no guard.
    fn ask_to_close(&self, label: &str) -> bool {
        let guarded = self.slots.get(label).is_some_and(|slot| slot.close_guard);
        if guarded {
            self.eval_target(
                Some(label),
                "window.__pottoInternal && window.__pottoInternal.dispatchWindowEvent({type:'close_requested'});",
            );
        }
        guarded
    }

    fn label_for_id(&self, id: WindowId) -> Option<String> {
        self.id_to_label.get(&id).cloned()
    }

    fn eval_target(&self, label: Option<&str>, script: &str) {
        match label {
            Some(l) => {
                if let Some(slot) = self.slots.get(l) {
                    let _ = slot.webview.evaluate_script(script);
                }
            }
            None => {
                for slot in self.slots.values() {
                    let _ = slot.webview.evaluate_script(script);
                }
            }
        }
    }

    fn labels(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.slots.keys().cloned().collect();
        keys.sort();
        keys
    }
}

#[cfg(feature = "dev-cli")]
struct PendingInspect {
    report: Option<Value>,
    screenshot_path: Option<String>,
    png_ready: bool,
    png_error: Option<String>,
    started: Instant,
    reply: oneshot::Sender<SessionReply>,
}

struct WindowSpec<'a> {
    label: &'a str,
    title: &'a str,
    width: u32,
    height: u32,
    min_width: u32,
    min_height: u32,
    resizable: bool,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    titlebar: TitlebarStyle,
    background: Option<(u8, u8, u8, u8)>,
    headless: bool,
    incognito: bool,
    initial_url: &'a str,
}

impl<'a> WindowSpec<'a> {
    fn main(
        manifest: &'a AppManifest,
        initial_url: &'a str,
        headless: bool,
        incognito: bool,
    ) -> Self {
        Self {
            label: "main",
            title: &manifest.name,
            width: manifest.window.width,
            height: manifest.window.height,
            min_width: manifest.window.min_width,
            min_height: manifest.window.min_height,
            resizable: manifest.window.resizable,
            titlebar: manifest.window.titlebar,
            background: manifest.window_background_rgba(),
            headless,
            incognito,
            initial_url,
        }
    }
}

/// With `smoke_test` the app stays hidden, and quits once its page has started.
pub fn run_standalone(pak: PakArchive, smoke_test: bool) -> anyhow::Result<()> {
    let raw_toml = pak
        .get_text("app.toml")
        .ok_or_else(|| anyhow!("embedded app.pak is missing app.toml"))?;
    let manifest: AppManifest = toml::from_str(&raw_toml)?;
    manifest.validate_fields()?;
    let import_map = pak
        .get_text(LOCK_FILE_NAME)
        .and_then(|s| serde_json::from_str::<StandaloneLock>(&s).ok())
        .map(|l| l.imports)
        .unwrap_or_default();
    let app_data_dir = resolve_app_data_dir(&manifest.id, None);
    std::fs::create_dir_all(&app_data_dir)?;
    let policy = PermissionPolicy::from_config_with_data_dir(
        &app_data_dir,
        &manifest.permissions,
        app_data_dir.clone(),
    )?;
    run_standalone_loop(
        app_data_dir,
        manifest,
        policy,
        import_map,
        Arc::new(pak),
        smoke_test,
    )
}

fn build_window_and_webview<T: 'static>(
    target: &EventLoopWindowTarget<T>,
    proxy: &EventLoopProxy<HostEvent>,
    shared: &Arc<RwLock<SharedAppState>>,
    spec: &WindowSpec<'_>,
) -> anyhow::Result<(Window, WebView)> {
    let mut wb = WindowBuilder::new()
        .with_title(spec.title)
        .with_inner_size(LogicalSize::new(spec.width, spec.height))
        .with_min_inner_size(LogicalSize::new(spec.min_width, spec.min_height))
        .with_resizable(spec.resizable);
    if spec.headless {
        wb = wb.with_focused(false).with_focusable(false);
        // A session needs its window on screen to take pictures of it, so that one only becomes
        // transparent. The smoke test of a packed app takes none.
        if shared.read().is_ok_and(|state| state.pak.is_some()) {
            wb = wb.with_visible(false);
        }
    }

    #[cfg(target_os = "macos")]
    if spec.titlebar == TitlebarStyle::Overlay {
        wb = wb
            .with_titlebar_transparent(true)
            .with_fullsize_content_view(true)
            .with_title_hidden(true);
    }

    let window = wb.build(target)?;
    #[cfg(target_os = "windows")]
    if spec.headless {
        // Win32 CreateWindowExW clamps initial window size to the display work area (e.g. 800x600
        // on headless VMs/CI). Re-applying inner size before WebView2 boots restores the exact
        // declared viewport on Frame 1.
        window.set_inner_size(LogicalSize::new(spec.width, spec.height));
    }
    let webview = build_webview(&window, proxy, shared, spec)?;
    Ok((window, webview))
}

fn build_webview(
    window: &Window,
    proxy: &EventLoopProxy<HostEvent>,
    shared: &Arc<RwLock<SharedAppState>>,
    spec: &WindowSpec<'_>,
) -> anyhow::Result<WebView> {
    let proto_state = shared.clone();
    let proto_proxy = proxy.clone();
    let gatekeeper = Gatekeeper::new(shared, proxy, spec.label);
    let ipc_gatekeeper = gatekeeper.clone();
    let new_window_gatekeeper = gatekeeper.clone();
    let ipc_proxy = proxy.clone();
    let ipc_label = spec.label.to_string();
    let page_proxy = proxy.clone();
    let page_label = spec.label.to_string();
    let drop_state = shared.clone();
    let drop_proxy = proxy.clone();
    let drop_label = spec.label.to_string();
    let has_http_sidecar = shared
        .read()
        .ok()
        .map(|g| g.manifest.has_http_sidecar())
        .unwrap_or(false);
    let titlebar_mode = match spec.titlebar {
        TitlebarStyle::Overlay => "overlay",
        TitlebarStyle::Native => "native",
    };
    #[cfg(target_os = "macos")]
    let (safe_top_px, safe_left_px) = if spec.titlebar == TitlebarStyle::Overlay {
        (38u32, 78u32)
    } else {
        (0u32, 0u32)
    };
    #[cfg(not(target_os = "macos"))]
    let (safe_top_px, safe_left_px) = (0u32, 0u32);

    let mut init_label_script = format!(
        "window.__pottoWindowLabel = {}; window.__pottoTitlebar = \"{}\"; window.__pottoMinDesktopWidth = {}; window.__pottoDeclaredViewport = {{ width: {}, height: {} }};\n\
         (() => {{ const css = \":root{{--potto-titlebar-safe-top:{safe_top_px}px;--potto-titlebar-safe-left:{safe_left_px}px;}}\"; \
         const apply = () => {{ const r = document.head || document.documentElement; if (!r || document.getElementById(\"potto-safe-area\")) return Boolean(r); \
         const s = document.createElement(\"style\"); s.id = \"potto-safe-area\"; s.textContent = css; r.prepend(s); return true; }}; \
         if (!apply()) document.addEventListener(\"DOMContentLoaded\", apply, {{ once: true }}); }})();",
        serde_json::to_string(spec.label).unwrap_or_else(|_| "\"main\"".into()),
        titlebar_mode,
        spec.min_width,
        spec.width,
        spec.height,
    );
    // When an app declares an HTTP sidecar and navigates top-level to `http://127.0.0.1:<port>/`
    // (required for SameSite=Lax session cookies such as VS Code Server), auto-inject the runtime
    // bridge on that loopback top-level document so `window.potto` and `potto verify` keep working.
    if has_http_sidecar {
        let headless_line = if spec.headless {
            "window.__pottoHeadless = true;\n"
        } else {
            ""
        };
        init_label_script.push_str(&format!(
            "\nif (window === window.top && location.protocol === 'http:' && location.hostname === '127.0.0.1') {{\n{headless_line}{}\n}}\n",
            crate::host::protocol::BRIDGE_JS
        ));
    }

    #[cfg(target_os = "windows")]
    let mut win_web_ctx = {
        let wv_dir = shared
            .read()
            .ok()
            .map(|g| g.policy.app_data_dir().join("webview2"));
        if let Some(ref d) = wv_dir {
            let _ = std::fs::create_dir_all(d);
        }
        wry::WebContext::new(wv_dir)
    };
    #[cfg(target_os = "windows")]
    let base_builder = WebViewBuilder::new_with_web_context(&mut win_web_ctx);
    #[cfg(not(target_os = "windows"))]
    let base_builder = WebViewBuilder::new();

    #[allow(unused_mut)]
    let mut builder = base_builder
        .with_initialization_script(&init_label_script)
        .with_asynchronous_custom_protocol(PROTOCOL_SCHEME.into(), move |_id, req, resp| {
            handle_protocol_request(proto_state.clone(), &proto_proxy, req, resp);
        })
        .with_ipc_handler(move |req| {
            if !ipc_gatekeeper.accepts_messages_from(&req.uri().to_string()) {
                return;
            }
            let _ = ipc_proxy.send_event(HostEvent::WebViewIpc {
                label: ipc_label.clone(),
                raw: req.into_body(),
            });
        })
        .with_navigation_handler(move |url| gatekeeper.lets_window_load(&url))
        .with_new_window_req_handler(move |url, _features| {
            new_window_gatekeeper.handle_new_window(&url);
            wry::NewWindowResponse::Deny
        })
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Started) {
                let _ = page_proxy.send_event(HostEvent::PageCommitted {
                    label: page_label.clone(),
                });
            }
        })
        .with_drag_drop_handler(move |ev| {
            match ev {
                wry::DragDropEvent::Enter { paths, position } => {
                    let path_strs: Vec<String> =
                        paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                    let payload = json!({
                        "type": "enter",
                        "paths": path_strs,
                        "position": { "x": position.0, "y": position.1 },
                    });
                    let script = format!(
                        "window.__pottoInternal && window.__pottoInternal.dispatchDragEvent({payload});"
                    );
                    let _ = drop_proxy.send_event(HostEvent::EvalScript {
                        label: Some(drop_label.clone()),
                        script,
                    });
                }
                wry::DragDropEvent::Over { position } => {
                    let payload = json!({
                        "type": "over",
                        "position": { "x": position.0, "y": position.1 },
                    });
                    let script = format!(
                        "window.__pottoInternal && window.__pottoInternal.dispatchDragEvent({payload});"
                    );
                    let _ = drop_proxy.send_event(HostEvent::EvalScript {
                        label: Some(drop_label.clone()),
                        script,
                    });
                }
                wry::DragDropEvent::Drop { paths, position } => {
                    if let Ok(mut guard) = drop_state.write() {
                        guard.policy.grant_dropped_paths(&paths);
                    }
                    let path_strs: Vec<String> =
                        paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                    let payload = json!({
                        "type": "drop",
                        "paths": path_strs,
                        "pos": [position.0, position.1],
                        "position": { "x": position.0, "y": position.1 },
                    });
                    let script = format!(
                        "window.__pottoInternal && (window.__pottoInternal.dispatchDrop({payload}.paths, {payload}.pos), window.__pottoInternal.dispatchDragEvent({payload}));"
                    );
                    let _ = drop_proxy.send_event(HostEvent::EvalScript {
                        label: Some(drop_label.clone()),
                        script,
                    });
                }
                wry::DragDropEvent::Leave => {
                    let script = "window.__pottoInternal && window.__pottoInternal.dispatchDragEvent({type:'leave'});".to_string();
                    let _ = drop_proxy.send_event(HostEvent::EvalScript {
                        label: Some(drop_label.clone()),
                        script,
                    });
                }
                _ => {}
            }
            false
        })
        .with_url(spec.initial_url);

    if spec.incognito {
        builder = builder.with_incognito(true);
    }

    #[cfg(target_os = "windows")]
    {
        builder = builder.with_https_scheme(true);
    }

    if let Some(rgba) = spec.background {
        builder = builder.with_background_color(rgba);
    }

    let webview = builder.build(window)?;
    #[cfg(target_os = "macos")]
    {
        crate::host::macos_hooks::watch_navigations(&webview, proxy);
        if let Some(rgba) = spec.background {
            crate::host::macos_menu::apply_window_background(&webview, rgba);
        }
    }
    #[cfg(feature = "dev-cli")]
    if spec.headless {
        platform::apply_headless_window_style(&webview);
    }
    Ok(webview)
}

fn open_child_window<T: 'static>(
    target: &EventLoopWindowTarget<T>,
    proxy: &EventLoopProxy<HostEvent>,
    shared: &Arc<RwLock<SharedAppState>>,
    wm: &mut WindowManager,
    options: &Value,
    headless: bool,
    incognito: bool,
) -> Result<Value, String> {
    if wm.slots.len() >= MAX_WINDOWS {
        return Err(format!("maximum open windows ({MAX_WINDOWS}) reached"));
    }
    let label = options
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
        .map(String::from)
        .unwrap_or_else(|| format!("win_{}", &Uuid::new_v4().simple().to_string()[..8]));
    if label == "main" {
        return Err("cannot overwrite primary 'main' window label".into());
    }
    if let Some(existing) = wm.slots.get(&label) {
        existing.window.set_focus();
        return Ok(json!({ "ok": true, "label": label, "alreadyOpen": true }));
    }

    let manifest = shared
        .read()
        .map(|g| g.manifest.clone())
        .map_err(|_| "state lock poisoned".to_string())?;
    let origin = app_origin_for_id(&manifest.id);

    let raw_url = options.get("url").and_then(Value::as_str).unwrap_or("/");
    let full_url = if is_own_page(raw_url, &origin) {
        raw_url.to_string()
    } else if raw_url.contains("://") {
        return Err(
            "child window url must be a relative path within the app origin or an active HTTP sidecar url"
                .into(),
        );
    } else {
        let rel = raw_url.trim_start_matches("./");
        if rel.starts_with('/') {
            format!("{origin}{rel}")
        } else {
            format!("{origin}/{rel}")
        }
    };

    let title = options
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&manifest.name);
    let width = options
        .get("width")
        .and_then(Value::as_u64)
        .unwrap_or(820)
        .clamp(160, 4096) as u32;
    let height = options
        .get("height")
        .and_then(Value::as_u64)
        .unwrap_or(580)
        .clamp(160, 4096) as u32;
    let min_width = options
        .get("minWidth")
        .and_then(Value::as_u64)
        .unwrap_or(240)
        .min(width as u64) as u32;
    let min_height = options
        .get("minHeight")
        .and_then(Value::as_u64)
        .unwrap_or(180)
        .min(height as u64) as u32;
    let resizable = options
        .get("resizable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let titlebar = match options.get("titlebar").and_then(Value::as_str) {
        Some("overlay") => TitlebarStyle::Overlay,
        Some("native") => TitlebarStyle::Native,
        _ => manifest.window.titlebar,
    };

    let spec = WindowSpec {
        label: &label,
        title,
        width,
        height,
        min_width,
        min_height,
        resizable,
        titlebar,
        background: manifest.window_background_rgba(),
        headless,
        incognito,
        initial_url: &full_url,
    };
    let (win, wv) =
        build_window_and_webview(target, proxy, shared, &spec).map_err(|e| e.to_string())?;
    wm.insert(label.clone(), win, wv);
    Ok(json!({ "ok": true, "label": label, "url": full_url, "alreadyOpen": false }))
}

fn cleanup_all_resources() {
    crate::sys::shut_down();
    #[cfg(target_os = "macos")]
    {
        crate::host::macos_menu::remove_tray();
        crate::host::macos_hotkey::unregister_all();
    }
    #[cfg(target_os = "windows")]
    {
        crate::host::windows_chrome::cleanup_all();
    }
}

/// Handles desktop system events shared identically between standalone `potto-runtime` and `dev-cli`.
/// Returns `true` if the application should exit immediately.
fn handle_common_host_event<T: 'static>(
    event: HostEvent,
    target: &EventLoopWindowTarget<T>,
    proxy: &EventLoopProxy<HostEvent>,
    shared: &Arc<RwLock<SharedAppState>>,
    wm: &mut WindowManager,
    headless: bool,
    incognito: bool,
) -> Option<HostEvent> {
    match event {
        HostEvent::EvalScript { label, script } => {
            wm.eval_target(label.as_deref(), &script);
            None
        }
        HostEvent::AssetReady {
            responder,
            response,
        } => {
            responder.respond(response);
            None
        }
        HostEvent::PageCommitted { label } => {
            let slot = wm.slots.get_mut(&label);
            // Another window may already have set a guard for the first page.
            if slot.is_some_and(|slot| std::mem::replace(&mut slot.has_page, true)) {
                crate::sys::release_page(&label);
                // Nobody would answer `close_requested` any more.
                wm.set_close_guard(&label, false);
            }
            None
        }
        #[cfg(target_os = "macos")]
        HostEvent::QuitRequested => {
            for label in wm.labels() {
                wm.ask_to_close(&label);
            }
            None
        }
        HostEvent::SetTitle { label, title } => {
            if let Some(slot) = wm.slots.get(&label) {
                slot.window.set_title(&title);
            }
            None
        }
        HostEvent::Resize {
            label,
            width,
            height,
        } => {
            if let Some(slot) = wm.slots.get(&label) {
                slot.window.set_inner_size(LogicalSize::new(width, height));
            }
            None
        }
        HostEvent::SetZoom { label, scale } => {
            if let Some(slot) = wm.slots.get(&label) {
                let _ = slot.webview.zoom(scale.clamp(0.5, 3.0));
            }
            None
        }
        HostEvent::SetCloseGuard { label, enabled } => {
            wm.set_close_guard(&label, enabled);
            None
        }
        HostEvent::StartDragging { label } => {
            if let Some(slot) = wm.slots.get(&label) {
                let _ = slot.window.drag_window();
            }
            None
        }
        HostEvent::ToggleMaximize { label } => {
            if let Some(slot) = wm.slots.get(&label) {
                slot.window.set_maximized(!slot.window.is_maximized());
            }
            None
        }
        HostEvent::QueryFullscreen { label, reply } => {
            let fs = wm
                .slots
                .get(&label)
                .map(|s| s.window.fullscreen().is_some())
                .unwrap_or(false);
            let _ = reply.send(fs);
            None
        }
        HostEvent::OpenWindow { options, reply } => {
            let res = open_child_window(target, proxy, shared, wm, &options, headless, incognito);
            let _ = reply.send(res);
            None
        }
        HostEvent::ListWindows { reply } => {
            let _ = reply.send(wm.labels());
            None
        }
        HostEvent::FocusWindow { label, reply } => {
            let focused = if let Some(slot) = wm.slots.get(&label) {
                slot.window.set_focus();
                true
            } else {
                false
            };
            let _ = reply.send(focused);
            None
        }
        HostEvent::EmitWindowMessage {
            from,
            target: dst,
            event: evt_name,
            payload,
        } => {
            let msg = json!({ "from": from, "event": evt_name, "payload": payload });
            let ser = serde_json::to_string(&msg)
                .unwrap_or_else(|_| "null".into())
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029");
            let script = format!(
                "window.__pottoInternal && window.__pottoInternal.dispatchWindowMessage({ser});"
            );
            if dst == "*" {
                wm.eval_target(None, &script);
            } else {
                wm.eval_target(Some(&dst), &script);
            }
            None
        }
        HostEvent::SetCustomMenu { menus, reply } => {
            #[cfg(target_os = "macos")]
            let applied = if !headless {
                let app_name = shared
                    .read()
                    .map(|g| g.manifest.name.clone())
                    .unwrap_or_else(|_| "Potto".into());
                crate::host::macos_menu::set_custom_menu(&app_name, &menus, proxy)
            } else {
                false
            };
            #[cfg(target_os = "windows")]
            let applied = if !headless {
                use tao::platform::windows::WindowExtWindows;
                let hwnd = wm.slots.get("main").map(|s| s.window.hwnd()).unwrap_or(0);
                crate::host::windows_chrome::set_custom_menu(hwnd, &menus, proxy)
            } else {
                false
            };
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let applied = {
                let _ = menus;
                false
            };
            let _ = reply.send(applied);
            None
        }
        HostEvent::SetTray {
            title,
            tooltip,
            icon_bytes,
            items,
            reply,
        } => {
            #[cfg(target_os = "macos")]
            let applied = if !headless {
                crate::host::macos_menu::set_tray(
                    title.as_deref(),
                    tooltip.as_deref(),
                    icon_bytes.as_deref(),
                    items.as_deref(),
                    proxy,
                )
            } else {
                false
            };
            #[cfg(target_os = "windows")]
            let applied = if !headless {
                crate::host::windows_chrome::set_tray(
                    title.as_deref(),
                    tooltip.as_deref(),
                    icon_bytes.as_deref(),
                    items.as_deref(),
                    proxy,
                )
            } else {
                false
            };
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let applied = {
                let _ = (title, tooltip, icon_bytes, items);
                false
            };
            let _ = reply.send(applied);
            None
        }
        HostEvent::RemoveTray { reply } => {
            #[cfg(target_os = "macos")]
            let removed = crate::host::macos_menu::remove_tray();
            #[cfg(target_os = "windows")]
            let removed = crate::host::windows_chrome::remove_tray();
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let removed = false;
            let _ = reply.send(removed);
            None
        }
        HostEvent::RegisterShortcut { accelerator, reply } => {
            #[cfg(target_os = "macos")]
            let res = crate::host::macos_hotkey::register(&accelerator, proxy);
            #[cfg(target_os = "windows")]
            let res = crate::host::windows_chrome::register_shortcut(&accelerator, proxy);
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let res: Result<(), String> = {
                let _ = accelerator;
                Err("global shortcuts are supported on macOS and Windows desktop builds".into())
            };
            let _ = reply.send(res);
            None
        }
        HostEvent::UnregisterShortcut { accelerator, reply } => {
            #[cfg(target_os = "macos")]
            let removed = crate::host::macos_hotkey::unregister(&accelerator);
            #[cfg(target_os = "windows")]
            let removed = crate::host::windows_chrome::unregister_shortcut(&accelerator);
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let removed = {
                let _ = accelerator;
                false
            };
            let _ = reply.send(removed);
            None
        }
        HostEvent::ListShortcuts { reply } => {
            #[cfg(target_os = "macos")]
            let list = crate::host::macos_hotkey::list();
            #[cfg(target_os = "windows")]
            let list = crate::host::windows_chrome::list_shortcuts();
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let list: Vec<String> = Vec::new();
            let _ = reply.send(list);
            None
        }
        HostEvent::MenuClick { id } => {
            let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__pottoInternal && window.__pottoInternal.dispatchMenuClick({id_json});"
            );
            wm.eval_target(None, &script);
            None
        }
        HostEvent::TrayClick { id } => {
            let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__pottoInternal && window.__pottoInternal.dispatchTrayClick({id_json});"
            );
            wm.eval_target(None, &script);
            None
        }
        HostEvent::GlobalShortcut { accelerator } => {
            let acc_json = serde_json::to_string(&accelerator).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__pottoInternal && window.__pottoInternal.dispatchShortcut({acc_json});"
            );
            wm.eval_target(None, &script);
            None
        }
        other => Some(other),
    }
}

fn run_standalone_loop(
    app_dir: PathBuf,
    manifest: AppManifest,
    policy: PermissionPolicy,
    import_map: BTreeMap<String, String>,
    pak: Arc<PakArchive>,
    smoke_test: bool,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    #[allow(unused_mut)]
    let mut event_loop: EventLoop<HostEvent> =
        EventLoopBuilder::<HostEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    if smoke_test {
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    let proxy = event_loop.create_proxy();

    let events = Arc::new(EventBus::new());
    let shared = Arc::new(RwLock::new(SharedAppState {
        app_dir,
        manifest: manifest.clone(),
        policy,
        db_conn: Arc::new(std::sync::Mutex::new(None)),
        events,
        pak: Some(pak),
        import_map,
        session_token: Uuid::new_v4().simple().to_string(),
        reload_epoch: 1,
        headless: smoke_test,
        io: rt.handle().clone(),
        #[cfg(feature = "dev-cli")]
        mock_dialogs: Arc::new(Mutex::new(VecDeque::new())),
        #[cfg(feature = "dev-cli")]
        failed_requests: Arc::new(Mutex::new(Vec::new())),
        #[cfg(feature = "dev-cli")]
        renderer_crashes: Arc::new(Mutex::new(Vec::new())),
    }));

    let initial_origin = app_origin_for_id(&manifest.id);
    let main_url = format!("{initial_origin}/");
    let main_spec = WindowSpec::main(&manifest, &main_url, smoke_test, false);
    crate::sys::sidecar::boot_auto_start(&rt, shared.clone(), proxy.clone());
    let (window, webview) = build_window_and_webview(&event_loop, &proxy, &shared, &main_spec)?;
    #[cfg(target_os = "macos")]
    if !smoke_test {
        crate::host::macos_menu::install_default_menu(&manifest.name);
        crate::host::macos_hooks::watch_quit(&proxy);
    }
    if smoke_test {
        rt.spawn(async {
            tokio::time::sleep(SMOKE_TEST_TIMEOUT).await;
            eprintln!("potto: the page did not start in {SMOKE_TEST_TIMEOUT:?}");
            cleanup_all_resources();
            std::process::exit(1);
        });
    }

    let mut wm = WindowManager::default();
    wm.insert("main".into(), window, webview);

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let Some(label) = wm.label_for_id(window_id) else { return };
                if wm.ask_to_close(&label) {
                    // Up to the page now.
                } else if label == "main" {
                    cleanup_all_resources();
                    *control_flow = ControlFlow::Exit;
                } else {
                    wm.close(&label);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(_),
                ..
            } => {
                if let Some(label) = wm.label_for_id(window_id) {
                    if let Some(slot) = wm.slots.get_mut(&label) {
                        let fs = slot.window.fullscreen().is_some();
                        if fs != slot.last_fullscreen {
                            slot.last_fullscreen = fs;
                            let script = format!(
                                "window.__pottoInternal && window.__pottoInternal.dispatchWindowEvent({{type:'fullscreen',fullscreen:{fs}}});"
                            );
                            let _ = slot.webview.evaluate_script(&script);
                        }
                    }
                }
            }
            Event::UserEvent(ev) => {
                let Some(rem) = handle_common_host_event(ev, target, &proxy, &shared, &mut wm, smoke_test, false) else {
                    return;
                };
                match rem {
                    HostEvent::CloseWindow { label } => {
                        if label == "main" {
                            cleanup_all_resources();
                            *control_flow = ControlFlow::Exit;
                        } else {
                            wm.close(&label);
                        }
                    }
                    HostEvent::RendererProcessTerminated => {
                        eprintln!(
                            "potto: WebView renderer process terminated unexpectedly (WebContent crash or memory limit)"
                        );
                        if smoke_test {
                            cleanup_all_resources();
                            *control_flow = ControlFlow::ExitWithCode(1);
                        } else if let Some(slot) = wm.slots.get("main") {
                            let _ = slot.webview.reload();
                        }
                    }
                    HostEvent::WebViewIpc { label, raw } => {
                        let Ok(msg) = serde_json::from_str::<Value>(&raw) else { return };
                        match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                            "window_drag" => {
                                if let Some(slot) = wm.slots.get(&label) {
                                    let _ = slot.window.drag_window();
                                }
                            }
                            "window_toggle_maximize" => {
                                if let Some(slot) = wm.slots.get(&label) {
                                    slot.window.set_maximized(!slot.window.is_maximized());
                                }
                            }
                            "sys_rpc" => {
                                let id = msg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                dispatch_sys_rpc(&rt, shared.clone(), proxy.clone(), label, id, method, params);
                            }
                            "boot_ready" if smoke_test && label == "main" => {
                                let errors = msg["errors"].as_array().map_or(&[][..], Vec::as_slice);
                                for error in errors {
                                    eprintln!("potto: error in the page: {}", error.as_str().unwrap_or_default());
                                }
                                *control_flow = ControlFlow::ExitWithCode(i32::from(!errors.is_empty()));
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Event::LoopDestroyed => {
                cleanup_all_resources();
            }
            _ => {}
        }
    });
}

const SMOKE_TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(feature = "dev-cli")]
pub fn run_host(
    app_dir: PathBuf,
    socket_path: Option<PathBuf>,
    headless: bool,
    watch_dev: bool,
    incognito: bool,
    data_dir_override: Option<PathBuf>,
) -> anyhow::Result<()> {
    let app_dir = app_dir.canonicalize()?;
    let manifest = AppManifest::load_from_dir(&app_dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&app_dir, &manifest, "auto")?;
    let (lock, _) = deps::ensure_synced(&app_dir, &manifest, false)?;
    let import_map = lock.map(|l| l.imports).unwrap_or_default();
    let app_data_dir = resolve_app_data_dir(&manifest.id, data_dir_override.as_deref());
    let isolate_local = incognito && data_dir_override.is_some();
    let policy = PermissionPolicy::from_config_with_options(
        &app_dir,
        &manifest.permissions,
        app_data_dir,
        isolate_local,
    )?;
    run_event_loop(
        app_dir,
        manifest,
        policy,
        import_map,
        None,
        socket_path,
        headless,
        watch_dev,
        incognito,
        data_dir_override,
    )
}

#[cfg(feature = "dev-cli")]
#[allow(clippy::too_many_arguments)]
fn run_event_loop(
    app_dir: PathBuf,
    manifest: AppManifest,
    policy: PermissionPolicy,
    import_map: BTreeMap<String, String>,
    pak: Option<Arc<PakArchive>>,
    socket_path: Option<PathBuf>,
    headless: bool,
    watch_dev: bool,
    incognito: bool,
    data_dir_override: Option<PathBuf>,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<HostEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    if headless {
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    let events = Arc::new(EventBus::new());
    let shared = Arc::new(RwLock::new(SharedAppState {
        app_dir: app_dir.clone(),
        manifest: manifest.clone(),
        policy,
        db_conn: Arc::new(std::sync::Mutex::new(None)),
        events: events.clone(),
        pak,
        import_map,
        session_token: Uuid::new_v4().simple().to_string(),
        reload_epoch: 1,
        headless,
        io: rt.handle().clone(),
        mock_dialogs: Arc::new(Mutex::new(VecDeque::new())),
        failed_requests: Arc::new(Mutex::new(Vec::new())),
        renderer_crashes: Arc::new(Mutex::new(Vec::new())),
    }));
    if watch_dev {
        spawn_dev_watcher(&rt, shared.clone(), proxy.clone());
    }
    crate::sys::sidecar::boot_auto_start(&rt, shared.clone(), proxy.clone());

    let mut current_origin = app_origin_for_id(&manifest.id);
    let main_url = format!("{current_origin}/");
    let main_spec = WindowSpec::main(&manifest, &main_url, headless, incognito);
    let (window, webview) = build_window_and_webview(&event_loop, &proxy, &shared, &main_spec)?;
    if headless {
        #[cfg(target_os = "windows")]
        window.set_inner_size(LogicalSize::new(
            manifest.window.width,
            manifest.window.height,
        ));
    } else {
        #[cfg(target_os = "macos")]
        {
            crate::host::macos_menu::install_default_menu(&manifest.name);
            crate::host::macos_hooks::watch_quit(&proxy);
        }
    }

    let mut wm = WindowManager::default();
    wm.insert("main".into(), window, webview);

    // Bind the IPC socket only after the native WebView has finished initializing so
    // cold-start WebView2 setup never burns client `Ping` / `Eval` call timeouts.
    if let Some(ref sock) = socket_path {
        spawn_socket_server(&rt, sock.clone(), proxy.clone())?;
    }

    let mut boot = Boot::Starting;
    let mut boot_since = Instant::now();
    let mut initial_eval_consumed = false;
    let mut pending_until_boot: Vec<(SessionCommand, oneshot::Sender<SessionReply>)> = Vec::new();
    schedule_boot_check(&rt, &proxy, 1, BOOT_TIMEOUT);

    let mut pending_evals: Vec<(Instant, oneshot::Sender<SessionReply>)> = Vec::new();
    let mut pending_inspect: HashMap<String, PendingInspect> = HashMap::new();
    let mut pending_act: HashMap<String, oneshot::Sender<SessionReply>> = HashMap::new();
    let mut next_req: u64 = 1;
    let cleanup_sock = socket_path.clone();

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let Some(label) = wm.label_for_id(window_id) else { return };
                if wm.ask_to_close(&label) {
                    // Up to the page now.
                } else if label == "main" {
                    cleanup_all_resources();
                    if let Some(ref p) = cleanup_sock {
                        let _ = std::fs::remove_file(p);
                    }
                    *control_flow = ControlFlow::Exit;
                } else {
                    wm.close(&label);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(_),
                ..
            } => {
                if let Some(label) = wm.label_for_id(window_id) {
                    if let Some(slot) = wm.slots.get_mut(&label) {
                        let fs = slot.window.fullscreen().is_some();
                        if fs != slot.last_fullscreen {
                            slot.last_fullscreen = fs;
                            let script = format!(
                                "window.__pottoInternal && window.__pottoInternal.dispatchWindowEvent({{type:'fullscreen',fullscreen:{fs}}});"
                            );
                            let _ = slot.webview.evaluate_script(&script);
                        }
                    }
                }
            }
            Event::UserEvent(ev) => {
                if matches!(&ev, HostEvent::PageCommitted { label } if label == "main")
                    && boot == Boot::Replacing
                {
                    boot = Boot::Starting;
                }
                let Some(rem) = handle_common_host_event(ev, target, &proxy, &shared, &mut wm, headless, incognito) else {
                    return;
                };
                match rem {
                    HostEvent::CloseWindow { label } => {
                        if label == "main" {
                            cleanup_all_resources();
                            if let Some(ref p) = cleanup_sock {
                                let _ = std::fs::remove_file(p);
                            }
                            *control_flow = ControlFlow::Exit;
                        } else {
                            wm.close(&label);
                        }
                    }
                    HostEvent::RendererProcessTerminated => {
                        let crash_msg = "WebView renderer process terminated unexpectedly (WebContent crash or WebGL/canvas OOM)".to_string();
                        eprintln!("[potto] {crash_msg}");
                        if let Ok(guard) = shared.read() {
                            if let Ok(mut crashes) = guard.renderer_crashes.lock() {
                                crashes.push(crash_msg.clone());
                            }
                        }
                        events.push(
                            "renderer_crashed".into(),
                            json!({
                                "message": crash_msg,
                            }),
                        );
                        boot = Boot::Stuck;
                        for (_, tx) in pending_evals.drain(..) {
                            let _ = tx.send(SessionReply::err(crash_msg.clone()));
                        }
                        for (_, tx) in pending_until_boot.drain(..) {
                            let _ = tx.send(SessionReply::err(crash_msg.clone()));
                        }
                        for (_, item) in pending_inspect.drain() {
                            let _ = item.reply.send(SessionReply::err(crash_msg.clone()));
                        }
                        for (_, tx) in pending_act.drain() {
                            let _ = tx.send(SessionReply::err(crash_msg.clone()));
                        }
                        if watch_dev && !headless {
                            if let Some(slot) = wm.slots.get("main") {
                                let _ = slot.webview.reload();
                            }
                        }
                    }
                    HostEvent::DevReload => {
                        let reloaded = reload_manifest_and_policy(
                            &app_dir,
                            data_dir_override.as_deref(),
                            incognito && data_dir_override.is_some(),
                        );
                        let (m, p, imap) = match reloaded {
                            Ok(reloaded) => reloaded,
                            Err(e) => {
                                eprintln!("[potto dev] still showing the version before: {e}");
                                return;
                            }
                        };
                        if let Ok(epoch) = update_shared(&shared, m.clone(), p, imap) {
                            let next_origin = app_origin_for_id(&m.id);
                            let same_origin = next_origin == current_origin;
                            current_origin = next_origin;
                            if let Some(main_slot) = wm.slots.get("main") {
                                main_slot.window.set_title(&m.name);
                            }
                            boot = load_main_page(&mut wm, &proxy, &shared, incognito, boot, same_origin)
                                .unwrap_or(Boot::Stuck);
                            boot_since = Instant::now();
                            schedule_boot_check(&rt, &proxy, epoch, REPLACE_TIMEOUT);
                        }
                    }
                    HostEvent::BootCheck { epoch } => {
                        if shared.read().map(|g| g.reload_epoch).unwrap_or(0) != epoch {
                            return;
                        }
                        let waited = boot_since.elapsed();
                        let failure = match boot {
                            Boot::Ready | Boot::Stuck => return,
                            Boot::Starting if waited < BOOT_TIMEOUT => {
                                schedule_boot_check(&rt, &proxy, epoch, BOOT_TIMEOUT - waited);
                                return;
                            }
                            Boot::Starting => describe_stuck_page(&shared),
                            // The previous page is too busy to notice that it should go.
                            Boot::Replacing => {
                                match load_main_page(&mut wm, &proxy, &shared, incognito, Boot::Stuck, true) {
                                    Ok(next) => {
                                        boot = next;
                                        boot_since = Instant::now();
                                        schedule_boot_check(&rt, &proxy, epoch, BOOT_TIMEOUT);
                                        return;
                                    }
                                    Err(e) => format!("reload failed: {e}"),
                                }
                            }
                        };
                        boot = Boot::Stuck;
                        for (_, tx) in pending_evals.drain(..) {
                            let _ = tx.send(SessionReply::err(failure.clone()));
                        }
                        for (_, tx) in pending_until_boot.drain(..) {
                            let _ = tx.send(SessionReply::err(failure.clone()));
                        }
                    }
                    HostEvent::WebViewIpc { label, raw } => {
                        let Ok(msg) = serde_json::from_str::<Value>(&raw) else { return };
                        match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                            // While a page is being replaced, this comes from the previous one.
                            "boot_ready" if label == "main" && boot != Boot::Replacing => {
                                boot = Boot::Ready;
                                let epoch = shared.read().map(|g| g.reload_epoch).unwrap_or(0);
                                let errs = msg["errors"].as_array().map_or(0, Vec::len);
                                for (started, tx) in pending_evals.drain(..) {
                                    let _ = tx.send(SessionReply::ok(json!({
                                        "duration_ms": started.elapsed().as_millis(),
                                        "reload_epoch": epoch,
                                        "runtime_error_count": errs,
                                    })));
                                }
                                for (queued_cmd, queued_reply) in pending_until_boot.drain(..) {
                                    let _ = proxy.send_event(HostEvent::SessionCall {
                                        command: queued_cmd,
                                        reply: queued_reply,
                                    });
                                }
                            }
                            "inspect_result" => {
                                let id = msg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                if let Some(mut item) = pending_inspect.remove(&id) {
                                    let mut rep = msg.get("report").cloned().unwrap_or_else(|| json!({}));
                                    if let Ok(guard) = shared.read() {
                                        if let Ok(reqs) = guard.failed_requests.lock() {
                                            if !reqs.is_empty() {
                                                if let Some(obj) = rep.as_object_mut() {
                                                    let failed_json: Vec<Value> = reqs
                                                        .iter()
                                                        .map(|(st, p)| json!({ "status": st, "path": p }))
                                                        .collect();
                                                    obj.insert("failed_requests".into(), Value::Array(failed_json));
                                                }
                                            }
                                        }
                                        if let Ok(crashes) = guard.renderer_crashes.lock() {
                                            if !crashes.is_empty() {
                                                if let Some(obj) = rep.as_object_mut() {
                                                    obj.insert("renderer_crashes".into(), json!(*crashes));
                                                }
                                            }
                                        }
                                    }
                                    item.report = Some(rep);
                                    if item.png_ready {
                                        finish_inspect(item);
                                    } else if let Some(out_path) = item.screenshot_path.clone() {
                                        if let Some(main_slot) = wm.slots.get("main") {
                                            let (png_tx, png_rx) = oneshot::channel();
                                            platform::capture_png(&main_slot.webview, png_tx);
                                            let done_proxy = proxy.clone();
                                            let done_id = id.clone();
                                            rt.spawn(async move {
                                                let err = match png_rx.await {
                                                    Ok(Ok(bytes)) => {
                                                        if let Some(parent) = PathBuf::from(&out_path).parent() {
                                                            let _ = std::fs::create_dir_all(parent);
                                                        }
                                                        std::fs::write(&out_path, bytes).err().map(|e| e.to_string())
                                                    }
                                                    Ok(Err(e)) => Some(e),
                                                    Err(_) => Some("snapshot channel dropped".into()),
                                                };
                                                let msg = json!({ "type": "png_captured", "id": done_id, "error": err });
                                                let _ = done_proxy.send_event(HostEvent::WebViewIpc {
                                                    label: "main".into(),
                                                    raw: msg.to_string(),
                                                });
                                            });
                                        }
                                        pending_inspect.insert(id, item);
                                    } else {
                                        pending_inspect.insert(id, item);
                                    }
                                }
                            }
                            "act_result" => {
                                let id = msg.get("id").and_then(Value::as_str).unwrap_or("");
                                if let Some(tx) = pending_act.remove(id) {
                                    let res = msg.get("result").cloned().unwrap_or(Value::Null);
                                    if res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                                        let _ = tx.send(SessionReply::ok(res));
                                    } else {
                                        let err = res.get("error").and_then(Value::as_str).unwrap_or("act failed");
                                        let _ = tx.send(SessionReply::err(err));
                                    }
                                }
                            }
                            "sys_rpc" => {
                                let id = msg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                dispatch_sys_rpc(&rt, shared.clone(), proxy.clone(), label, id, method, params);
                            }
                            "window_drag" => {
                                if let Some(slot) = wm.slots.get(&label) {
                                    let _ = slot.window.drag_window();
                                }
                            }
                            "window_toggle_maximize" => {
                                if let Some(slot) = wm.slots.get(&label) {
                                    slot.window.set_maximized(!slot.window.is_maximized());
                                }
                            }
                            "headless_raf" if headless => {
                                let tick_proxy = proxy.clone();
                                let tick_label = label.clone();
                                rt.spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                                    let _ = tick_proxy.send_event(HostEvent::EvalScript {
                                        label: Some(tick_label),
                                        script: "window.__pottoFlushRaf && window.__pottoFlushRaf();".into(),
                                    });
                                });
                            }
                            "png_captured" => {
                                let id = msg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                if let Some(mut item) = pending_inspect.remove(&id) {
                                    item.png_ready = true;
                                    item.png_error = msg.get("error").and_then(Value::as_str).map(String::from);
                                    if item.report.is_some() { finish_inspect(item); } else { pending_inspect.insert(id, item); }
                                }
                            }
                            _ => {}
                        }
                    }
                    HostEvent::SessionCall { command, reply }
                        if boot != Boot::Ready && command.needs_page() =>
                    {
                        if boot == Boot::Stuck {
                            let _ = reply.send(SessionReply::err(describe_stuck_page(&shared)));
                        } else {
                            pending_until_boot.push((command, reply));
                        }
                    }
                    HostEvent::SessionCall { command, reply } => match command {
                        SessionCommand::Ping => {
                            let info = shared.read().map(|g| json!({
                                "pid": std::process::id(), "app_id": g.manifest.id,
                                "name": g.manifest.name, "reload_epoch": g.reload_epoch,
                                "headless": headless, "incognito": incognito,
                                "windows": wm.labels(),
                            }));
                            let _ = reply.send(SessionReply::ok(info.unwrap_or(Value::Null)));
                        }
                        SessionCommand::Eval => {
                            // A freshly spawned hermetic EphemeralVerifySession (incognito + temp data_dir)
                            // already loaded the exact current manifest/policy and navigated to `main_url`
                            // at epoch 1. Waiting for THAT single initial boot instead of firing a second
                            // `reload_webview_clean` prevents double-executing startup scripts (e.g.
                            // `localStorage` counters) and avoids redundant cold reloads on every verify.
                            if !initial_eval_consumed && incognito && data_dir_override.is_some() {
                                initial_eval_consumed = true;
                                match boot {
                                    Boot::Ready => {
                                        let epoch = shared.read().map(|g| g.reload_epoch).unwrap_or(1);
                                        let _ = reply.send(SessionReply::ok(json!({
                                            "duration_ms": 0,
                                            "reload_epoch": epoch,
                                            "runtime_error_count": 0,
                                        })));
                                    }
                                    Boot::Stuck => {
                                        let _ = reply.send(SessionReply::err(describe_stuck_page(&shared)));
                                    }
                                    Boot::Starting | Boot::Replacing => {
                                        pending_evals.push((Instant::now(), reply));
                                    }
                                }
                                return;
                            }
                            initial_eval_consumed = true;
                            match reload_manifest_and_policy(
                                &app_dir,
                                data_dir_override.as_deref(),
                                incognito && data_dir_override.is_some(),
                            ) {
                                Ok((m, p, imap)) => match update_shared(&shared, m.clone(), p, imap) {
                                    Ok(epoch) => {
                                        let next_origin = app_origin_for_id(&m.id);
                                        let same_origin = next_origin == current_origin;
                                        current_origin = next_origin;
                                        if let Some(main_slot) = wm.slots.get("main") {
                                            main_slot.window.set_title(&m.name);
                                            main_slot.window.set_inner_size(LogicalSize::new(m.window.width, m.window.height));
                                        }
                                        boot_since = Instant::now();
                                        match load_main_page(&mut wm, &proxy, &shared, incognito, boot, same_origin) {
                                            Ok(next) => {
                                                boot = next;
                                                pending_evals.push((boot_since, reply));
                                                schedule_boot_check(&rt, &proxy, epoch, REPLACE_TIMEOUT);
                                            }
                                            Err(e) => {
                                                boot = Boot::Stuck;
                                                let _ = reply.send(SessionReply::err(format!("reload failed: {e}")));
                                            }
                                        }
                                    }
                                    Err(e) => { let _ = reply.send(SessionReply::err(e)); }
                                },
                                Err(e) => { let _ = reply.send(SessionReply::err(e)); }
                            }
                        }
                        SessionCommand::Inspect { screenshot } => {
                            let req_id = format!("ins_{next_req}");
                            next_req += 1;
                            let wait_paint = screenshot.is_some();
                            pending_inspect.insert(req_id.clone(), PendingInspect {
                                report: None, screenshot_path: screenshot,
                                png_ready: !wait_paint, png_error: None,
                                started: Instant::now(), reply,
                            });
                            let script = format!(
                                "{INSPECT_JS}\nwindow.__pottoInspect.runInspect({}, {});",
                                serde_json::to_string(&req_id).unwrap(),
                                wait_paint
                            );
                            wm.eval_target(Some("main"), &script);
                        }
                        SessionCommand::Act { action } => {
                            let op_pre = action.get("op").and_then(Value::as_str).unwrap_or("");
                            if op_pre == "resize" {
                                let w = action.get("width").and_then(Value::as_u64).unwrap_or(1100) as u32;
                                let h = action.get("height").and_then(Value::as_u64).unwrap_or(720) as u32;
                                if let Some(main_slot) = wm.slots.get("main") {
                                    main_slot.window.set_min_inner_size(None::<LogicalSize<u32>>);
                                    main_slot.window.set_inner_size(LogicalSize::new(w, h));
                                }
                                let _ = reply.send(SessionReply::ok(json!({ "ok": true, "op": "resize", "width": w, "height": h })));
                                return;
                            }
                            if op_pre == "mock_dialog" {
                                let mocked = action
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .map(|s| {
                                        let p = PathBuf::from(s);
                                        if p.is_absolute() { p } else { app_dir.join(p) }
                                    });
                                if let Ok(guard) = shared.read() {
                                    if let Ok(mut q) = guard.mock_dialogs.lock() {
                                        q.push_back(mocked.clone());
                                    }
                                }
                                let _ = reply.send(SessionReply::ok(json!({
                                    "ok": true,
                                    "op": "mock_dialog",
                                    "queued_path": mocked.map(|p| p.to_string_lossy().into_owned()),
                                })));
                                return;
                            }
                            let req_id = format!("act_{next_req}");
                            next_req += 1;
                            pending_act.insert(req_id.clone(), reply);
                            let id_json = serde_json::to_string(&req_id).unwrap();
                            let op = action.get("op").and_then(Value::as_str).unwrap_or("");
                            let hold_ms = action.get("hold_ms").and_then(Value::as_u64).unwrap_or(0).min(10_000);
                            let target_win = action
                                .get("window")
                                .and_then(Value::as_str)
                                .unwrap_or("main")
                                .to_string();
                            if op == "key" && hold_ms > 0 {
                                let down_script = format!(
                                    "{INSPECT_JS}\nwindow.__pottoInspect.keyPhase({id_json}, {action}, 'down');"
                                );
                                wm.eval_target(Some(&target_win), &down_script);
                                let up_script = format!(
                                    "window.__pottoInspect && window.__pottoInspect.keyPhase({id_json}, {action}, 'up');"
                                );
                                let key_proxy = proxy.clone();
                                rt.spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
                                    let _ = key_proxy.send_event(HostEvent::EvalScript {
                                        label: Some(target_win),
                                        script: up_script,
                                    });
                                });
                                return;
                            }
                            let script = if op == "eval_js" {
                                let code = action.get("code").and_then(Value::as_str).unwrap_or("");
                                match build_eval_js_script(&id_json, code) {
                                    Ok(s) => s,
                                    Err(msg) => {
                                        if let Some(tx) = pending_act.remove(&req_id) {
                                            let _ = tx.send(SessionReply::err(msg));
                                        }
                                        return;
                                    }
                                }
                            } else {
                                format!(
                                    "{INSPECT_JS}\nwindow.__pottoInspect.runAct({id_json}, {action});"
                                )
                            };
                            wm.eval_target(Some(&target_win), &script);
                        }
                        SessionCommand::Events { wait_ms } => {
                            let bus = events.clone();
                            rt.spawn(async move {
                                let list = bus.wait_and_drain(wait_ms).await;
                                let _ = reply.send(SessionReply::ok(json!({ "events": list })));
                            });
                        }
                        SessionCommand::PushEvent { event } => {
                            let script = format!(
                                "window.__pottoInternal && window.__pottoInternal.dispatchEvent({event});"
                            );
                            wm.eval_target(None, &script);
                            let _ = reply.send(SessionReply::ok(json!({ "ok": true })));
                        }
                        SessionCommand::Stop => {
                            // Before the reply, so that the next command starts a new session.
                            if let Some(ref p) = cleanup_sock { let _ = std::fs::remove_file(p); }
                            cleanup_all_resources();
                            let _ = reply.send(SessionReply::ok(json!({ "stopped": true })));
                            *control_flow = ControlFlow::Exit;
                        }
                    },
                    _ => {}
                }
            }
            Event::LoopDestroyed => {
                cleanup_all_resources();
                if let Some(ref p) = cleanup_sock {
                    let _ = std::fs::remove_file(p);
                }
            }
            _ => {}
        }
    });
}

#[cfg(feature = "dev-cli")]
fn reload_manifest_and_policy(
    app_dir: &Path,
    data_dir_override: Option<&Path>,
    isolate_local: bool,
) -> Result<(AppManifest, PermissionPolicy, BTreeMap<String, String>), String> {
    let m = AppManifest::load_from_dir(app_dir).map_err(|e| e.to_string())?;
    let _ = crate::core::plugin_host::run_precompile_plugins(app_dir, &m, "auto");
    let app_data_dir = resolve_app_data_dir(&m.id, data_dir_override);
    let p = PermissionPolicy::from_config_with_options(
        app_dir,
        &m.permissions,
        app_data_dir,
        isolate_local,
    )
    .map_err(|e| e.to_string())?;
    let (lock, _) = deps::ensure_synced(app_dir, &m, false).map_err(|e| e.to_string())?;
    let imap = lock.map(|l| l.imports).unwrap_or_default();
    Ok((m, p, imap))
}

#[cfg(feature = "dev-cli")]
fn update_shared(
    shared: &Arc<RwLock<SharedAppState>>,
    m: AppManifest,
    p: PermissionPolicy,
    imap: BTreeMap<String, String>,
) -> Result<u64, String> {
    let mut g = shared
        .write()
        .map_err(|_| "shared app state lock poisoned".to_string())?;
    g.manifest = m;
    g.policy = p;
    g.import_map = imap;
    g.reload_epoch += 1;
    if let Ok(mut reqs) = g.failed_requests.lock() {
        reqs.clear();
    }
    if let Ok(mut crashes) = g.renderer_crashes.lock() {
        crashes.clear();
    }
    Ok(g.reload_epoch)
}

#[cfg(feature = "dev-cli")]
fn finish_inspect(item: PendingInspect) {
    let mut report = item.report.unwrap_or_else(|| json!({}));
    if let Some(obj) = report.as_object_mut() {
        obj.insert(
            "duration_ms".into(),
            json!(item.started.elapsed().as_millis()),
        );
        if let Some(path) = item.screenshot_path {
            if let Some(err) = item.png_error {
                obj.insert("screenshot_error".into(), json!(err));
            } else {
                obj.insert("screenshot_path".into(), json!(path));
            }
        }
    }
    let _ = item.reply.send(SessionReply::ok(report));
}

/// How far the main window has come with loading the current version of the app.
#[cfg(feature = "dev-cli")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Boot {
    /// The previous page has not made way yet.
    Replacing,
    Starting,
    Ready,
    /// The page did not finish starting in time.
    Stuck,
}

/// The bridge reports in 1.5 seconds after it runs at the latest, unless a script keeps it from
/// doing so.
#[cfg(feature = "dev-cli")]
const BOOT_TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 15 } else { 10 });
#[cfg(feature = "dev-cli")]
const REPLACE_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(feature = "dev-cli")]
fn schedule_boot_check(
    rt: &tokio::runtime::Runtime,
    proxy: &EventLoopProxy<HostEvent>,
    epoch: u64,
    after: Duration,
) {
    let proxy = proxy.clone();
    rt.spawn(async move {
        tokio::time::sleep(after).await;
        let _ = proxy.send_event(HostEvent::BootCheck { epoch });
    });
}

/// Loads the current version of the app into the main window.
#[cfg(feature = "dev-cli")]
fn load_main_page(
    wm: &mut WindowManager,
    proxy: &EventLoopProxy<HostEvent>,
    shared: &Arc<RwLock<SharedAppState>>,
    incognito: bool,
    previous: Boot,
    same_origin: bool,
) -> anyhow::Result<Boot> {
    let (manifest, headless) = shared
        .read()
        .map(|g| (g.manifest.clone(), g.headless))
        .map_err(|_| anyhow!("shared app state lock poisoned"))?;
    let origin = app_origin_for_id(&manifest.id);
    if previous == Boot::Stuck {
        // A page that blocks its thread does not react to a reload.
        let url = format!("{origin}/");
        let spec = WindowSpec::main(&manifest, &url, headless, incognito);
        wm.replace_webview("main", |window| build_webview(window, proxy, shared, &spec))?;
        return Ok(Boot::Starting);
    }
    let slot = wm
        .slots
        .get("main")
        .ok_or_else(|| anyhow!("main window closed"))?;
    reload_webview_clean(
        &slot.webview,
        &origin,
        same_origin && previous == Boot::Ready,
    )?;
    Ok(Boot::Replacing)
}

#[cfg(feature = "dev-cli")]
fn describe_stuck_page(shared: &Arc<RwLock<SharedAppState>>) -> String {
    if let Some(crash) = shared.read().ok().and_then(|g| {
        g.renderer_crashes
            .lock()
            .ok()
            .and_then(|c| c.last().cloned())
    }) {
        return crash;
    }
    let mut text = format!(
        "the page did not finish starting within {} seconds; a script may be running in an endless loop",
        BOOT_TIMEOUT.as_secs()
    );
    let failed: Vec<String> = shared
        .read()
        .ok()
        .and_then(|g| g.failed_requests.lock().ok().map(|list| list.clone()))
        .unwrap_or_default()
        .iter()
        .take(5)
        .map(|(status, path)| format!("{path} ({status})"))
        .collect();
    if !failed.is_empty() {
        text.push_str(&format!("; failed to load: {}", failed.join(", ")));
    }
    text
}

/// Reloads the WebView without injecting `?__potto_reload=N` query params so HashRouter
/// URLs (`#/books?tab=1`) and `location.search` stay completely clean.
#[cfg(feature = "dev-cli")]
fn reload_webview_clean(
    webview: &wry::WebView,
    origin: &str,
    can_location_reload: bool,
) -> Result<(), wry::Error> {
    if can_location_reload {
        let origin_json =
            serde_json::to_string(&format!("{origin}/")).unwrap_or_else(|_| "\"/\"".into());
        let script = format!(
            "(() => {{ try {{ if (location.origin === {orig}) {{ location.reload(); }} else {{ location.replace({url}); }} }} catch (_) {{ location.replace({url}); }} }})();",
            orig = serde_json::to_string(origin).unwrap_or_else(|_| "\"\"".into()),
            url = origin_json,
        );
        webview.evaluate_script(&script)
    } else {
        webview.load_url(&format!("{origin}/"))
    }
}

/// Wraps user JS for `potto act eval-js` so bare expressions (`document.title`,
/// `await fn()`, `{ a: 1 }`), async Promises, and multi-statement blocks (both explicit
/// `return ...` AND trailing expression values like `const x = 1; x + 2`) all evaluate
/// cleanly without CSP-blocked `new Function`, and syntax errors fail in <1ms.
#[cfg(feature = "dev-cli")]
fn build_eval_js_script(id_json: &str, code: &str) -> Result<String, String> {
    use oxc_ast::ast::{Expression, Statement};
    use oxc_span::GetSpan;

    let trimmed = code.trim();
    let body = if is_valid_js_expression(trimmed) {
        format!("return (\n{trimmed}\n);")
    } else {
        let prefix = "async () => {\n";
        let check_wrap = format!("{prefix}{trimmed}\n}};");
        let allocator = oxc_allocator::Allocator::default();
        let parsed =
            oxc_parser::Parser::new(&allocator, &check_wrap, oxc_span::SourceType::mjs()).parse();
        if parsed.panicked || !parsed.errors.is_empty() {
            let msg = parsed
                .errors
                .first()
                .map(|e| e.message.to_string())
                .unwrap_or_else(|| "invalid JavaScript syntax".into());
            return Err(format!("eval-js syntax error: {msg}"));
        }
        let mut rewritten = trimmed.to_string();
        if let Some(Statement::ExpressionStatement(wrap_stmt)) = parsed.program.body.first() {
            if let Expression::ArrowFunctionExpression(arrow) = &wrap_stmt.expression {
                if let Some(Statement::ExpressionStatement(last_expr_stmt)) =
                    arrow.body.statements.last()
                {
                    let prefix_len = prefix.len();
                    let stmt_s = (last_expr_stmt.span.start as usize).saturating_sub(prefix_len);
                    let stmt_e = (last_expr_stmt.span.end as usize).saturating_sub(prefix_len);
                    let expr_span = last_expr_stmt.expression.span();
                    let expr_s = (expr_span.start as usize).saturating_sub(prefix_len);
                    let expr_e = (expr_span.end as usize).saturating_sub(prefix_len);
                    if stmt_s <= expr_s && expr_e <= stmt_e && stmt_e <= rewritten.len() {
                        let expr_src = rewritten[expr_s..expr_e].to_string();
                        rewritten
                            .replace_range(stmt_s..stmt_e, &format!("return (\n{expr_src}\n);"));
                    }
                }
            }
        }
        rewritten
    };
    Ok(format!(
        "(async () => {{ try {{ const __raw = await (async () => {{\n{body}\n}})(); let __v = __raw === undefined ? null : __raw; try {{ JSON.stringify(__v); }} catch {{ __v = String(__v); }} window.__pottoInternal?.post({{ type: 'act_result', id: {id_json}, result: {{ ok: true, op: 'eval_js', value: __v }} }}); }} catch (e) {{ window.__pottoInternal?.post({{ type: 'act_result', id: {id_json}, result: {{ ok: false, error: String(e?.message || e) }} }}); }} }})();"
    ))
}

#[cfg(feature = "dev-cli")]
fn is_valid_js_expression(code: &str) -> bool {
    if code.is_empty() {
        return false;
    }
    let wrapped = format!("async () => (\n{code}\n);");
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, &wrapped, oxc_span::SourceType::mjs()).parse();
    !parsed.panicked && parsed.errors.is_empty()
}

#[cfg(all(test, feature = "dev-cli"))]
mod eval_js_tests {
    use super::*;

    #[test]
    fn classifies_expressions_vs_statement_blocks() {
        assert!(is_valid_js_expression("document.title"));
        assert!(is_valid_js_expression("1 + 2"));
        assert!(is_valid_js_expression("{ a: 1, b: 2 }"));
        assert!(is_valid_js_expression("await Promise.resolve(42)"));
        assert!(!is_valid_js_expression("const x = 1; return x + 2;"));
        assert!(!is_valid_js_expression("return document.title;"));
        assert!(!is_valid_js_expression(""));
    }

    #[test]
    fn returns_trailing_expression_in_multi_statement_blocks_and_catches_syntax_errors() {
        let s = build_eval_js_script("\"id1\"", "const a = 2; const b = 3; a + b").unwrap();
        assert!(s.contains("return (\na + b\n);"), "got: {s}");
        let explicit = build_eval_js_script("\"id2\"", "const a = 2; return a * 4;").unwrap();
        assert!(explicit.contains("return a * 4;"), "got: {explicit}");
        assert!(
            !explicit.contains("return (\nreturn"),
            "must not double-wrap return: {explicit}"
        );
        let err = build_eval_js_script("\"id3\"", "const broken = (() => {").unwrap_err();
        assert!(err.contains("eval-js syntax error"), "got: {err}");
    }
}
