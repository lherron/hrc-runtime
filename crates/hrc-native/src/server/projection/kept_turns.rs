//! Turns HRC keeps past its window (T-16753): GET /v1/transcript-turns reads
//! one seat's, and POST /v1/transcript-turns loads those pruned before HRC
//! kept them, from the file the lake publishes.
use super::{ApiError, Server, Shared, projection::db};
use anyhow::Result;
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hrc_store::{
    storage_lane,
    transcript_index::{self as index, Load, Turn},
};
use rusqlite::TransactionBehavior;
use serde_json::{Value, json};
use std::collections::HashMap;

const MAX_RECORDS: usize = 500;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
/// Mid-turn prose can reach 256 KB a turn, so a page is bounded by text too.
const PAGE_BYTES: usize = 4 * 1024 * 1024;

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::bad(message, Some(json!({})))
}

/// One instant as ledger times are stored, so they compare as text.
fn instant(query: &HashMap<String, String>, key: &str) -> Result<Option<String>, ApiError> {
    query
        .get(key)
        .map(|raw| {
            db::parse_ms(raw)
                .map(index::stamp)
                .ok_or_else(|| bad(format!("{key} must be an RFC3339 time")))
        })
        .transpose()
}

pub fn page(server: &Server, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    const FIELDS: [&str; 6] = ["scopeRef", "laneRef", "from", "to", "limit", "cursor"];
    if let Some(field) = query.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(bad(format!("unknown field: {field}")));
    }
    let scope = query
        .get("scopeRef")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("scopeRef is required"))?;
    let lane = query
        .get("laneRef")
        .map_or("main", |lane| storage_lane(lane));
    let from = instant(query, "from")?.unwrap_or_default();
    let to = instant(query, "to")?;
    let limit = match query.get("limit") {
        None => DEFAULT_LIMIT,
        Some(raw) => raw
            .parse()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| bad(format!("limit must be 1 to {MAX_LIMIT}")))?,
    };
    let after: Option<(String, i64)> = query
        .get("cursor")
        .map(|raw| {
            URL_SAFE_NO_PAD
                .decode(raw)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .ok_or_else(|| bad("cursor is not one this route returned"))
        })
        .transpose()?;
    let (turns, next) = index::kept_turns(
        &server.read()?.sqlite,
        (scope, lane),
        (&from, to.as_deref()),
        after.as_ref().map(|(at, rowid)| (at.as_str(), *rowid)),
        limit,
        PAGE_BYTES,
    )?;
    let next = next.map(|position| URL_SAFE_NO_PAD.encode(json!(position).to_string()));
    Ok(
        Json(json!({"nodeId":server.federation.node_id(),"turns":turns,"nextCursor":next}))
            .into_response(),
    )
}

/// One line of the lake's file: `transcript_turns` column names, with a null
/// `turn_rowid` or `lane_ref` when the lake has none.
fn parse(value: &Value) -> Result<(Turn, Option<i64>), String> {
    let text = |key: &str| {
        value[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{key} must be a string"))
    };
    let named = |key: &str| {
        text(key)?;
        text(key).and_then(|s| {
            (!s.is_empty())
                .then_some(s)
                .ok_or_else(|| format!("{key} must not be empty"))
        })
    };
    let facet = |key: &str| match &value[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("{key} must be a string or null")),
    };
    let integer = |key: &str| match &value[key] {
        Value::Null => Ok(None),
        n => n
            .as_i64()
            .filter(|n| *n >= 0)
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-negative integer")),
    };
    let count = |key: &str| integer(key)?.ok_or_else(|| format!("{key} is required"));
    let time = |key: &str| {
        text(key).and_then(|s| {
            db::parse_ms(&s)
                .is_some()
                .then_some(s)
                .ok_or_else(|| format!("{key} must be an RFC3339 time"))
        })
    };
    let turn = Turn {
        invocation_id: named("invocation_id")?,
        runtime_id: named("runtime_id")?,
        agent: facet("agent")?,
        project: facet("project")?,
        task: facet("task")?,
        scope_ref: facet("scope_ref")?,
        lane_ref: facet("lane_ref")?.map(|lane| storage_lane(&lane).to_owned()),
        generation: integer("generation")?,
        seq_from: count("seq_from")?,
        seq_to: count("seq_to")?,
        started_at: time("started_at")?,
        completed_at: time("completed_at")?,
        terminal_status: match value["terminal_status"].as_str() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("interrupted") => "interrupted",
            _ => return Err("terminal_status must be completed, failed or interrupted".into()),
        },
        message_count: count("message_count")?,
        truncated: match &value["truncated"] {
            Value::Bool(cut) => *cut,
            n if n.as_i64() == Some(0) => false,
            n if n.as_i64() == Some(1) => true,
            _ => return Err("truncated must be 0, 1 or a boolean".into()),
        },
        user_text: text("user_text")?,
        final_text: text("final_text")?,
        mid_text: text("mid_text")?,
    };
    if turn.seq_from > turn.seq_to {
        return Err("seq_from is after seq_to".into());
    }
    let rowid = integer("turn_rowid")?;
    if rowid == Some(0) {
        return Err("turn_rowid must be positive".into());
    }
    Ok((turn, rowid))
}

fn outcome(load: Load) -> Value {
    match load {
        Load::Loaded(rowid) => json!({"outcome":"loaded","turnRowid":rowid}),
        Load::AlreadyThere(rowid) => json!({"outcome":"already_there","turnRowid":rowid}),
        Load::RowIdTaken(invocation, seq_to) => {
            json!({"outcome":"row_id_taken","reason":format!("held by {invocation} seq {seq_to}")})
        }
        Load::InvocationPresent => {
            json!({"outcome":"invocation_present","reason":"HRC still has this invocation's events"})
        }
        Load::OverLimit => json!({"outcome":"over_limit","reason":"64K characters or more"}),
    }
}

/// One request is one transaction. A dry run reads only.
fn run(server: &Server, records: &[Value], write: bool) -> Result<Vec<Value>, ApiError> {
    let apply = |conn: &rusqlite::Connection| -> Result<Vec<Value>> {
        records
            .iter()
            .map(|record| {
                let mut result = match parse(record) {
                    Err(reason) => json!({"outcome":"invalid","reason":reason}),
                    Ok((turn, rowid)) => outcome(index::load(conn, &turn, rowid, write)?),
                };
                result["invocationId"] = record["invocation_id"].clone();
                result["seqTo"] = record["seq_to"].clone();
                Ok(result)
            })
            .collect()
    };
    if !write {
        return Ok(apply(&server.read()?.sqlite)?);
    }
    let Some(_owner) = server.owner_writes.enter() else {
        return Err(anyhow::anyhow!("HRC is shutting down").into());
    };
    Ok(server.write(|db| -> Result<_> {
        let tx = db
            .sqlite
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let results = apply(&tx)?;
        tx.commit()?;
        Ok(results)
    })?)
}

pub async fn load(server: &Shared, body: Value) -> Result<Response, ApiError> {
    let write = match &body["yes"] {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        _ => return Err(bad("yes must be a boolean")),
    };
    if !body["records"]
        .as_array()
        .is_some_and(|r| (1..=MAX_RECORDS).contains(&r.len()))
    {
        return Err(bad(format!("records must hold 1 to {MAX_RECORDS} objects")));
    }
    let worker = server.clone();
    let results = tokio::task::spawn_blocking(move || {
        run(
            &worker,
            body["records"].as_array().map_or(&[][..], Vec::as_slice),
            write,
        )
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(Json(json!({"dryRun":!write,"results":results})).into_response())
}
