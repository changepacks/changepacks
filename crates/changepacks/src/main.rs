//! # changepacks
//!
//! Binary entry point for the changepacks CLI tool.
//!
//! Delegates to `changepacks_cli::run_standalone()`. Handles graceful
//! exit on user cancellation (Ctrl+C or ESC) and prints error messages on failure.

#[cfg(not(tarpaulin_include))]
fn main() {
    if let Err(e) = changepacks_cli::run_standalone() {
        changepacks_cli::exit_if_user_cancelled(&e);
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}
