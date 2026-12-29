#![cfg_attr(feature = "dev-cli", allow(dead_code))]
// Otherwise Windows opens a console window along with every packed app.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod core;
mod host;
#[cfg(feature = "dev-cli")]
mod platform;
mod sys;

fn main() {
    host::standalone::run_packed_app();
    host::standalone::report(concat!(
        "potto-runtime ",
        env!("CARGO_PKG_VERSION"),
        " is a standalone app stub (expects embedded app.pak; use 'potto pack' to assemble)."
    ));
    std::process::exit(2);
}
