//! Per-launch keeper state. Capture before Tokio or any child starts.
use std::{path::PathBuf, sync::OnceLock, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

struct Keeper {
    socket: PathBuf,
    grant: uuid::Uuid,
}
static KEEPER: OnceLock<Keeper> = OnceLock::new();

/// # Safety
/// Called once by main while the process is single-threaded.
pub unsafe fn capture() -> anyhow::Result<()> {
    let socket = std::env::var_os("HRC_KEEPER_SOCKET");
    let grant = std::env::var_os("HRC_KEEPER_GRANT");
    // SAFETY: the caller has not started any threads yet.
    unsafe {
        std::env::remove_var("HRC_KEEPER_SOCKET");
        std::env::remove_var("HRC_KEEPER_GRANT");
    }
    match (socket, grant) {
        (None, None) => Ok(()),
        (Some(socket), Some(grant)) if !socket.is_empty() => {
            let grant = grant
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("keeper_invalid_configuration"))?;
            KEEPER
                .set(Keeper {
                    socket: socket.into(),
                    grant,
                })
                .map_err(|_| anyhow::anyhow!("keeper_already_configured"))
        }
        _ => anyhow::bail!("keeper_invalid_configuration"),
    }
}

pub fn managed() -> bool {
    KEEPER.get().is_some()
}

pub(crate) static ACK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn notify(action: &str) -> Result<(), &'static str> {
    let Some(keeper) = KEEPER.get() else {
        return Ok(());
    };
    if !matches!(action, "stop" | "restart") {
        return Err("keeper_invalid_action");
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = hrc_platform_tokio::LocalStream::connect(&keeper.socket)
            .await
            .map_err(|_| "keeper_unreachable")?;
        stream
            .write_all(format!("{action} {}\n", keeper.grant).as_bytes())
            .await
            .map_err(|_| "keeper_unreachable")?;
        let mut line = String::new();
        BufReader::new(stream.take(4096))
            .read_line(&mut line)
            .await
            .map_err(|_| "keeper_unreachable")?;
        if !line.ends_with('\n') {
            return Err("keeper_invalid_reply");
        }
        let answer: serde_json::Value =
            serde_json::from_str(&line).map_err(|_| "keeper_invalid_reply")?;
        if answer.get("error").is_some() {
            return Err("keeper_refused");
        }
        if answer["stopped"].as_bool() != Some(action == "stop") {
            return Err("keeper_invalid_reply");
        }
        Ok(())
    })
    .await
    .map_err(|_| "keeper_timeout")?
}
