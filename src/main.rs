//! Thin binary entry point; all CLI logic lives in [`rpi::cli`].

fn main() {
    if let Err(error) = rpi::cli::run() {
        let code = if matches!(error, rpi::Error::Cancelled) {
            eprintln!("rpi: {error}");
            130
        } else {
            eprintln!("rpi: {error}");
            1
        };
        std::process::exit(code);
    }
}
