#[cfg(target_os = "macos")]
mod snapshot_macos;
#[cfg(target_os = "windows")]
mod snapshot_windows;

#[cfg(target_os = "macos")]
pub use snapshot_macos::{apply_headless_window_style, capture_png};

#[cfg(target_os = "windows")]
pub use snapshot_windows::{apply_headless_window_style, capture_png};

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn apply_headless_window_style(_webview: &wry::WebView) {}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn capture_png(
    _webview: &wry::WebView,
    tx: tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
) {
    let _ = tx.send(Err(
        "native screenshot is not yet implemented on this OS".into()
    ));
}
