use block2::RcBlock;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
use objc2_foundation::{NSDictionary, NSError};
use std::cell::RefCell;
use tokio::sync::oneshot;
use wry::{WebView, WebViewExtMacOS};

/// Keeps the headless session window completely invisible, non-focusable, and click-through
/// while letting WebKit's compositor render frames for `WKWebView.takeSnapshotWithConfiguration:`.
pub fn apply_headless_window_style(webview: &WebView) {
    let ns_window = webview.ns_window();
    ns_window.setAlphaValue(0.0);
    ns_window.setIgnoresMouseEvents(true);
    ns_window.orderBack(None);
}

/// Captures a hardware-composited PNG snapshot of the WebView without stealing focus.
pub fn capture_png(webview: &WebView, tx: oneshot::Sender<Result<Vec<u8>, String>>) {
    let wk = webview.webview();
    let sender = RefCell::new(Some(tx));
    let block = RcBlock::new(move |image_ptr: *mut NSImage, error_ptr: *mut NSError| {
        let Some(tx) = sender.borrow_mut().take() else {
            return;
        };
        if !error_ptr.is_null() {
            let err = unsafe { &*error_ptr };
            let _ = tx.send(Err(format!("WKWebView snapshot error: {err:?}")));
            return;
        }
        if image_ptr.is_null() {
            let _ = tx.send(Err("WKWebView returned null NSImage".into()));
            return;
        }
        let image = unsafe { &*image_ptr };
        let Some(tiff) = image.TIFFRepresentation() else {
            let _ = tx.send(Err(
                "failed to obtain TIFFRepresentation from NSImage".into()
            ));
            return;
        };
        let Some(rep) = NSBitmapImageRep::imageRepWithData(&tiff) else {
            let _ = tx.send(Err("failed to create NSBitmapImageRep".into()));
            return;
        };
        let props = NSDictionary::new();
        let png_data =
            unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) };
        match png_data {
            Some(data) => {
                let _ = tx.send(Ok(data.to_vec()));
            }
            None => {
                let _ = tx.send(Err("failed to encode PNG from NSBitmapImageRep".into()));
            }
        }
    });

    unsafe {
        wk.takeSnapshotWithConfiguration_completionHandler(None, &block);
    }
}
