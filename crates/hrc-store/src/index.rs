//! The current-generation session index is maintained by SQL triggers.
//! Native readers query it with the same filtering and keyset traversal.
use super::{Store, canonical_lane, fields};
use anyhow::Result;
use rusqlite::{params_from_iter, types::Value as SqlValue};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(crate) fn session_recency() -> &'static str {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "(MAX(COALESCE((SELECT si.last_activity_at FROM session_index si WHERE si.host_session_id=s.host_session_id),''),COALESCE((SELECT MAX(COALESCE(r.last_activity_at,r.created_at)) FROM runtimes r WHERE r.host_session_id=s.host_session_id),''),s.created_at) >= ? OR EXISTS (SELECT 1 FROM runtimes r2 WHERE r2.host_session_id=s.host_session_id AND (r2.active_run_id IS NOT NULL OR r2.status NOT IN ({}))))",
            crate::status::unavailable_sql()
        )
    });
    SQL.as_str()
}

/// `session_recency()` for a whole projection, as a union of indexed lookups
/// (migration 0131) instead of correlated subqueries over every session
/// (T-12413: 99 x 650 ms). MAX(a,b,c) >= t holds exactly when one argument
/// does, so the arms are: created, indexed activity, any runtime activity,
/// an active run, an available runtime. `active_run_id >= ''` is
/// `IS NOT NULL` for this TEXT column, in a form the planner indexes. Binds
/// one named `:since` (the cutoff) at the next positional index. SQLite 3.54
/// merges UNION arms in host-session order and otherwise scans these tables;
/// pin the selective indexes so work remains bounded by the activity window.
pub(crate) fn recent_sessions() -> &'static str {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "s.host_session_id IN (\
             SELECT host_session_id FROM sessions INDEXED BY idx_sessions_created_at WHERE created_at >= :since \
             UNION SELECT host_session_id FROM session_index INDEXED BY idx_session_index_page WHERE last_activity_at >= :since \
             UNION SELECT host_session_id FROM runtimes INDEXED BY idx_runtimes_session_activity WHERE COALESCE(last_activity_at,created_at) >= :since \
             UNION SELECT host_session_id FROM runtimes INDEXED BY idx_runtimes_active_run_id WHERE active_run_id >= '' \
             UNION SELECT host_session_id FROM runtimes WHERE {})",
            crate::status::available_sql()
        )
    });
    SQL.as_str()
}

/// A seat's name as people see it, `agent@project:task/role~lane`, without
/// the lane when it is main: `format_scope_handle` and a session handle, in SQL.
const SEAT_NAME: &str = "(replace(replace(replace(substr(scope_ref,7),':project:','@'),':task:',':'),':role:','/')||CASE WHEN lane_ref IN ('main','lane:main') THEN '' ELSE '~'||replace(lane_ref,'lane:','') END)";

fn filters(input: &HashMap<String, String>, excluded: &str) -> (String, Vec<SqlValue>) {
    let mut predicates = vec!["scope_ref NOT LIKE 'app:%'".to_owned()];
    let mut values = Vec::new();
    // Every word of `q` appears somewhere in the name, in any order and case.
    // A word that starts a scopeRef is matched against the scopeRef: hrc-ios
    // looks seats up that way.
    for word in input
        .get("q")
        .into_iter()
        .flat_map(|q| q.split_whitespace())
    {
        let field = if word.starts_with("agent:") {
            "scope_ref"
        } else {
            SEAT_NAME
        };
        predicates.push(format!("{field} LIKE ? ESCAPE '\\'"));
        values.push(SqlValue::Text(format!(
            "%{}%",
            word.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        )));
    }
    for (field, column) in [
        ("agentId", "agent_id"),
        ("projectId", "project_id"),
        ("laneRef", "lane_ref"),
        ("effectiveStatus", "effective_status"),
        ("executionMode", "execution_mode"),
    ] {
        if field != excluded
            && let Some(value) = input.get(field)
        {
            predicates.push(format!("{column} = ?"));
            values.push(SqlValue::Text(value.clone()));
        }
    }
    (format!("WHERE {}", predicates.join(" AND ")), values)
}
/// `/v1/sessions?latestGeneration=true`: only each seat's newest generation.
pub fn retain_latest_generation(sessions: &mut Vec<Value>) -> Result<()> {
    let generation = |s: &Value| {
        s["generation"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("session row lacks an integer generation"))
    };
    let seat = |s: &Value| (s["scopeRef"].to_string(), s["laneRef"].to_string());
    let mut latest = HashMap::<(String, String), i64>::new();
    for s in sessions.iter() {
        let g = generation(s)?;
        latest
            .entry(seat(s))
            .and_modify(|v| *v = (*v).max(g))
            .or_insert(g);
    }
    sessions.retain(|s| generation(s).is_ok_and(|g| latest[&seat(s)] == g));
    Ok(())
}

pub struct AnnotationProjectionScope {
    pub scope_ref: String,
    pub non_archived_host_session_id: Option<String>,
    pub has_archived_lane: bool,
}

impl Store {
    /// Summarize the same ordered latest rows as the recent session list.
    /// Archived lanes still count when another projected lane is active.
    pub fn annotation_projection_scopes(
        &self,
        since: &str,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<AnnotationProjectionScope>> {
        let mut stmt = self.sqlite.prepare_cached(&format!(
            "WITH projected AS (
                SELECT s.scope_ref, s.host_session_id, s.status, s.generation, s.lane_ref,
                       CASE WHEN s.lane_ref IN ('main', 'lane:main') THEN 'main'
                            WHEN substr(s.lane_ref, 1, 5) = 'lane:' THEN s.lane_ref
                            ELSE 'lane:' || s.lane_ref END AS lane
                FROM sessions s WHERE s.scope_ref > ?1 AND {}
             ), latest AS (
                SELECT *, MAX(generation) OVER (PARTITION BY scope_ref, lane) AS latest
                FROM projected
             ), membership AS (
                SELECT scope_ref, CASE WHEN status <> 'archived' THEN host_session_id END AS host,
                       MAX(status = 'archived') OVER (PARTITION BY scope_ref) AS archived,
                       ROW_NUMBER() OVER (
                         PARTITION BY scope_ref
                         ORDER BY status = 'archived', lane_ref DESC, generation DESC, host_session_id DESC
                       ) AS preferred
                FROM latest WHERE generation = latest
             )
             SELECT scope_ref, host, archived FROM membership
             WHERE preferred = 1 AND (?4 OR host IS NOT NULL)
             ORDER BY scope_ref LIMIT ?3",
            recent_sessions()
        ))?;
        Ok(stmt
            .query_map(
                rusqlite::params![after, since, limit as i64, include_archived],
                |row| {
                    Ok(AnnotationProjectionScope {
                        scope_ref: row.get(0)?,
                        non_archived_host_session_id: row.get(1)?,
                        has_archived_lane: row.get(2)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// A `/v1/sessions` row's identity and title. Bun's scoped list maps
    /// through the store repository (identity last); the unscoped projection
    /// maps through mapSessionRow(row, db).
    pub fn annotate_session(&self, s: &mut Value, scoped: bool) -> Result<()> {
        let (Some(scope), Some(lane)) = (s["scopeRef"].as_str(), s["laneRef"].as_str()) else {
            anyhow::bail!("session row lacks scopeRef or laneRef");
        };
        let (scope, lane) = (scope.to_owned(), super::storage_lane(lane).to_owned());
        let identity = self.optional_identity(&scope, &lane)?;
        let metadata = self.metadata(&scope, &lane)?;
        if let Some(identity) = identity {
            if scoped {
                s["identity"] = identity;
            } else {
                *s = super::with_session_identity(s.take(), identity);
            }
        }
        if let Some(title) = metadata["metadata"].get("title").filter(|v| v.is_string()) {
            s["title"] = title.clone();
        }
        Ok(())
    }

    pub fn annotate_sessions(&self, rows: &mut [Value], scoped: bool) -> Result<()> {
        for row in rows {
            self.annotate_session(row, scoped)?;
        }
        Ok(())
    }

    /// Bun's bounded session projection. Scope reads retain all history;
    /// callers pass no cutoff for those and for explicit all=true reads.
    pub fn sessions_for_projection(
        &self,
        scope: Option<&str>,
        lane: Option<&str>,
        since: Option<&str>,
    ) -> Result<Vec<Value>> {
        let mut predicates = Vec::new();
        let mut values = Vec::<SqlValue>::new();
        if let Some(scope) = scope {
            predicates.push("s.scope_ref = ?");
            values.push(scope.to_owned().into());
        }
        if let Some(lane) = lane {
            predicates.push("s.lane_ref = ?");
            values.push(lane.to_owned().into());
        }
        if scope.is_none()
            && let Some(since) = since
        {
            // Activity clocks exclude sessions.updated_at: housekeeping writes
            // must not bring cold sessions back into the projection.
            predicates.push(recent_sessions());
            values.push(since.to_owned().into());
        }
        let mut stmt = self.session_projection(
            "s.*",
            "sessions s",
            &predicates,
            "s.scope_ref,s.lane_ref,s.generation ASC",
        )?;
        Ok(stmt
            .query_map(params_from_iter(values), super::session_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Capture projection membership once, using the same window as an unscoped
    /// list or checking recency only for hits from the exact seat index.
    pub fn session_projection_ids(
        &self,
        seats: Option<&[(String, String)]>,
        since: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut predicates = Vec::new();
        let mut values = Vec::<SqlValue>::new();
        let from = if let Some(seats) = seats {
            values.push(json!(seats).to_string().into());
            "json_each(?) seat CROSS JOIN sessions s INDEXED BY idx_sessions_scope_lane_generation \
             ON s.scope_ref=json_extract(seat.value,'$[0]') AND s.lane_ref=json_extract(seat.value,'$[1]')"
        } else {
            "sessions s"
        };
        if let Some(since) = since {
            predicates.push(if seats.is_some() {
                session_recency()
            } else {
                recent_sessions()
            });
            values.push(since.to_owned().into());
        }
        let mut stmt = self.session_projection(
            "s.host_session_id",
            from,
            &predicates,
            "s.scope_ref,s.lane_ref,s.generation ASC,s.host_session_id",
        )?;
        Ok(stmt
            .query_map(params_from_iter(values), |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Hydrate only captured IDs on this page, in the captured order.
    pub fn session_projection_page(&self, ids: &[String]) -> Result<Vec<Value>> {
        let mut stmt = self.session_projection(
            "s.*",
            "json_each(?) hosts CROSS JOIN sessions s ON s.host_session_id=hosts.value",
            &[],
            "hosts.key",
        )?;
        Ok(stmt
            .query_map([json!(ids).to_string()], super::session_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn session_projection(
        &self,
        columns: &str,
        from: &str,
        predicates: &[&str],
        order: &str,
    ) -> Result<rusqlite::Statement<'_>> {
        let clause = if predicates.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", predicates.join(" AND "))
        };
        Ok(self.sqlite.prepare(&format!(
            "SELECT {columns} FROM {from} {clause} ORDER BY {order}"
        ))?)
    }

    pub fn session_index_page(
        &self,
        input: &HashMap<String, String>,
        cursor: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<(Vec<Value>, bool)> {
        let (mut clause, mut values) = filters(input, "");
        if let Some((t, h)) = cursor {
            clause += " AND (last_activity_at, host_session_id) < (?, ?)";
            values.extend([SqlValue::Text(t.into()), SqlValue::Text(h.into())]);
        }
        values.push(SqlValue::Integer(limit as i64 + 1));
        let sql = format!(
            // Bound the index walk before joining continuity. Exact stored lane
            // keys preserve historical identities; LEFT JOIN retains orphan rows.
            // Keep index denormalizations distinct from continuity identity columns.
            "SELECT page.host_session_id,page.scope_ref,page.lane_ref,page.generation,\
             page.agent_id AS index_agent_id,page.project_id AS index_project_id,\
             page.created_at,page.effective_status,page.execution_mode,page.last_activity_at,page.title,\
             c.scope_kind,c.agent_id,c.project_id,c.task_id,c.role_name,c.seat_kind,c.seat_work_json,p.disposition,p.disposition_at FROM \
             (SELECT * FROM session_index {clause} ORDER BY last_activity_at DESC, host_session_id DESC LIMIT ?) page \
             LEFT JOIN continuities c ON c.scope_ref=page.scope_ref AND c.lane_ref=page.lane_ref \
             LEFT JOIN participant_address_reservations p ON p.scope_ref=page.scope_ref AND p.lane_ref=page.lane_ref \
             ORDER BY page.last_activity_at DESC,page.host_session_id DESC"
        );
        let mut stmt = self.sqlite.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params_from_iter(values), |r| {
                let mut row = fields(
                    r,
                    &[
                        ("host_session_id", "hostSessionId"),
                        ("scope_ref", "scopeRef"),
                        ("lane_ref", "laneRef"),
                        ("index_agent_id", "agentId"),
                        ("created_at", "createdAt"),
                        ("effective_status", "effectiveStatus"),
                        ("execution_mode", "executionMode"),
                        ("last_activity_at", "lastActivityAt"),
                    ],
                    &[("title", "title"), ("index_project_id", "projectId")],
                    &[],
                )?;
                row["disposition"] = r.get::<_, Option<String>>("disposition")?.into();
                row["dispositionAt"] = r.get::<_, Option<String>>("disposition_at")?.into();
                row["identity"] = if r.get::<_, Option<String>>("scope_kind")?.is_some() {
                    super::identity_row(r)?
                } else {
                    Value::Null
                };
                row["kind"] = r.get::<_, Option<String>>("seat_kind")?.into();
                let work: Option<String> = r.get("seat_work_json")?;
                row["work"] = work
                    .map(|raw| {
                        serde_json::from_str(&raw).map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                r.as_ref().column_index("seat_work_json").unwrap(),
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })
                    })
                    .transpose()?
                    .unwrap_or(Value::Null);
                Ok(row)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        for row in &mut rows {
            if let Some(task) = row["identity"].get("taskId") {
                row["taskId"] = task.clone();
            }
            row["laneRef"] = canonical_lane(row["laneRef"].as_str().unwrap()).into();
        }
        Ok((rows, more))
    }
    pub fn session_index_facets(&self, input: &HashMap<String, String>) -> Result<Value> {
        let (clause, values) = filters(input, "");
        let total: i64 = self.sqlite.query_row(
            &format!("SELECT COUNT(*) FROM session_index {clause}"),
            params_from_iter(values),
            |r| r.get(0),
        )?;
        let mut output = json!({"total":total,"nodeFacetCount":total});
        for (field, column, output_field) in [
            ("agentId", "agent_id", "byAgentId"),
            ("effectiveStatus", "effective_status", "byEffectiveStatus"),
            ("executionMode", "execution_mode", "byExecutionMode"),
        ] {
            let (clause, values) = filters(input, field);
            let mut stmt = self.sqlite.prepare(&format!(
                "SELECT {column},COUNT(*) FROM session_index {clause} GROUP BY {column}"
            ))?;
            let pairs = stmt
                .query_map(params_from_iter(values), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let map = pairs
                .into_iter()
                .map(|(key, count)| (key, json!(count)))
                .collect::<serde_json::Map<_, _>>();
            output[output_field] = map.into();
        }
        Ok(output)
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    mod fixture {
        use crate as hrc_store;
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/test_support.rs"));
    }

    #[test]
    fn q_finds_every_word_in_the_seat_name_in_any_order() {
        let (_scratch, mut db) = fixture::ScratchStore::new().unwrap();
        for (scope, lane) in [
            ("agent:mable:project:hrc-runtime:task:primary", "main"),
            ("agent:neon:project:hrc-runtime:task:T-18597", "main"),
            ("agent:neon:project:loggia:task:T-00001", "probe"),
            (
                "agent:calchas:project:wrkq:task:T-02039:role:triage",
                "main",
            ),
        ] {
            db.create_session(scope, lane).unwrap();
        }
        let find = |q: &str| {
            let input = HashMap::from([("q".to_owned(), q.to_owned())]);
            let (rows, _) = db.session_index_page(&input, None, 50).unwrap();
            let total = db.session_index_facets(&input).unwrap()["total"].clone();
            assert_eq!(total, rows.len(), "{q}: the counts agree with the page");
            let mut found: Vec<_> = rows
                .iter()
                .map(|row| row["scopeRef"].as_str().unwrap().split(':').nth(1).unwrap())
                .map(str::to_owned)
                .collect();
            found.sort();
            found.join(" ")
        };
        for (q, expected) in [
            ("primary", "mable"),
            ("neon", "neon neon"),
            ("mable prim", "mable"),
            ("hrc neon", "neon"),
            ("NEON  Hrc", "neon"),
            ("neon@hrc", "neon"),
            ("18597", "neon"),
            ("hrc-runtime:T-185", "neon"),
            ("T-02039/triage", "calchas"),
            ("~probe", "neon"),
            ("mable neon", ""),
            // The phone looks a seat up by its whole scopeRef.
            ("agent:neon:project:hrc-runtime:task:T-18597", "neon"),
            ("agent:calchas:project:wrkq", "calchas"),
            ("agent:neon:project:loggia:task:T-18597", ""),
            // The fixed words of a scopeRef and the main lane are not in the name.
            ("agent", ""),
            ("project", ""),
            ("task", ""),
            ("main", ""),
            // LIKE's own wildcards are plain characters.
            ("%", ""),
            ("n_on", ""),
        ] {
            assert_eq!(find(q), expected, "{q}");
        }
    }
}
