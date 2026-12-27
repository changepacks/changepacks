//! # changepacks-node-bridge
//!
//! N-API FFI bindings for npm distribution of changepacks.
//!
//! Wraps the changepacks CLI as an async N-API function callable from Node.js. Built
//! with napi-rs to produce native modules for `x86_64` and `aarch64` targets on Windows,
//! macOS, and Linux.

use napi::{Error, Result};
use napi_derive::napi;

#[napi]
/// # Errors
///
/// Returns an error if the CLI command execution fails.
#[cfg(not(tarpaulin_include))]
pub async fn main(argv: Option<Vec<String>>) -> Result<()> {
  // JS supplies the script name and CLI arguments without Node's runtime flags.
  // Keep the original no-argument entry point for existing callers.
  match argv {
    Some(args) => changepacks_cli::main(&args).await,
    None => changepacks_cli::main_from_env(true).await,
  }
  .inspect_err(changepacks_cli::exit_if_user_cancelled)
  .map_err(|e| Error::from_reason(format!("{e:#}")))
}
