//! Foreground lifecycle executor: only this execution owner's job or successor.
use crate::server::{Server, Shared};
use serde_json::Value;
use std::{
    env,
    fs::OpenOptions,
    process::{Command, Stdio},
};
#[cfg(unix)]
use {crate::server::stderr_json, serde_json::json, std::sync::atomic::Ordering};

/// The systemd unit treats this completed shutdown as a successful restart.
pub const SYSTEMD_RESTART_STATUS: i32 = 75;

pub fn systemd_managed() -> bool {
    cfg!(target_os = "linux")
        && env::var_os("INVOCATION_ID").is_some()
        && env::var_os("HRC_SYSTEMD_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub fn job_label() -> Option<String> {
    let label =
        env::var("HRC_LAUNCHD_LABEL").unwrap_or_else(|_| "com.praesidium.hrc-server".into());
    (env::var("XPC_SERVICE_NAME").ok().as_deref() == Some(label.as_str())).then_some(label)
}
pub fn execute(server: &Shared, grant: Value) {
    #[cfg(unix)]
    if grant["action"] == "stop"
        && let Some(label) = job_label()
    {
        *server.lifecycle.pending_grant.lock().unwrap() = Some(grant.clone());
        let target = format!("gui/{}/{label}", hrc_platform::uid());
        let spawned = tokio::process::Command::new("launchctl")
            .args(["bootout", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("PRAESIDIUM_CALLER", "rusthrc")
            .spawn();
        match spawned {
            Ok(mut child) => {
                let weak = std::sync::Arc::downgrade(server);
                tokio::spawn(async move {
                    let status = child.wait().await;
                    if !status.as_ref().is_ok_and(|s| s.success())
                        && let Some(server) = weak.upgrade()
                        && !server.controller.shutting_down.load(Ordering::SeqCst)
                    {
                        *server.lifecycle.pending_grant.lock().unwrap() = None;
                        server.lifecycle.in_progress.store(false, Ordering::SeqCst);
                        stderr_json(
                            "error",
                            "server",
                            "server.lifecycle.bootout_failed",
                            json!({"pid":std::process::id(),"requestId":grant["requestId"],"exitCode":status.ok().and_then(|s|s.code())}),
                        );
                    }
                });
            }
            Err(error) => {
                *server.lifecycle.pending_grant.lock().unwrap() = None;
                server.lifecycle.in_progress.store(false, Ordering::SeqCst);
                stderr_json(
                    "error",
                    "server",
                    "server.lifecycle.execute_failed",
                    json!({"requestId":grant["requestId"],"error":error.to_string()}),
                );
            }
        }
        return;
    }
    server.lifecycle.requested.send_replace(Some(grant));
}
/// Spawn only after teardown released this owner's socket/lock; wait for its exit.
pub fn successor(server: &Server) -> anyhow::Result<()> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(server.runtime.join("server.log"))
        .ok();
    #[cfg(windows)]
    let mut child = Command::new(env::current_exe()?);
    #[cfg(unix)]
    let mut child = Command::new("/bin/sh");
    #[cfg(unix)]
    child
        .args([
            "-c",
            "while kill -0 \"$0\" 2>/dev/null; do sleep 0.05; done; exec \"$@\"",
        ])
        .arg(std::process::id().to_string())
        .arg(env::current_exe()?);
    child.args(env::args_os().skip(1)).stdin(Stdio::null());
    if let Some(log) = log {
        child
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
    } else {
        child.stdout(Stdio::null()).stderr(Stdio::null());
    }
    hrc_platform::detach(&mut child);
    child.env("PRAESIDIUM_CALLER", "rusthrc").spawn()?;
    Ok(())
}
