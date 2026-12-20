#![cfg_attr(feature = "dev-cli", allow(dead_code))]

mod core;
mod host;
#[cfg(feature = "dev-cli")]
mod platform;
mod sys;

fn main() {
    match core::pak::detect_embedded_pak() {
        Ok(Some(pak)) => {
            if let Err(err) = host::window::run_standalone(pak) {
                eprintln!("potto-runtime error: {err}");
                std::process::exit(1);
            }
        }
        Ok(None) => {
            eprintln!(
                "potto-runtime {} is a standalone app stub (expects embedded app.pak; use 'potto pack' to assemble).",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(2);
        }
        Err(err) => {
            eprintln!("potto-runtime archive error: {err}");
            std::process::exit(1);
        }
    }
}
