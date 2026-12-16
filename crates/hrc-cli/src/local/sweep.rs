//! `runtime sweep` and `runtime prune` (handlers-runtime-sweep.ts). Both
//! handlers rescan Bun's legacy argv, so flags hidden in option values count.
use super::{has_flag, js_json, js_keys, legacy_argv, pad_end, parse_flag, truthy};
use crate::{Error, Result, client::Daemon, js::member, parse::Parsed};
use serde_json::{Map, Value, json};
use std::time::Duration;

// Match the daemon's default maintenance budget, with a minute for its reply.
const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(26 * 60);

struct Gate {
    dry_run_flag: bool,
    yes: bool,
    json: bool,
    dry_run: bool,
}

fn mutation_gate(args: &[String], noun: &str) -> Result<Gate> {
    let dry_run_flag = has_flag(args, "--dry-run");
    let yes = has_flag(args, "--yes");
    let json = has_flag(args, "--json");
    let tty = super::stdout_is_tty();
    if !dry_run_flag && !yes && !tty {
        return Err(Error::usage(format!(
            "{noun} requires --yes to mutate when stdout is not a TTY"
        )));
    }
    Ok(Gate {
        dry_run_flag,
        yes,
        json,
        dry_run: dry_run_flag || (!yes && tty),
    })
}

fn parse_transport(args: &[String]) -> Result<Option<String>> {
    let transport = parse_flag(args, "--transport")?;
    if let Some(t) = &transport
        && !["tmux", "headless", "sdk", "hrcpty"].contains(&t.as_str())
    {
        return Err(Error::usage(
            "--transport must be one of: tmux, headless, sdk, hrcpty",
        ));
    }
    Ok(transport)
}

fn split_csv(value: &str) -> Value {
    value
        .split(',')
        .map(crate::js::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .into()
}

fn ndjson_rows(result: &Value) -> String {
    let mut out = String::new();
    for row in result["results"].as_array().into_iter().flatten() {
        out.push_str(&js_json(row));
        out.push('\n');
    }
    out
}

fn summary_line(result: &Value) -> String {
    result
        .get("summary")
        .map_or_else(|| "undefined".into(), js_json)
}

pub(super) fn sweep(args: &Parsed<'_>) -> Result<()> {
    let argv = legacy_argv(
        &[],
        args,
        &["transport", "status", "scope", "older-than"],
        &["dry-run", "yes", "json", "drop-continuation"],
    );
    let transport = parse_transport(&argv)?;
    let gate = mutation_gate(&argv, "runtime sweep")?;
    if transport.as_deref() == Some("tmux") && !gate.yes && !gate.dry_run_flag {
        return Err(Error::usage(
            "runtime sweep --transport tmux requires --yes",
        ));
    }
    let status = parse_flag(&argv, "--status")?;
    let scope = parse_flag(&argv, "--scope")?;
    let mut request = Map::new();
    if let Some(t) = transport.filter(|t| !t.is_empty()) {
        request.insert("transport".into(), t.into());
    }
    request.insert(
        "olderThan".into(),
        parse_flag(&argv, "--older-than")?
            .unwrap_or_else(|| "24h".into())
            .into(),
    );
    if let Some(s) = status.filter(|s| !s.is_empty()) {
        request.insert("status".into(), split_csv(&s));
    }
    if let Some(s) = scope.filter(|s| !s.is_empty()) {
        request.insert("scope".into(), s.into());
    }
    if has_flag(&argv, "--drop-continuation") {
        request.insert("dropContinuation".into(), true.into());
    }
    request.insert("dryRun".into(), gate.dry_run.into());
    if gate.yes {
        request.insert("yes".into(), true.into());
    }
    let result = Daemon::connect()?.post_bounded(
        "/v1/runtimes/sweep",
        Value::Object(request),
        MAINTENANCE_TIMEOUT,
    )?;
    if gate.json {
        crate::cli_print!("{}{}\n", ndjson_rows(&result), summary_line(&result));
        return Ok(());
    }
    let mut out = format!(
        "runtime sweep{}\n",
        if gate.dry_run { " (dry-run)" } else { "" }
    );
    for row in result["results"].as_array().into_iter().flatten() {
        let suffix = if truthy(row.get("errorMessage")) {
            format!(" {}", member(row, "errorMessage"))
        } else if truthy(row.get("reason")) {
            format!(" {}", member(row, "reason"))
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {} {} {} dropContinuation={}{suffix}\n",
            pad_end(&member(row, "status"), 10),
            member(row, "runtimeId"),
            member(row, "transport"),
            member(row, "droppedContinuation"),
        ));
    }
    let s = &result["summary"];
    out.push_str(&format!(
        "summary matched={} stale={} terminated={} skipped={} errors={}\n",
        member(s, "matched"),
        member(s, "stale"),
        member(s, "terminated"),
        member(s, "skipped"),
        member(s, "errors")
    ));
    crate::cli_print!("{out}");
    Ok(())
}

/// `runtime prune --dispose-retained-evidence`: record an operator's
/// disposition of one runtime's held evidence. It deletes nothing (T-16753).
pub(super) fn prune(args: &Parsed<'_>) -> Result<()> {
    if !args.flag("dispose-retained-evidence") {
        return Err(Error::usage(
            "runtime prune only records --dispose-retained-evidence; runtimes are deleted by `hrc runtime prune-window`",
        ));
    }
    let given = |name: &str| {
        args.value(name)
            .map(crate::js::trim)
            .filter(|v| !v.is_empty())
    };
    let reason = given("reason")
        .ok_or_else(|| Error::usage("--dispose-retained-evidence requires --reason <text>"))?;
    let id = given("runtime-id")
        .ok_or_else(|| Error::usage("--dispose-retained-evidence requires --runtime-id <id>"))?;
    let dry_run = args.flag("dry-run") || !args.flag("yes");
    let result = Daemon::connect()?.post_bounded(
        "/v1/runtimes/prune",
        json!({"runtimeIds":[id],"disposeRetainedEvidence":true,"reason":reason,"dryRun":dry_run,"yes":!dry_run}),
        MAINTENANCE_TIMEOUT,
    )?;
    if args.flag("json") {
        crate::cli_print!("{}{}\n", ndjson_rows(&result), summary_line(&result));
        return Ok(());
    }
    let mut out = format!("runtime prune{}\n", if dry_run { " (dry-run)" } else { "" });
    for row in result["results"].as_array().into_iter().flatten() {
        let detail = row["errorMessage"]
            .as_str()
            .or(row["reason"].as_str())
            .unwrap_or_default();
        out.push_str(&format!(
            "  {} {} {} {detail}\n",
            pad_end(&member(row, "status"), 8),
            member(row, "runtimeId"),
            member(row, "transport"),
        ));
    }
    let s = &result["summary"];
    out.push_str(&format!(
        "summary matched={} disposed={} skipped={} errors={}\n",
        member(s, "matched"),
        member(s, "disposed"),
        member(s, "skipped"),
        member(s, "errors")
    ));
    crate::cli_print!("{out}");
    Ok(())
}

/// `runtime prune-window` (T-12855): the daemon's mark-gated prune on demand.
/// It previews unless `--yes` is given without `--dry-run`.
pub(super) fn prune_window(args: &Parsed<'_>) -> Result<()> {
    let mut request = Map::new();
    request.insert("markGated".into(), true.into());
    let dry_run = args.flag("dry-run") || !args.flag("yes");
    request.insert("dryRun".into(), dry_run.into());
    if args.flag("yes") {
        request.insert("yes".into(), true.into());
    }
    if let Some(window) = args.value("window") {
        request.insert("window".into(), window.into());
    }
    let mut minutes = 25.;
    if let Some(raw) = args.value("max-minutes") {
        minutes = raw
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.)
            .ok_or_else(|| Error::usage("--max-minutes must be a positive number"))?;
        request.insert("maxMinutes".into(), minutes.into());
    }
    let timeout = Duration::try_from_secs_f64((minutes + 1.) * 60.)
        .map_err(|_| Error::usage("--max-minutes is too large"))?;
    let result =
        Daemon::connect()?.post_bounded("/v1/runtimes/prune", Value::Object(request), timeout)?;
    if args.flag("json") {
        crate::cli_print!("{}\n", js_json(&result));
        return Ok(());
    }
    let mut out = format!(
        "runtime prune-window{}: {}\n",
        if dry_run { " (dry-run)" } else { "" },
        member(&result, "stopReason")
    );
    let mark = &result["mark"];
    if mark.is_object() {
        out.push_str(&format!(
            "  mark reconciledAt={} incarnation={} anchors hrc_events={} broker_invocation_events={}\n",
            member(mark, "reconciledAt"),
            member(mark, "incarnation"),
            member(&mark["anchors"], "hrc_events"),
            member(&mark["anchors"], "broker_invocation_events"),
        ));
    }
    if let Some(detail) = result.get("detail") {
        out.push_str(&format!("  detail {}\n", js_json(detail)));
    }
    out.push_str(&format!(
        "  eligible={} deleted={} turnsKept={} remaining={} batches={} maxWriteHoldMs={} elapsedMs={}\n",
        member(&result, "eligible"),
        member(&result, "deleted"),
        member(&result, "turnsKept"),
        member(&result, "remaining"),
        member(&result, "batches"),
        member(&result, "maxWriteHoldMs"),
        member(&result, "elapsedMs"),
    ));
    for (label, key) in [
        ("skipped", "skipped"),
        ("deleted rows", "rowsDeleted"),
        ("would delete rows", "wouldDelete"),
    ] {
        if let Some(map) = result[key].as_object().filter(|m| !m.is_empty()) {
            out.push_str(&format!("  {label}\n"));
            for k in js_keys(map) {
                out.push_str(&format!(
                    "    {} {}\n",
                    pad_end(k, 32),
                    crate::js::display(&map[k])
                ));
            }
        }
    }
    crate::cli_print!("{out}");
    Ok(())
}
