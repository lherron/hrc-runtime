//! `GET /v1/sessions/generations` (T-18565): a seat's generations, which of
//! them can be resumed, what each one continues and how full it was. The
//! resume itself (`turns/replace.rs`) judges its source by the same [`Seat`].
//!
//! A conversation is its provider, kind and key. Of the generations that hold
//! one, only the newest that took a turn can be resumed. A page is three
//! indexed statements whatever its size.
use super::{ApiError, Shared, federation, revival};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const ROUTE: &str = "/v1/sessions/generations";

/// Runs are pruned after weeks; the kept transcript turns are not. Kept turns
/// carry no host session, so the first one since the generation began says
/// whether it is this generation's.
const SESSIONS: &str = "SELECT s.host_session_id, s.generation, s.created_at, s.continuation_json,
        substr(s.last_applied_intent_json,1,1)='{',
        EXISTS(SELECT 1 FROM runs r INDEXED BY idx_runs_session_generation_updated
               WHERE r.host_session_id=s.host_session_id AND r.generation=s.generation AND r.started_at IS NOT NULL)
        OR COALESCE((SELECT t.generation FROM transcript_turns t INDEXED BY idx_transcript_turns_seat_time
               WHERE t.scope_ref=s.scope_ref AND t.lane_ref=s.lane_ref AND t.started_at>=s.created_at
               ORDER BY t.started_at LIMIT 1)=s.generation, 0)
     FROM sessions s INDEXED BY idx_sessions_scope_lane_generation
     WHERE s.scope_ref=?1 AND s.lane_ref=?2 ORDER BY s.generation DESC, s.created_at DESC";

/// Every runtime of the seat, oldest first. Only the asked generations' rows
/// have their state parsed.
const RUNTIMES: &str = "SELECT host_session_id, runtime_id, status, COALESCE(status_changed_at, updated_at),
        active_run_id IS NOT NULL, controller_kind,
        CASE WHEN host_session_id IN (SELECT value FROM json_each(?3)) AND json_valid(runtime_state_json)
             THEN json_extract(runtime_state_json,'$.contextReading','$.invocation.driver','$.selection.harness',
                               '$.lifecycleOwner','$.participant.lifecycleOwner') END
     FROM runtimes INDEXED BY idx_runtimes_scope_ref
     WHERE scope_ref=?1 AND lane_ref=?2 ORDER BY created_at, runtime_id";

/// A generation's first event is its `session.created`, when it still has one.
const CREATIONS: &str =
    "SELECT p.value, (SELECT CASE WHEN e.event_kind='session.created' THEN e.payload_json END
        FROM hrc_events e INDEXED BY idx_hrc_events_host_session_seq
        WHERE e.host_session_id=p.value ORDER BY e.hrc_seq LIMIT 1)
     FROM json_each(?1) p";

fn sql<T>(result: rusqlite::Result<T>) -> Result<T, ApiError> {
    Ok(result.map_err(anyhow::Error::from)?)
}

pub fn invalid(message: impl Into<String>, field: &str) -> ApiError {
    ApiError::domain(
        StatusCode::BAD_REQUEST,
        "invalid_input",
        message,
        Some(json!({"field":field})),
    )
}

pub struct Runtime {
    pub id: String,
    status: String,
    changed_at: String,
    running_turn: bool,
    controller: Option<String>,
    state: Value,
}

impl Runtime {
    pub fn live(&self) -> bool {
        !hrc_store::status::LISTED_TERMINAL.contains(&self.status.as_str())
    }
    fn working(&self) -> bool {
        self.running_turn || matches!(self.status.as_str(), "busy" | "awaiting_input")
    }
}

pub struct Generation {
    pub host: String,
    pub number: i64,
    pub created_at: String,
    continuation: Value,
    has_intent: bool,
    pub took_turn: bool,
    runtimes: Vec<Runtime>,
}

impl Generation {
    fn conversation(&self) -> Option<(&str, &str, &str)> {
        let c = &self.continuation;
        Some((
            c["provider"].as_str()?,
            c["kind"].as_str().unwrap_or_default(),
            c["key"].as_str().filter(|key| !key.is_empty())?,
        ))
    }
    /// What runs in this generation: its newest live runtime.
    pub fn running(&self) -> Option<&Runtime> {
        self.runtimes.iter().rev().find(|r| r.live())
    }
    pub fn live_runtimes(&self) -> impl Iterator<Item = String> {
        self.runtimes
            .iter()
            .filter(|r| r.live())
            .map(|r| r.id.clone())
    }
    /// The interactive harness a resume of this generation starts.
    pub fn harness(&self) -> Option<&'static str> {
        let Some(runtime) = self.runtimes.last() else {
            // Its runtimes are pruned; each provider has one interactive harness.
            return match self.conversation()? {
                ("anthropic", "session", _) => Some("claude-hrcpty"),
                ("codex", "thread", _) => Some("codex-hrcpty"),
                ("google", "conversation", _) => Some("antigravity-hrcpty"),
                ("meta" | "muse", "session", _) => Some("muse-hrcpty"),
                _ => None,
            };
        };
        let state = &runtime.state;
        if runtime.controller.as_deref() != Some("harness-broker")
            || state[3] == "external"
            || !state[4].is_null()
        {
            return None;
        }
        revival::interactive_harness(state[1].as_str().or_else(|| state[2].as_str())?)
    }
}

/// One seat's generations, newest first.
pub struct Seat {
    pub scope: String,
    pub lane: String,
    pub generations: Vec<Generation>,
    /// The seat's current session, as an index.
    head: Option<usize>,
    /// An external app owns this address, or it is not this node's to start.
    foreign: bool,
}

impl Seat {
    /// Runtime state is read only for the generations `detail` chooses.
    pub fn load(
        db: &hrc_store::Store,
        node: &str,
        scope: &str,
        lane: &str,
        detail: impl Fn(&Generation) -> bool,
    ) -> Result<Self, ApiError> {
        let lane = hrc_store::storage_lane(lane);
        let mut generations = sql(sql(db.sqlite.prepare_cached(SESSIONS))?
            .query_map(params![scope, lane], |r| {
                let continuation: Option<String> = r.get(3)?;
                Ok(Generation {
                    host: r.get(0)?,
                    number: r.get(1)?,
                    created_at: r.get(2)?,
                    continuation: continuation
                        .and_then(|c| serde_json::from_str(&c).ok())
                        .unwrap_or_default(),
                    has_intent: r.get::<_, Option<bool>>(4)?.unwrap_or(false),
                    took_turn: r.get(5)?,
                    runtimes: vec![],
                })
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>))?;
        let at: HashMap<String, usize> = generations
            .iter()
            .enumerate()
            .map(|(i, g)| (g.host.clone(), i))
            .collect();
        let detailed: Vec<&str> = generations
            .iter()
            .filter(|g| detail(g))
            .map(|g| g.host.as_str())
            .collect();
        let runtimes = sql(sql(db.sqlite.prepare_cached(RUNTIMES))?
            .query_map(params![scope, lane, json!(detailed).to_string()], |r| {
                let state: Option<String> = r.get(6)?;
                Ok((
                    r.get::<_, String>(0)?,
                    Runtime {
                        id: r.get(1)?,
                        status: r.get(2)?,
                        changed_at: r.get(3)?,
                        running_turn: r.get(4)?,
                        controller: r.get(5)?,
                        state: state
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default(),
                    },
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>))?;
        for (host, runtime) in runtimes {
            if let Some(i) = at.get(&host) {
                generations[*i].runtimes.push(runtime);
            }
        }
        let head = db
            .continuity_session(scope, lane)?
            .and_then(|s| at.get(s["hostSessionId"].as_str()?).copied());
        let foreign = federation::ledger_row(&db.sqlite, scope)
            .is_some_and(|place| place.state == "retired" || place.binding.home != node)
            || db.target_birth_refusal(scope, lane)?.is_some()
            || db.participant_registration_by_scope(scope)?.is_some();
        Ok(Self {
            scope: scope.to_owned(),
            lane: lane.to_owned(),
            generations,
            head,
            foreign,
        })
    }

    pub fn head(&self) -> Option<&Generation> {
        self.head.map(|i| &self.generations[i])
    }
    pub fn find(&self, host: &str) -> Option<usize> {
        self.generations.iter().position(|g| g.host == host)
    }

    /// Why generation `i` can't be resumed by a request that names it. The
    /// current session can be, once nothing runs on it: HRC may have died
    /// between stopping it and making its successor.
    pub fn refusal(&self, i: usize) -> Option<&'static str> {
        let generation = &self.generations[i];
        if generation.running().is_some() {
            return Some("current");
        }
        if !generation.took_turn {
            return Some("no_turns");
        }
        let Some(conversation) = generation.conversation() else {
            return Some("no_resumable_continuation");
        };
        if self.foreign || !generation.has_intent || generation.harness().is_none() {
            return Some("unsupported_launch_target");
        }
        let holds = |g: &Generation| g.conversation() == Some(conversation);
        if self.generations[..i]
            .iter()
            .any(|g| g.took_turn && holds(g))
            || self
                .generations
                .iter()
                .any(|g| g.running().is_some() && holds(g))
        {
            return Some("continued_later");
        }
        None
    }

    /// The same for a list, where the current session is never offered.
    fn reason(&self, i: usize) -> Option<&'static str> {
        match self.refusal(i) {
            None if self.head == Some(i) => Some("current"),
            Some(reason) if self.head == Some(i) && reason != "no_turns" => Some("current"),
            other => other,
        }
    }

    pub fn ended_at(&self, i: usize) -> Option<&str> {
        let generation = &self.generations[i];
        if generation.running().is_some() {
            return None;
        }
        let last = generation.runtimes.last().map(|r| r.changed_at.as_str());
        if self.head == Some(i) {
            return Some(last.unwrap_or(&generation.created_at));
        }
        // Its successor replaced it, whatever a later sweep wrote on its runtime.
        let successor = i
            .checked_sub(1)
            .map(|n| self.generations[n].created_at.as_str());
        match (last, successor) {
            (Some(last), Some(next)) => Some(last.min(next)),
            (None, Some(next)) if generation.took_turn => Some(next),
            (last, _) => Some(last.unwrap_or(&generation.created_at)),
        }
    }

    /// The session whose conversation generation `i` was started with. Its
    /// creation says so, which stays right when the harness changes its key
    /// later. Kinds of start that don't say are matched by conversation.
    fn continues(&self, i: usize, created: &Value) -> Value {
        let carried = match created["reason"].as_str() {
            Some("successor-from-continuation" | "successor-from-historical-continuation") => true,
            Some("session-revival") => created["mode"] != "recap",
            _ => created["continuationCarried"] == true,
        };
        let source = if carried {
            created["priorHostSessionId"]
                .as_str()
                .and_then(|host| self.find(host))
        } else {
            let conversation = self.generations[i].conversation();
            conversation.and_then(|c| {
                (i + 1..self.generations.len())
                    .find(|n| self.generations[*n].conversation() == Some(c))
            })
        };
        source.map_or(Value::Null, |n| {
            json!({"hostSessionId":self.generations[n].host,"generation":self.generations[n].number})
        })
    }
}

fn context(generation: &Generation) -> Option<Value> {
    let reading = generation
        .runtimes
        .iter()
        .rev()
        .map(|r| &r.state[0])
        .find(|c| c["usedTokens"].is_number())?;
    let mut out = json!({});
    for key in ["usedTokens", "windowTokens", "model", "observedAt"] {
        if let Some(value) = reading.get(key) {
            out[key] = value.clone();
        }
    }
    Some(out)
}

fn creations(db: &Connection, hosts: &Value) -> Result<HashMap<String, Value>, ApiError> {
    sql(sql(db.prepare_cached(CREATIONS))?
        .query_map([hosts.to_string()], |r| {
            let payload: Option<String> = r.get(1)?;
            Ok((
                r.get(0)?,
                payload
                    .and_then(|p| serde_json::from_str(&p).ok())
                    .unwrap_or_default(),
            ))
        })
        .and_then(Iterator::collect))
}

struct Page<'a> {
    scope: &'a str,
    lane: &'a str,
    limit: usize,
    before: i64,
}

/// The seat a request names, checked.
pub fn seat_of<'a>(
    scope: Option<&'a str>,
    lane: Option<&'a str>,
) -> Result<(&'a str, &'a str), ApiError> {
    let scope = scope
        .filter(|s| hrc_common::scope::validate_scope(s).is_ok())
        .ok_or_else(|| invalid("scopeRef must be a valid agent scope", "scopeRef"))?;
    let lane = hrc_store::storage_lane(lane.unwrap_or("main"));
    if lane.trim().is_empty() || lane.contains('/') {
        return Err(invalid("laneRef must be a lane", "laneRef"));
    }
    Ok((scope, lane))
}

fn parse(query: &HashMap<String, String>) -> Result<Page<'_>, ApiError> {
    let text = |key: &str| query.get(key).map(String::as_str);
    let (scope, lane) = seat_of(text("scopeRef"), text("laneRef"))?;
    let limit = text("limit").map_or(Ok(20), str::parse);
    let limit = limit
        .ok()
        .filter(|n| (1..=50).contains(n))
        .ok_or_else(|| invalid("limit must be 1 to 50", "limit"))?;
    let before = text("before").map_or(Ok(i64::MAX), str::parse);
    let before = before
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("before must be a generation number", "before"))?;
    Ok(Page {
        scope,
        lane,
        limit,
        before,
    })
}

/// Whether the request is one this read answers, for the relay to a seat's home.
pub fn valid(query: &HashMap<String, String>) -> bool {
    parse(query).is_ok()
}

pub fn get(server: &Shared, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    let page = parse(query)?;
    let value = read(&*server.read()?, server.federation.node_id(), &page)?;
    Ok(Json(value).into_response())
}

fn read(db: &hrc_store::Store, node: &str, page: &Page<'_>) -> Result<Value, ApiError> {
    let left = std::cell::Cell::new(page.limit);
    let seat = Seat::load(db, node, page.scope, page.lane, |g| {
        let wanted = g.number < page.before && left.get() > 0;
        if wanted {
            left.set(left.get() - 1);
        }
        wanted
    })?;
    let first = seat
        .generations
        .iter()
        .position(|g| g.number < page.before)
        .unwrap_or(seat.generations.len());
    let last = (first + page.limit).min(seat.generations.len());
    let hosts: Vec<&str> = seat.generations[first..last]
        .iter()
        .map(|g| g.host.as_str())
        .collect();
    let created = creations(&db.sqlite, &json!(hosts))?;
    let generations: Vec<Value> = (first..last)
        .map(|i| {
            let g = &seat.generations[i];
            let reason = seat.reason(i);
            let mut row = json!({"hostSessionId":g.host,"generation":g.number,"createdAt":g.created_at,
                "endedAt":seat.ended_at(i),
                "continues":seat.continues(i, created.get(&g.host).unwrap_or(&Value::Null)),
                "canResume":reason.is_none()});
            if let Some(reason) = reason {
                row["reason"] = reason.into();
            }
            if let Some(context) = context(g) {
                row["context"] = context;
            }
            row
        })
        .collect();
    let mut out = json!({"scopeRef":seat.scope,"laneRef":seat.lane,"nodeId":node});
    if let Some(head) = seat.head() {
        out["current"] = json!({"hostSessionId":head.host,"generation":head.number});
        if let Some(runtime) = head.running() {
            out["current"]["runtimeId"] = runtime.id.as_str().into();
            out["current"]["working"] = runtime.working().into();
        }
    }
    if last < seat.generations.len()
        && let Some(oldest) = generations.last()
    {
        out["nextBefore"] = oldest["generation"].clone();
    }
    out["generations"] = generations.into();
    Ok(out)
}
