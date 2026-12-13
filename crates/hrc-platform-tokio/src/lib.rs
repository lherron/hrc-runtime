//! Async AF_UNIX transport. No TCP endpoint is created.
#[cfg(unix)]
pub use tokio::net::{UnixListener as LocalListener, UnixStream as LocalStream};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
