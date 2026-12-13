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
