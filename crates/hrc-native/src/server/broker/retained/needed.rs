//! `GET /v1/broker-releases`: the ASP releases HRC still needs on this node,
//! with why. ASP deletes installed releases it does not find here (T-15402),
//! so this never answers in part: a row it cannot read refuses the request.
//!
//! A release is needed by a runtime that is not over (`running`), one still
//! inside the revivable bound (`revivable`), one whose evidence is held (the
//! latest outcome, or `not_attempted`), and a launch not yet finished
//! (`prepared`). It cannot name a launch that has compiled but recorded
//! nothing yet, or a participant whose broker reported no release: the caller
//! keeps its active, rollback and newest releases and any that is running.
use super::*;
use std::collections::BTreeMap;

pub const ROUTE: &str = "/v1/broker-releases";

type Needs = BTreeMap<String, BTreeMap<String, i64>>;

/// The release a stored record names; `None` when it names none at all.
fn named(record: &Value, owner: &str) -> Result<Option<String>> {
    match record.get("executionRelease") {
        None | Some(Value::Null) => Ok(None),
        Some(release) => match release["releaseId"].as_str() {
            Some(id) if !id.is_empty() => Ok(Some(id.into())),
            _ => anyhow::bail!("{owner} has an execution release with no releaseId"),
        },
    }
}

fn runtime_need(db: &Connection, id: &str, now: i64) -> Result<Option<(String, String)>> {
    let Some(r) = row(db, id)? else {
        return Ok(None);
    };
    if r.rt
        .state
        .as_ref()
        .is_some_and(|s| !s.is_null() && !s.is_object())
    {
        anyhow::bail!("runtime {id} has unreadable state");
    }
    let Some(release) = named(&r.state, id)? else {
        return Ok(None);
    };
    let reason = if r.eligible(now) {
        hold(db, &r, now)?.reason
    } else if revivable(&r.status) {
        Some("revivable".into())
    } else {
        Some("running".into())
    };
    Ok(reason.map(|reason| (release, reason)))
}

/// Launches between preparation and their recorded outcome. One whose runtime is
/// over never finishes, whatever its operation still says.
fn prepared(db: &Connection, now: i64) -> Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT operation_id, runtime_id, preparation_json FROM runtime_operations \
         WHERE status NOT IN ('completed','failed') AND preparation_json IS NOT NULL",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut releases = Vec::new();
    for (operation, runtime, raw) in rows {
        if row(db, &runtime)?.is_some_and(|r| r.eligible(now)) {
            continue;
        }
        let record: Value = serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!("operation {operation} has unreadable preparation: {e}")
        })?;
        releases.extend(named(&record, &operation)?);
    }
    Ok(releases)
}

/// On a reader that never takes the store lock, yielding like the startup pass.
pub async fn read(server: &Shared) -> Result<Value> {
    let now = now_ms();
    let reader = server.open_reader()?;
    let mut needs = Needs::new();
    let mut need = |release: String, reason: String| {
        *needs.entry(release).or_default().entry(reason).or_default() += 1;
    };
    // Launches first: one that finishes during the walk is then seen as a runtime.
    for release in prepared(&reader.sqlite, now)? {
        need(release, "prepared".into());
    }
    let mut slice = std::time::Instant::now();
    for id in runtime_ids(&reader.sqlite)? {
        if let Some((release, reason)) = runtime_need(&reader.sqlite, &id, now)? {
            need(release, reason);
        }
        if slice.elapsed() >= RUNTIME_SLICE {
            tokio::task::yield_now().await;
            slice = std::time::Instant::now();
        }
    }
    let releases = needs
        .into_iter()
        .map(|(id, reasons)| json!({"releaseId":id,"reasons":reasons}))
        .collect::<Vec<_>>();
    Ok(
        json!({"nodeId":server.federation.node_id(),"observedAt":hrc_store::timestamp(),"releases":releases}),
    )
}
