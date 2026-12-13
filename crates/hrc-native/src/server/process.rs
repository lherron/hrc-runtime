//! Async subprocess glue. Only the daemon owns deadlines and pipe draining.
use anyhow::Result;
use hrc_platform::{Probe, ProcessTree};
use std::{process::Output, time::Duration};
use tokio::process::{Child, Command};

pub(super) fn spawn_tree(cmd: &mut Command) -> std::io::Result<(Child, ProcessTree)> {
    hrc_platform::prepare_tree(cmd.as_std_mut());
    let child = cmd.spawn()?;
    #[cfg(unix)]
    let group = hrc_platform::child_group(child.id().expect("new child"));
    #[cfg(windows)]
    let group = {
        use std::os::windows::io::BorrowedHandle;
        // SAFETY: the newly spawned child owns this handle throughout assignment.
        let handle = unsafe { BorrowedHandle::borrow_raw(child.raw_handle().expect("new child")) };
        hrc_platform::assign_suspended(handle)?
    };
    Ok((child, group))
}

#[cfg(unix)]
pub(super) async fn bounded(
    cmd: std::process::Command,
    timeout: Duration,
) -> Result<Option<Output>> {
    let mut cmd = Command::from(cmd);
    cmd.kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.env("PRAESIDIUM_CALLER", "rusthrc").output()).await {
        Ok(out) => Ok(Some(out?)),
        Err(_) => Ok(None),
    }
}

pub(super) async fn probe(probe: Probe, timeout: Duration) -> Result<Option<Output>> {
    #[cfg(unix)]
    return bounded(hrc_platform::process_command(probe), timeout).await;
    #[cfg(windows)]
    match tokio::time::timeout(
        timeout,
        tokio::task::spawn_blocking(move || hrc_platform::enumerate(probe)),
    )
    .await
    {
        Ok(out) => Ok(Some(out??)),
        Err(_) => Ok(None),
    }
}
