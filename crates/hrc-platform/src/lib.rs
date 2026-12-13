//! Blocking OS primitives. The async callers retain their timeout and I/O policy.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

pub fn try_lock(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    file.try_lock()
}

pub enum Probe {
    Commands,
    WideCommands,
    Command(i64),
}

pub use cardo_local::{LocalListener, LocalStream};

/// The cloned handles share socket options. Bound only the HTTP handshake.
pub fn handshake<T>(
    path: &std::path::Path,
    timeout: std::time::Duration,
    open: impl FnOnce(LocalStream, LocalStream) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let socket = LocalStream::connect(path)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    let result = open(socket.try_clone()?, socket.try_clone()?)?;
    socket.set_read_timeout(None)?;
    socket.set_write_timeout(None)?;
    Ok(result)
}

/// Unix needs an explicit mode at creation. Windows inherits the profile ACL.
pub fn private_file() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

pub fn private_directory() -> std::fs::DirBuilder {
    let mut options = std::fs::DirBuilder::new();
    options.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut options, 0o700);
    options
}
