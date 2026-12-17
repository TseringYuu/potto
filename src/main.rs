mod cli;
mod core;
mod host;
mod platform;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = cli::run(args) {
        eprintln!("potto error: {err}");
        std::process::exit(1);
    }
}
