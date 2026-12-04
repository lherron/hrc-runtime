//! Request checkpoints from the owner writer without doing checkpoint I/O
//! in SQLite's commit callback or taking the store write lock.
use super::{Shared, stderr_json};
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use hrc_store::Store;
use rusqlite::hooks::Wal;
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Notify, task::spawn_blocking};

const PACE: Duration = Duration::from_secs(1);

pub(super) struct State {
    store: Mutex<Store>,
    wake: Arc<Notify>,
}

impl State {
    pub(super) fn install(writer: &mut Store, path: &Path) -> Result<Self> {
        let store = Store::open(path).context("open owner checkpoint connection")?;
        let threshold: i32 = writer
            .sqlite
            .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))?;
        let wake = Arc::new(Notify::new());
        let request = Arc::clone(&wake);
        // Installing a WAL hook replaces SQLite's built-in auto-checkpoint
        // hook. Notify coalesces requests and never waits for the checkpoint.
        writer.sqlite.wal_hook(Some(move |wal: &mut Wal, frames| {
            if wal.name() == c"main" && frames >= threshold {
                request.notify_one();
            }
            Ok(())
        }))?;
        // A previous owner may have left frames at startup.
        wake.notify_one();
        Ok(Self {
            store: Mutex::new(store),
            wake,
        })
    }
}

/// Returns whether the checkpoint left frames to retry, or None on shutdown.
async fn attempt(server: &Shared, deadline: Option<DateTime<Local>>) -> Result<Option<bool>> {
    let server = server.clone();
    spawn_blocking(move || {
        let state = server.checkpoint.as_ref().context("no owner checkpoint")?;
        let store = state.store.lock().unwrap();
        // The guard stays inside this closure even if the awaiting caller
        // times out. A queued attempt can acquire no guard after drain closes.
        let Some(_write) = server.owner_writes.enter() else {
            return Ok(None);
        };
        anyhow::ensure!(
            deadline.is_none_or(|until| Local::now() < until),
            "deadline"
        );
        let started = Instant::now();
        let (busy, frames, checkpointed): (bool, i64, i64) =
            store
                .sqlite
                .query_row("PRAGMA main.wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        stderr_json(
            "info",
            "sqlite",
            "sqlite.wal_checkpoint",
            json!({
                "trigger": if deadline.is_some() { "nightly" } else { "automatic" },
                "busy": busy,
                "frames": frames,
                "checkpointedFrames": checkpointed,
                "durationMs": started.elapsed().as_secs_f64() * 1000.0,
            }),
        );
        Ok(Some(busy || checkpointed < frames))
    })
    .await?
}

pub(super) fn start(server: &Shared) {
    let wake = Arc::clone(&server.checkpoint.as_ref().unwrap().wake);
    let server = Arc::downgrade(server);
    tokio::spawn(async move {
        let mut retry = false;
        loop {
            if !retry {
                wake.notified().await;
            }
            let Some(owner) = server.upgrade() else {
                return;
            };
            retry = match attempt(&owner, None).await {
                Ok(Some(pending)) => pending,
                Ok(None) => return,
                Err(error) => {
                    stderr_json(
                        "warn",
                        "sqlite",
                        "sqlite.wal_checkpoint_failed",
                        json!({"error":error.to_string()}),
                    );
                    true
                }
            };
            drop(owner);
            tokio::time::sleep(PACE).await;
        }
    });
}

pub(super) async fn nightly(server: &Shared, deadline: DateTime<Local>) -> Result<()> {
    let left = (deadline - Local::now()).to_std().context("deadline")?;
    tokio::time::timeout(left, attempt(server, Some(deadline)))
        .await
        .context("deadline")??
        .context("shutdown")?;
    Ok(())
}
