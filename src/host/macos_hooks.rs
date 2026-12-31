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
    static HOST_PROXY: RefCell<Option<EventLoopProxy<HostEvent>>> = const { RefCell::new(None) };
}

type DecidePolicy = unsafe extern "C-unwind" fn(
    &AnyObject,
    Sel,
    &WKWebView,
    &WKNavigationAction,
    &Block<dyn Fn(WKNavigationActionPolicy)>,
);
type ContentTerminated = unsafe extern "C-unwind" fn(&AnyObject, Sel, &WKWebView);

static WRY_DECIDE_POLICY: OnceLock<DecidePolicy> = OnceLock::new();
static WRY_CONTENT_TERMINATED: OnceLock<Option<ContentTerminated>> = OnceLock::new();

/// Whether the navigation that wry's handler is being asked about is one of the window. Frames
/// inside the page and requests for new windows go through the same handler.
pub fn is_window_navigation() -> bool {
    IS_WINDOW_NAVIGATION.get()
}

/// Hooks `WKNavigationDelegate` for main-frame navigation detection AND `WebContent` renderer
/// crash/Jetsam termination observability. One swizzle covers all web views sharing wry's delegate class.
pub fn watch_navigations(webview: &WebView, proxy: &EventLoopProxy<HostEvent>) {
    HOST_PROXY.set(Some(proxy.clone()));
    let Some(delegate) = (unsafe { webview.webview().navigationDelegate() }) else {
        return;
    };
    let delegate: &AnyObject = (*delegate).as_ref();
    if WRY_DECIDE_POLICY.get().is_none() {
        if let Some(method) = delegate
            .class()
            .instance_method(sel!(webView:decidePolicyForNavigationAction:decisionHandler:))
        {
            // SAFETY: both functions have the signature that `WKNavigationDelegate` declares.
            unsafe {
                let _ =
                    WRY_DECIDE_POLICY.set(transmute::<Imp, DecidePolicy>(method.implementation()));
                method.set_implementation(transmute::<DecidePolicy, Imp>(decide_policy));
            }
        }
    }
    if WRY_CONTENT_TERMINATED.get().is_none() {
        if let Some(method) = delegate
            .class()
            .instance_method(sel!(webViewWebContentProcessDidTerminate:))
        {
            unsafe {
                let _ = WRY_CONTENT_TERMINATED.set(Some(transmute::<Imp, ContentTerminated>(
                    method.implementation(),
                )));
                method.set_implementation(transmute::<ContentTerminated, Imp>(
                    web_content_terminated,
                ));
            }
        } else {
            let class: *const AnyClass = delegate.class();
            unsafe {
                let _ = WRY_CONTENT_TERMINATED.set(None);
                class_addMethod(
                    class.cast_mut(),
                    sel!(webViewWebContentProcessDidTerminate:),
                    transmute::<ContentTerminated, Imp>(web_content_terminated),
                    c"v@:@".as_ptr(),
                );
            }
        }
    }
}

unsafe extern "C-unwind" fn web_content_terminated(
    this: &AnyObject,
    selector: Sel,
    webview: &WKWebView,
) {
    if let Some(Some(original)) = WRY_CONTENT_TERMINATED.get() {
        unsafe { original(this, selector, webview) };
    }
    HOST_PROXY.with_borrow(|proxy| {
        if let Some(proxy) = proxy {
            let _ = proxy.send_event(HostEvent::RendererProcessTerminated);
        }
    });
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
    HOST_PROXY.set(Some(proxy.clone()));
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
    HOST_PROXY.with_borrow(|proxy| {
        if let Some(proxy) = proxy {
            let _ = proxy.send_event(HostEvent::QuitRequested);
        }
    });
    NSApplicationTerminateReply::TerminateCancel
}
