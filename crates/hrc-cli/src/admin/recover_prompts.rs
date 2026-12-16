//! `admin recover-prompts` (T-16741): hand the daemon user messages its broker
//! never reported. Previews unless `--yes`.
use crate::{Error, Result, client::Daemon, parse::Parsed};
use hrc_common::js::js_json;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// Small requests keep the daemon's answer, and its store, close at hand.
const BATCH: usize = 100;

pub(super) fn command(args: &Parsed<'_>) -> Result<()> {
    let file = args
        .value("file")
        .ok_or_else(|| Error::usage("--file is required"))?;
    let text = std::fs::read_to_string(file)
        .map_err(|e| Error::usage(format!("cannot read {file}: {e}")))?;
    let mut records = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line)
            .map_err(|e| Error::usage(format!("{file}:{}: not JSON: {e}", i + 1)))?;
        records.push(record);
    }
    let yes = args.flag("yes");
    let client = Daemon::connect()?;
    let mut results = Vec::new();
    for batch in records.chunks(BATCH) {
        let answer = client.post_bounded(
            "/v1/recovered-prompts",
            json!({"records":batch,"yes":yes}),
            Duration::from_secs(120),
        )?;
        results.extend(answer["results"].as_array().cloned().unwrap_or_default());
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for result in &results {
        *counts
            .entry(result["outcome"].as_str().unwrap_or("unknown"))
            .or_default() += 1;
    }
    if args.flag("json") {
        let report =
            json!({"dryRun":!yes,"records":records.len(),"counts":counts,"results":results});
        crate::cli_print!("{}\n", js_json(&report));
        return Ok(());
    }
    for result in &results {
        let field = |key: &str| result[key].as_str().unwrap_or("-");
        crate::cli_println!(
            "{}  {}  {}",
            field("rowUuid"),
            field("outcome"),
            result["reason"]
                .as_str()
                .unwrap_or_else(|| field("scopeRef"))
        );
    }
    crate::cli_println!(
        "recover-prompts{}: {} record(s) {}",
        if yes { "" } else { " (dry-run)" },
        records.len(),
        counts
            .iter()
            .map(|(outcome, n)| format!("{outcome}={n}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}
