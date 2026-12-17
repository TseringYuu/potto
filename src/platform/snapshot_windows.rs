use tokio::sync::oneshot;
use wry::WebView;

pub fn apply_headless_window_style(_webview: &WebView) {
    // M3 Windows CI target: position offscreen/non-activating via Win32 SW_SHOWNOACTIVATE.
}

pub fn capture_png(_webview: &WebView, tx: oneshot::Sender<Result<Vec<u8>, String>>) {
    // M3 Windows CI target: ICoreWebView2::CapturePreview(PNG) via WebViewExtWindows.
    let _ = tx.send(Err("Windows CapturePreview wiring pending M3 Windows pass".into()));
}
