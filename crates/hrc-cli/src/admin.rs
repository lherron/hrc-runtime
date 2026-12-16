//! N5b admin commands (T-11821). Each handler matches its Bun command.
use crate::{Error, Result, parse::Parsed};
use serde_json::{Value, json};
use std::path::PathBuf;

mod broker_verify;
mod events_drain;
mod load_turns;
mod metrics_report;
mod recover_prompts;
mod run_repair;
mod worktrees;

/// Commands this module owns; `None` leaves the path to the shared dispatcher.
pub(crate) fn dispatch(path: &str, args: &Parsed<'_>) -> Option<Result<()>> {
    Some(match path {
        "admin participants release" => release_participant(args),
        "admin metrics report" => metrics_report::report(args),
        "admin metrics routes" => metrics_report::routes(args),
        "admin runs sweep-zombies" => run_repair::command("sweep-zombies"),
        "admin runs reconcile-active" => run_repair::command("reconcile-active"),
        "admin broker-verify candidates" => broker_verify::candidates(args),
        "admin events drain" => events_drain::command(args),
        "admin load-turns" => load_turns::command(args),
        "admin recover-prompts" => recover_prompts::command(args),
        "admin worktrees audit" => worktrees::command(args, true),
        "admin worktrees prune" => worktrees::command(args, false),
        _ => return None,
    })
}

fn release_participant(args: &Parsed<'_>) -> Result<()> {
    let scope = args
        .value("scope")
        .ok_or_else(|| Error::usage("--scope is required"))?;
    let reason = args
        .value("reason")
        .ok_or_else(|| Error::usage("--reason is required"))?;
    let mut body = json!({"scopeRef":scope,"reason":reason});
    if let Some(lane) = args.value("lane") {
        body["laneRef"] = lane.into();
    }
    let client = crate::client::Daemon::connect()?;
    let status = client.get("/v1/status", &[])?;
    let runtime = status["runtimeRoot"].as_str().unwrap_or_default();
    let released = client.post_headers(
        "/v1/participants/release",
        body,
        &crate::restartme::lifecycle_headers(runtime),
        None,
    )?;
    crate::cli_println!("{released}");
    Ok(())
}

fn env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| crate::js::trim(&v).to_owned())
        .filter(|v| !v.is_empty())
}

/// hrc-core `resolveStateRoot`.
fn state_root() -> PathBuf {
    if let Some(root) = env("HRC_STATE_DIR") {
        return root.into();
    }
    if let Some(home) = env(hrc_common::home_key()) {
        return PathBuf::from(home).join("praesidium/var/state/hrc");
    }
    if let Some(root) = env("XDG_STATE_HOME") {
        return PathBuf::from(root).join("hrc");
    }
    #[cfg(windows)]
    return std::env::temp_dir().join("hrc-state");
    #[cfg(unix)]
    PathBuf::from(env("TMPDIR").unwrap_or_else(|| "/tmp".into()))
        .join(format!("hrc-state-{}", hrc_platform::uid()))
}

/// hrc-core `resolveDatabasePath`.
fn database_path() -> PathBuf {
    state_root().join("state.sqlite")
}

/// An `HrcBadRequestError(MALFORMED_REQUEST, ...)` thrown inside the CLI
/// process: rendered by the domain-error path, usage exit.
fn malformed(message: &str, detail: Value) -> Error {
    Error {
        domain: Some(
            json!({"code":"malformed_request","message":message,"detail":detail,"usage":true}),
        ),
        ..Error::usage(message)
    }
}

/// JavaScript truthiness of a JSON member (`undefined` when absent).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0. && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// The deepest cause of a store-open failure, worded as SQLite itself reports
/// it ("unable to open database file", "file is not a database").
macro_rules! store_error {
    () => {
        |error| crate::Error::failure(super::sqlite_message(&error.root_cause().to_string()))
    };
}
use store_error;
fn sqlite_message(text: &str) -> String {
    text.strip_prefix("Error code ")
        .and_then(|rest| rest.split_once(": "))
        .map_or(text, |(_, message)| message)
        .to_owned()
}
