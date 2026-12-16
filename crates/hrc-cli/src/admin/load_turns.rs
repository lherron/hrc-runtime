//! `admin load-turns` (T-16753): hand the daemon the turns it pruned before it
//! kept them, from the file the lake publishes. Previews unless `--yes`.
use crate::{Error, Result, client::Daemon, parse::Parsed};
use hrc_common::js::js_json;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    time::Duration,
};

/// One request is one write transaction, so both bounds keep it short. A file
/// runs to hundreds of megabytes and is never held whole.
const BATCH_RECORDS: usize = 100;
const BATCH_BYTES: usize = 1024 * 1024;

struct Loader {
    client: Daemon,
    yes: bool,
    batch: Vec<Value>,
    bytes: usize,
    counts: BTreeMap<String, usize>,
    /// Every record that was neither loaded nor already there.
    refused: Vec<Value>,
}

impl Loader {
    fn send(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.bytes = 0;
        let answer = self.client.post_bounded(
            "/v1/transcript-turns",
            json!({"records":std::mem::take(&mut self.batch),"yes":self.yes}),
            Duration::from_secs(120),
        )?;
        for result in answer["results"].as_array().into_iter().flatten() {
            let outcome = result["outcome"].as_str().unwrap_or("unknown");
            *self.counts.entry(outcome.to_owned()).or_default() += 1;
            if !["loaded", "already_there"].contains(&outcome) {
                self.refused.push(result.clone());
            }
        }
        Ok(())
    }
}

pub(super) fn command(args: &Parsed<'_>) -> Result<()> {
    let file = args
        .value("file")
        .ok_or_else(|| Error::usage("--file is required"))?;
    let unreadable = |e: std::io::Error| Error::usage(format!("cannot read {file}: {e}"));
    let mut loader = Loader {
        client: Daemon::connect()?,
        yes: args.flag("yes"),
        batch: Vec::new(),
        bytes: 0,
        counts: BTreeMap::new(),
        refused: Vec::new(),
    };
    let mut records = 0;
    // Turns that bring their row id go first, so an assigned one can't take it.
    for with_id in [true, false] {
        let lines = BufReader::new(std::fs::File::open(file).map_err(unreadable)?).lines();
        for (i, line) in lines.enumerate() {
            let line = line.map_err(unreadable)?;
            if line.trim().is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(&line)
                .map_err(|e| Error::usage(format!("{file}:{}: not JSON: {e}", i + 1)))?;
            if record["turn_rowid"].is_null() == with_id {
                continue;
            }
            records += 1;
            loader.batch.push(record);
            loader.bytes += line.len();
            if loader.batch.len() >= BATCH_RECORDS || loader.bytes >= BATCH_BYTES {
                loader.send()?;
            }
        }
        loader.send()?;
    }
    let Loader {
        yes,
        counts,
        refused,
        ..
    } = loader;
    if args.flag("json") {
        let report = json!({"dryRun":!yes,"records":records,"counts":counts,"refused":refused});
        crate::cli_print!("{}\n", js_json(&report));
        return Ok(());
    }
    for result in &refused {
        crate::cli_println!(
            "{} seq {}  {}  {}",
            result["invocationId"].as_str().unwrap_or("-"),
            result["seqTo"],
            result["outcome"].as_str().unwrap_or("-"),
            result["reason"].as_str().unwrap_or("-")
        );
    }
    crate::cli_println!(
        "load-turns{}: {records} record(s) {}",
        if yes { "" } else { " (dry-run)" },
        counts
            .iter()
            .map(|(outcome, n)| format!("{outcome}={n}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}
