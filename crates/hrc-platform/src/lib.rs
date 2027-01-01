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

/// Bound the HTTP handshake on the actual handles used for I/O. Winsock
/// clones can retain their own timeout after another handle clears it.
pub fn handshake<T>(
    path: &std::path::Path,
    timeout: std::time::Duration,
    open: impl FnOnce(LocalStream, LocalStream) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let writer = LocalStream::connect(path)?;
    let reader = writer.try_clone()?;
    reader.set_read_timeout(Some(timeout))?;
    writer.set_write_timeout(Some(timeout))?;
    open(reader, writer)
}

pub fn finish_handshake(reader: &LocalStream, writer: &LocalStream) -> std::io::Result<()> {
    reader.set_read_timeout(None)?;
    writer.set_write_timeout(None)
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

/// How busy this machine is now. Windows has no load average, so it reports
/// the threads waiting for a processor.
pub struct Load {
    pub measure: &'static str,
    pub value: f64,
    pub cores: usize,
}

pub fn load() -> Option<Load> {
    let (measure, value) = load_reading()?;
    let cores = std::thread::available_parallelism().ok()?.get();
    Some(Load {
        measure,
        value,
        cores,
    })
}
