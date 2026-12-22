use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use webview2_com::CapturePreviewCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, ShowWindow, GWL_EXSTYLE, LWA_ALPHA,
    SW_SHOWNOACTIVATE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use wry::{WebView, WebViewExtWindows};

/// Keeps the headless Windows host invisible, click-through, and absent from the taskbar
/// without stealing focus, while keeping WebView2 compositing alive for CapturePreview.
pub fn apply_headless_window_style(webview: &WebView) {
    let controller = webview.controller();
    let mut hwnd = HWND::default();
    if unsafe { controller.ParentWindow(&mut hwnd) }.is_ok() && !hwnd.0.is_null() {
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let flags = ex
                | (WS_EX_LAYERED.0 as i32)
                | (WS_EX_TRANSPARENT.0 as i32)
                | (WS_EX_TOOLWINDOW.0 as i32);
            SetWindowLongW(hwnd, GWL_EXSTYLE, flags);
            let _ = SetLayeredWindowAttributes(hwnd, Default::default(), 0, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

/// Captures a hardware-composited PNG snapshot from WebView2 without stealing focus.
pub fn capture_png(webview: &WebView, tx: oneshot::Sender<Result<Vec<u8>, String>>) {
    let core = webview.webview();
    let Some(stream) = (unsafe { SHCreateMemStream(None) }) else {
        let _ = tx.send(Err("SHCreateMemStream returned null".into()));
        return;
    };

    let sender = Arc::new(Mutex::new(Some(tx)));
    let handler_sender = Arc::clone(&sender);
    let stream_clone = stream.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
        let Some(tx) = handler_sender.lock().ok().and_then(|mut g| g.take()) else {
            return Ok(());
        };
        if let Err(err) = hr {
            let _ = tx.send(Err(format!("WebView2 CapturePreview failed: {err}")));
            return Ok(());
        }
        let _ = tx.send(read_istream_all(&stream_clone));
        Ok(())
    }));

    if let Err(err) = unsafe {
        core.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            &stream,
            &handler,
        )
    } {
        if let Some(tx) = sender.lock().ok().and_then(|mut g| g.take()) {
            let _ = tx.send(Err(format!("CapturePreview call error: {err}")));
        }
    }
}

fn read_istream_all(stream: &IStream) -> Result<Vec<u8>, String> {
    unsafe {
        let mut stat = STATSTG::default();
        stream
            .Stat(&mut stat, STATFLAG_NONAME)
            .map_err(|e| format!("IStream::Stat failed: {e}"))?;
        let total = stat.cbSize as usize;
        stream
            .Seek(0, STREAM_SEEK_SET, None)
            .map_err(|e| format!("IStream::Seek failed: {e}"))?;

        let mut buf = vec![0u8; total];
        let mut offset = 0usize;
        while offset < total {
            let mut read_now = 0u32;
            let chunk = (total - offset).min(u32::MAX as usize) as u32;
            let hr = stream.Read(
                buf[offset..].as_mut_ptr() as *mut _,
                chunk,
                Some(&mut read_now),
            );
            if hr.is_err() {
                return Err(format!("IStream::Read failed: {hr:?}"));
            }
            if read_now == 0 {
                break;
            }
            offset += read_now as usize;
        }
        buf.truncate(offset);
        Ok(buf)
    }
}
