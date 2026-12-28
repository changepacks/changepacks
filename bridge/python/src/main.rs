//! # changepacks-python-bridge
//!
//! Standalone binary for `PyPI` distribution of changepacks.
//!
//! Compiled with maturin as a native executable that can be invoked from Python. The
//! Python stub locates this binary via sysconfig paths and executes it with command-line
//! arguments forwarded from sys.argv.

#[cfg(not(tarpaulin_include))]
fn main() {
    if let Err(e) = changepacks_cli::run_standalone() {
        changepacks_cli::exit_if_user_cancelled(&e);
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}
