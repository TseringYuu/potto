//! Starts the app that `potto pack` put into this executable.

use crate::core::pak::detect_embedded_pak;
use crate::host::window::run_standalone;

/// Runs the packed app until it quits, which also ends the process. Returns if there is none.
pub fn run_packed_app() {
    let failure = match detect_embedded_pak() {
        Ok(None) => return,
        Ok(Some(pak)) => {
            #[cfg(windows)]
            std::panic::set_hook(Box::new(|panic| report(&panic.to_string())));
            match run_standalone(pak, is_smoke_test()) {
                Ok(()) => std::process::exit(0),
                Err(error) => explain(&error),
            }
        }
        Err(error) => format!("The app in this file is damaged: {error:#}"),
    };
    report(&failure);
    std::process::exit(1);
}

/// With `POTTO_SMOKE_TEST=1` a packed app starts without a visible window and quits as soon as its
/// page is up. The exit code tells whether it got there without errors.
fn is_smoke_test() -> bool {
    std::env::var_os("POTTO_SMOKE_TEST").is_some_and(|value| value == "1")
}

fn explain(error: &anyhow::Error) -> String {
    #[cfg(windows)]
    if wry::webview_version().is_err() {
        return "This app needs the Microsoft Edge WebView2 Runtime, which is not installed. \
                Get it from https://go.microsoft.com/fwlink/p/?LinkId=2124703"
            .into();
    }
    format!("The app could not start: {error:#}")
}

/// Says why there is nothing to see.
pub fn report(message: &str) {
    eprintln!("potto: {message}");
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        // Started from Explorer, the process has no console that would show the line above.
        if std::io::stderr().as_raw_handle().is_null() && !is_smoke_test() {
            let exe = std::env::current_exe().unwrap_or_default();
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title(exe.file_stem().unwrap_or_default().to_string_lossy())
                .set_description(message)
                .show();
        }
    }
}
