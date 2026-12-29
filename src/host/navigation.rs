//! Where the windows of an app may go, and which pages the host listens to.
//!
//! A page from anywhere else must neither reach `potto:sys` nor take over a window of the app, so
//! links to the outside open in the default browser.

use crate::host::{app_origin_for_id, HostEvent, SharedAppState};
use crate::sys::sidecar;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;

/// Whether `url` lies within `origin`, which comes without a trailing slash.
fn is_within(url: &str, origin: &str) -> bool {
    url.strip_prefix(origin)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// Whether the page at `url` belongs to the app: one of its own, or of a sidecar it is running.
pub fn is_own_page(url: &str, origin: &str) -> bool {
    is_within(url, origin) || sidecar::is_active_http_sidecar_url(url)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Window,
    Browser,
    Nowhere,
}

/// Where a link to `url` leads.
fn destination(url: &str, origin: &str) -> Destination {
    let has_scheme = |schemes: &[&str]| {
        url.split_once(':')
            .is_some_and(|(scheme, _)| schemes.iter().any(|s| scheme.eq_ignore_ascii_case(s)))
    };
    // The page itself makes up what the schemes in the first list show, and the host does not
    // listen to any of it.
    if is_own_page(url, origin) || has_scheme(&["about", "blob", "data", "javascript"]) {
        Destination::Window
    } else if has_scheme(&["http", "https", "mailto", "tel"]) {
        Destination::Browser
    } else {
        Destination::Nowhere
    }
}

/// Decides for one window what its pages may do.
#[derive(Clone)]
pub struct Gatekeeper {
    state: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
    label: String,
}

impl Gatekeeper {
    pub fn new(
        state: &Arc<RwLock<SharedAppState>>,
        proxy: &EventLoopProxy<HostEvent>,
        label: &str,
    ) -> Self {
        Self {
            state: state.clone(),
            proxy: proxy.clone(),
            label: label.to_string(),
        }
    }

    /// Whether a message sent by the page or frame at `url` may reach the host.
    pub fn accepts_messages_from(&self, url: &str) -> bool {
        self.origin()
            .is_some_and(|origin| is_own_page(url, &origin))
    }

    /// Whether the window may load `url`. If it belongs into the browser, it is opened there.
    pub fn lets_window_load(&self, url: &str) -> bool {
        #[cfg(target_os = "macos")]
        if !crate::host::macos_hooks::is_window_navigation() {
            // The content security policy decides about frames.
            return true;
        }
        let Some(origin) = self.origin() else {
            return false;
        };
        let to = destination(url, &origin);
        if to != Destination::Window {
            self.lead_outside(url, to);
        }
        to == Destination::Window
    }

    /// For `window.open()` and `target="_blank"`, which open no windows of the app: that is what
    /// `win.open` is for.
    pub fn handle_new_window(&self, url: &str) {
        if let Some(origin) = self.origin() {
            self.lead_outside(url, destination(url, &origin));
        }
    }

    fn lead_outside(&self, url: &str, to: Destination) {
        let headless = self.state.read().map(|g| g.headless).unwrap_or(true);
        let note = match to {
            Destination::Browser if !headless => {
                open_in_browser(url);
                return;
            }
            Destination::Browser => "in headless mode, the browser does not open",
            Destination::Window => "use win.open from potto:sys to open a window for",
            Destination::Nowhere => "apps cannot open",
        };
        let message = serde_json::to_string(&format!("potto: {note} {url}")).unwrap_or_default();
        let _ = self.proxy.send_event(HostEvent::EvalScript {
            label: Some(self.label.clone()),
            script: format!("console.warn({message});"),
        });
    }

    fn origin(&self) -> Option<String> {
        let state = self.state.read().ok()?;
        Some(app_origin_for_id(&state.manifest.id))
    }
}

/// Opens a web page or mail address in the application that the user has chosen for it.
fn open_in_browser(url: &str) {
    // A page may get here in a loop.
    const AT_MOST_EVERY: Duration = Duration::from_millis(500);
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.is_some_and(|at| at.elapsed() < AT_MOST_EVERY) {
        return;
    }
    *last = Some(Instant::now());

    #[cfg(target_os = "macos")]
    if let Some(url) =
        objc2_foundation::NSURL::URLWithString(&objc2_foundation::NSString::from_str(url))
    {
        objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
    }
    #[cfg(target_os = "windows")]
    {
        let url = windows_core::HSTRING::from(url);
        // Starting a browser can take a while.
        std::thread::spawn(move || unsafe {
            use windows::Win32::System::Com::{
                CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            };
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            ShellExecuteW(
                None,
                windows_core::w!("open"),
                &url,
                None,
                None,
                SW_SHOWNORMAL,
            );
        });
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = url;
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "potto://dev.test.app";

    #[test]
    fn origins_match_as_a_whole() {
        for own in [
            "potto://dev.test.app",
            "potto://dev.test.app/",
            "potto://dev.test.app/settings.html?a=1#b",
            "potto://dev.test.app?a",
            "potto://dev.test.app#b",
        ] {
            assert!(is_within(own, APP), "{own}");
        }
        for other in [
            "potto://dev.test.app.evil/",
            "potto://dev.test.apple",
            "potto://dev.test.app@evil/",
            "potto://dev.test.app:80/",
            "https://dev.test.app/",
            "https://evil/?potto://dev.test.app/",
            "",
        ] {
            assert!(!is_within(other, APP), "{other}");
        }
    }

    #[test]
    fn only_pages_of_the_app_stay_in_the_window() {
        for (url, to) in [
            ("potto://dev.test.app/two.html", Destination::Window),
            ("about:blank", Destination::Window),
            ("blob:potto://dev.test.app/0a1b", Destination::Window),
            ("https://example.com/", Destination::Browser),
            ("HTTPS://example.com/", Destination::Browser),
            ("mailto:a@example.com", Destination::Browser),
            // Sidecars count while they run, and none does here.
            ("http://127.0.0.1:8080/", Destination::Browser),
            ("potto://dev.other.app/", Destination::Nowhere),
            ("file:///etc/hosts", Destination::Nowhere),
            ("vscode://open?x", Destination::Nowhere),
            ("no scheme", Destination::Nowhere),
        ] {
            assert_eq!(destination(url, APP), to, "{url}");
        }
    }

    #[test]
    fn the_host_does_not_listen_to_what_pages_make_up() {
        for url in [
            "about:blank",
            "about:srcdoc",
            "blob:potto://dev.test.app/0a1b",
            "data:text/html,potto://dev.test.app/",
        ] {
            assert!(!is_own_page(url, APP), "{url}");
        }
    }
}
