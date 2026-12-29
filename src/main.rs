mod cli;
mod core;
mod host;
mod pack;
mod platform;
mod sys;

fn main() {
    // 1. Standalone packaged app mode (macOS .app/Contents/Resources/app.pak or Windows PE trailer)
    host::standalone::run_packed_app();

    // 2. Developer CLI & MCP mode
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = cli::run(args) {
        eprintln!("potto error: {err:#}");
        std::process::exit(1);
    }
}
