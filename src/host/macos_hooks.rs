//! Hooks into the delegate classes of tao and wry, for what the two keep to themselves.

use crate::host::HostEvent;
use block2::Block;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{sel, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};
use objc2_web_kit::{WKNavigationAction, WKNavigationActionPolicy, WKWebView};
use std::cell::{Cell, RefCell};
use std::mem::transmute;
use std::sync::OnceLock;
use tao::event_loop::EventLoopProxy;
use wry::{WebView, WebViewExtMacOS};

thread_local! {
    static IS_WINDOW_NAVIGATION: Cell<bool> = const { Cell::new(true) };
    static QUIT_NEEDS_CONSENT: Cell<bool> = const { Cell::new(false) };
    static QUIT_PROXY: RefCell<Option<EventLoopProxy<HostEvent>>> = const { RefCell::new(None) };
}

type DecidePolicy = unsafe extern "C-unwind" fn(
    &AnyObject,
    Sel,
    &WKWebView,
    &WKNavigationAction,
    &Block<dyn Fn(WKNavigationActionPolicy)>,
);

static WRY_DECIDE_POLICY: OnceLock<DecidePolicy> = OnceLock::new();

/// Whether the navigation that wry's handler is being asked about is one of the window. Frames
/// inside the page and requests for new windows go through the same handler.
pub fn is_window_navigation() -> bool {
    IS_WINDOW_NAVIGATION.get()
}

/// Makes [`is_window_navigation`] work. One call covers all web views, which share a class.
pub fn watch_navigations(webview: &WebView) {
    if WRY_DECIDE_POLICY.get().is_some() {
        return;
    }
    let Some(delegate) = (unsafe { webview.webview().navigationDelegate() }) else {
        return;
    };
    let delegate: &AnyObject = (*delegate).as_ref();
    let Some(method) = delegate
        .class()
        .instance_method(sel!(webView:decidePolicyForNavigationAction:decisionHandler:))
    else {
        return;
    };
    // SAFETY: both functions have the signature that `WKNavigationDelegate` declares.
    unsafe {
        let _ = WRY_DECIDE_POLICY.set(transmute::<Imp, DecidePolicy>(method.implementation()));
        method.set_implementation(transmute::<DecidePolicy, Imp>(decide_policy));
    }
}

unsafe extern "C-unwind" fn decide_policy(
    this: &AnyObject,
    selector: Sel,
    webview: &WKWebView,
    action: &WKNavigationAction,
    handler: &Block<dyn Fn(WKNavigationActionPolicy)>,
) {
    let target = unsafe { action.targetFrame() };
    IS_WINDOW_NAVIGATION.set(target.is_some_and(|frame| unsafe { frame.isMainFrame() }));
    if let Some(original) = WRY_DECIDE_POLICY.get() {
        unsafe { original(this, selector, webview, action, handler) };
    }
    IS_WINDOW_NAVIGATION.set(true);
}

/// Cmd+Q, the Dock and a logout end the app without closing its windows. This makes them wait
/// while [`require_consent_to_quit`] is on, and send `QuitRequested` instead.
pub fn watch_quit(proxy: &EventLoopProxy<HostEvent>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() else {
        return;
    };
    QUIT_PROXY.set(Some(proxy.clone()));
    let delegate: &AnyObject = (*delegate).as_ref();
    let class: *const AnyClass = delegate.class();
    // SAFETY: the function has the signature that `NSApplicationDelegate` declares and the type
    // encoding describes. tao's class does not have this method.
    unsafe {
        class_addMethod(
            class.cast_mut(),
            sel!(applicationShouldTerminate:),
            transmute::<ShouldTerminate, Imp>(should_terminate),
            c"Q@:@".as_ptr(),
        );
    }
}

pub fn require_consent_to_quit(required: bool) {
    QUIT_NEEDS_CONSENT.set(required);
}

type ShouldTerminate =
    unsafe extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> NSApplicationTerminateReply;

unsafe extern "C-unwind" fn should_terminate(
    _this: &AnyObject,
    _selector: Sel,
    _app: &AnyObject,
) -> NSApplicationTerminateReply {
    if !QUIT_NEEDS_CONSENT.get() {
        return NSApplicationTerminateReply::TerminateNow;
    }
    QUIT_PROXY.with_borrow(|proxy| {
        if let Some(proxy) = proxy {
            let _ = proxy.send_event(HostEvent::QuitRequested);
        }
    });
    NSApplicationTerminateReply::TerminateCancel
}
