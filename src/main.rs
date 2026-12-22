mod cli;
mod core;
mod host;
mod pack;
mod platform;
mod sys;

fn main() {
    // 1. Standalone packaged app mode (macOS .app/Contents/Resources/app.pak or Windows PE trailer)
    match core::pak::detect_embedded_pak() {
        Ok(Some(pak)) => {
            if let Err(err) = host::window::run_standalone(pak) {
                eprintln!("potto standalone error: {err:#}");
                std::process::exit(1);
            }
            return;
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("potto embedded archive error: {err}");
            std::process::exit(1);
        }
    }

    // 2. Developer CLI & MCP mode
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = cli::run(args) {
        eprintln!("potto error: {err:#}");
        std::process::exit(1);
    }
}
