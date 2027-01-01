//! Exact membership discovery over the owner continuity ledger.
use super::{ApiError, Server, federation, parse_session_ref};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{StreamExt, future::join_all, stream};
use hrc_common::{
    federation::FederationPeer,
    scope::{ScopeRef, normalize_lane_ref, token},
};
use hrc_store::{Store, canonical_lane, storage_lane, timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

pub(super) const ROUTE: &str = "/v1/sessions/member-continuities/read";
const MAX_LIMIT: usize = 200;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const PEER_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Selectors {
    tasks: Vec<Task>,
    role_children_of: Vec<Role>,
    workstream_ids: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Task {
    project_id: String,
    task_id: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Role {
    scope_ref: String,
    lane_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(flatten)]
    selectors: Selectors,
    nodes: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    query: String,
    positions: BTreeMap<String, Key>,
}

type Key = (String, String);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerRequest {
    selectors: Selectors,
    after: Option<Key>,
    limit: usize,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum CoverageIssue {
    LegacyLaneUnsupported,
    SessionHomeUnresolved,
}

#[derive(Default)]
struct Candidate {
    item: Option<Item>,
    issue: Option<CoverageIssue>,
}

impl Candidate {
    fn omitted(issue: CoverageIssue) -> Self {
        Self {
            item: None,
            issue: Some(issue),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct OwnerPage {
    entries: Vec<Entry>,
    more: bool,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    key: Key,
    item: Option<Item>,
    issue: Option<CoverageIssue>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    scope_ref: String,
    lane_ref: String,
    session_ref: String,
    node_id: String,
    identity: Value,
    host_session_id: String,
    generation: i64,
    work: Value,
    work_etag: i64,
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err(ApiError::bad(
            "member continuity request is too large",
            None,
        ));
    }
    serde_json::from_slice(body).map_err(|error| ApiError::bad(error.to_string(), None))
}

fn default_limit() -> usize {
    50
}

fn validate_limit(limit: usize) -> Result<usize, ApiError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::bad(
            "limit must be an integer from 1 to 200",
            None,
        ));
    }
    Ok(limit)
}

fn normalize_set<T: Ord>(values: &mut Vec<T>) {
    values.sort_unstable();
    values.dedup();
}

impl Selectors {
    fn normalize(mut self) -> Result<Self, ApiError> {
        let count = self.tasks.len() + self.role_children_of.len() + self.workstream_ids.len();
        if !(1..=200).contains(&count) {
            return Err(ApiError::bad(
                "provide 1 to 200 member selector entries",
                None,
            ));
        }
        for task in &self.tasks {
            token(&task.project_id, "projectId")
                .and_then(|()| token(&task.task_id, "taskId"))
                .map_err(|error| ApiError::bad(error.to_string(), None))?;
        }
        for role in &mut self.role_children_of {
            ScopeRef::validate(&role.scope_ref)
                .map_err(|error| ApiError::bad(error.to_string(), None))?;
            if let Some(lane) = &mut role.lane_ref {
                *lane = canonical_lane(
                    &normalize_lane_ref(Some(lane))
                        .map_err(|error| ApiError::bad(error.to_string(), None))?,
                );
            }
        }
        if self.workstream_ids.iter().any(|id| id.trim().is_empty()) {
            return Err(ApiError::bad("workstreamId must be nonempty", None));
        }
        normalize_set(&mut self.tasks);
        normalize_set(&mut self.role_children_of);
        normalize_set(&mut self.workstream_ids);
        Ok(self)
    }

    fn matches(&self, scope: ScopeRef<'_>, lane: &str, work: &Value) -> bool {
        self.tasks.iter().any(|task| {
            scope.project == Some(&task.project_id) && scope.task == Some(&task.task_id)
        }) || self.role_children_of.iter().any(|role| {
            let base = ScopeRef::parse(&role.scope_ref).expect("validated role base");
            base.agent == scope.agent
                && base.project == scope.project
                && base.task == scope.task
                && (base.role.is_none() || base.role == scope.role)
                && role
                    .lane_ref
                    .as_deref()
                    .is_none_or(|expected| expected == lane)
        }) || (work["kind"] == "workstream"
            && work["workstreamId"]
                .as_str()
                .is_some_and(|id| self.workstream_ids.iter().any(|expected| expected == id)))
    }
}

fn selected_nodes(server: &Server, nodes: Option<&str>) -> Result<BTreeSet<String>, ApiError> {
    let local = server.federation.node_id();
    let known: BTreeSet<_> = std::iter::once(local.to_owned())
        .chain(
            server
                .federation
                .config
                .peers
                .iter()
                .map(|peer| peer.node_id.clone()),
        )
        .collect();
    match nodes.map(str::trim) {
        None | Some("all") => Ok(known),
        Some("local") => Ok(BTreeSet::from([local.into()])),
        Some(raw) => {
            let selected: BTreeSet<_> = raw.split(',').map(|part| part.trim().to_owned()).collect();
            if !selected.is_subset(&known) {
                return Err(ApiError::bad("nodes must name configured node IDs", None));
            }
            Ok(selected)
        }
    }
}

impl Cursor {
    fn open(
        raw: Option<&str>,
        selectors: &Selectors,
        nodes: &BTreeSet<String>,
    ) -> Result<Self, ApiError> {
        let query =
            URL_SAFE_NO_PAD.encode(Sha256::digest(json!([1, selectors, nodes]).to_string()));
        let Some(raw) = raw else {
            return Ok(Self {
                query,
                positions: BTreeMap::new(),
            });
        };
        let malformed = || ApiError::bad("cursor is malformed", None);
        let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| malformed())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
        if cursor.encode() != raw || cursor.positions.keys().any(|node| !nodes.contains(node)) {
            return Err(malformed());
        }
        if cursor.query != query {
            return Err(ApiError::bad(
                "cursor does not match selectors and nodes",
                None,
            ));
        }
        Ok(cursor)
    }

    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("serializable member cursor"))
    }
}

// Keep the historical raw candidates, including keys exact_candidate rejects
// after they consume a page slot. The first task marker has a range index.
// Later markers can share its trailing colon, so search from one byte after
// its start, restricted to the partial index of repeated-marker keys.
fn candidate_keys(db: &Store, request: &OwnerRequest) -> anyhow::Result<Vec<Key>> {
    let selectors = serde_json::to_string(&request.selectors)?;
    let (after_scope, after_lane) = request
        .after
        .as_ref()
        .map_or(("", ""), |key| (key.0.as_str(), key.1.as_str()));
    let mut query = db.sqlite.prepare(
        "WITH task_patterns AS MATERIALIZED (
             SELECT ':project:' || json_extract(value, '$.projectId') ||
                    ':task:' || json_extract(value, '$.taskId') AS prefix
             FROM json_each(?3, '$.tasks')
         ), roles AS MATERIALIZED (
             SELECT json_extract(value, '$.scopeRef') AS scope,
                    json_extract(value, '$.laneRef') AS lane
             FROM json_each(?3, '$.roleChildrenOf')
         ), candidates AS (
             SELECT c.scope_ref, c.lane_ref, c.active_host_session_id
             FROM task_patterns t CROSS JOIN continuities c
             WHERE substr(CAST(c.scope_ref || ':' AS BLOB),
                          instr(CAST(c.scope_ref AS BLOB), CAST(':project:' AS BLOB)))
                       >= CAST(t.prefix || ':' AS BLOB)
               AND substr(CAST(c.scope_ref || ':' AS BLOB),
                          instr(CAST(c.scope_ref AS BLOB), CAST(':project:' AS BLOB)))
                       < CAST(t.prefix || ';' AS BLOB)
             UNION
             SELECT c.scope_ref, c.lane_ref, c.active_host_session_id
             FROM task_patterns t
             CROSS JOIN continuities c INDEXED BY idx_continuities_later_project
             WHERE instr(substr(CAST(c.scope_ref AS BLOB),
                                1 + instr(CAST(c.scope_ref AS BLOB), CAST(':project:' AS BLOB))),
                         CAST(':project:' AS BLOB)) > 0
               AND instr(substr(CAST(c.scope_ref || ':' AS BLOB),
                                1 + instr(CAST(c.scope_ref AS BLOB), CAST(':project:' AS BLOB))),
                         CAST(t.prefix || ':' AS BLOB)) > 0
               AND (c.scope_ref, c.lane_ref) > (?1, ?2)
             UNION
             SELECT c.scope_ref, c.lane_ref, c.active_host_session_id
             FROM roles r CROSS JOIN continuities c
             WHERE c.scope_ref = r.scope
               AND (r.lane IS NULL OR c.lane_ref IN (r.lane, substr(r.lane, 6))
                    OR c.lane_ref GLOB 'lane:*')
             UNION
             SELECT c.scope_ref, c.lane_ref, c.active_host_session_id
             FROM roles r CROSS JOIN continuities c
             WHERE c.scope_ref >= r.scope || ':role:' AND c.scope_ref < r.scope || ':role;'
               AND (r.lane IS NULL OR c.lane_ref IN (r.lane, substr(r.lane, 6))
                    OR c.lane_ref GLOB 'lane:*')
             UNION
             SELECT c.scope_ref, c.lane_ref, c.active_host_session_id
             FROM json_each(?3, '$.workstreamIds') w CROSS JOIN continuities c
             WHERE CASE WHEN json_valid(c.seat_work_json)
                        THEN json_extract(c.seat_work_json, '$.kind') END = 'workstream'
               AND json_extract(c.seat_work_json, '$.workstreamId') = w.value
         )
         SELECT c.scope_ref, c.lane_ref FROM candidates c
         WHERE (c.scope_ref, c.lane_ref) > (?1, ?2)
           AND EXISTS (SELECT 1 FROM sessions s WHERE s.host_session_id = c.active_host_session_id)
         ORDER BY c.scope_ref, c.lane_ref LIMIT ?4",
    )?;
    Ok(query
        .query_map(
            rusqlite::params![
                after_scope,
                after_lane,
                selectors,
                (request.limit + 1) as i64
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?)
}

fn exact_candidate(
    db: &Store,
    key: &Key,
    selectors: &Selectors,
    node: &str,
) -> Result<Option<Candidate>, ApiError> {
    let (scope_ref, stored_lane) = key;
    let Ok(scope) = ScopeRef::parse(scope_ref) else {
        return Ok(None);
    };
    let session_ref = format!("{scope_ref}/lane:{}", storage_lane(stored_lane));
    let Ok((_, lane)) = parse_session_ref(&session_ref) else {
        return Ok(None);
    };
    let lane_ref = canonical_lane(lane);
    let Some(session) = db.continuity_session(scope_ref, stored_lane)? else {
        return Ok(None);
    };
    let seat = db.seat_state(scope_ref, stored_lane)?;
    if !selectors.matches(scope, &lane_ref, &seat["work"]) {
        return Ok(None);
    }
    // Exact get reduces all lane prefixes before consulting the ledger. A
    // legacy row is never eligible through that canonical selector.
    if stored_lane != lane {
        return Ok(Some(Candidate::omitted(
            CoverageIssue::LegacyLaneUnsupported,
        )));
    }
    Ok(Some(Candidate {
        item: Some(Item {
            scope_ref: scope_ref.clone(),
            session_ref,
            lane_ref,
            node_id: node.into(),
            identity: session["identity"].clone(),
            host_session_id: session["hostSessionId"]
                .as_str()
                .expect("session host")
                .into(),
            generation: session["generation"].as_i64().expect("session generation"),
            work: seat["work"].clone(),
            work_etag: seat["workEtag"].as_i64().expect("seat work etag"),
        }),
        issue: None,
    }))
}

async fn owner_page(server: &Server, request: OwnerRequest) -> Result<OwnerPage, ApiError> {
    let (more, candidates) = {
        let db = server.read()?;
        let mut keys = candidate_keys(&db, &request)?;
        let more = keys.len() > request.limit;
        keys.truncate(request.limit);
        let mut candidates = Vec::with_capacity(keys.len());
        for key in keys {
            let candidate =
                exact_candidate(&db, &key, &request.selectors, server.federation.node_id())?;
            candidates.push((key, candidate));
        }
        (more, candidates)
    };
    let scopes: BTreeSet<_> = candidates
        .iter()
        .filter(|(_, candidate)| candidate.is_some())
        .map(|(key, _)| key.0.clone())
        .collect();
    // Consult authority once per matching scope. No store lock crosses a consult.
    let homes: BTreeMap<_, _> = stream::iter(scopes)
        .map(|scope| async move {
            let home = federation::foreign_read_home(server, &scope).await;
            (scope, home)
        })
        .buffer_unordered(MAX_LIMIT)
        .collect()
        .await;
    let mut entries = Vec::with_capacity(candidates.len());
    for (key, candidate) in candidates {
        let candidate = match homes.get(key.0.as_str()) {
            Some(Ok(Some(_))) => None,
            Some(Err(error))
                if matches!(error.code, "session_home_unknown" | "session_home_pending") =>
            {
                Some(Candidate::omitted(CoverageIssue::SessionHomeUnresolved))
            }
            Some(Err(_)) => {
                return Err(ApiError::domain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "owner_read_failed",
                    "could not read session authority",
                    None,
                ));
            }
            _ => candidate,
        };
        let Candidate { item, issue } = candidate.unwrap_or_default();
        entries.push(Entry { key, item, issue });
    }
    Ok(OwnerPage { entries, more })
}

pub(super) async fn peer_handle(server: &Server, body: &[u8]) -> Result<Response, ApiError> {
    let mut request: OwnerRequest = decode(body)?;
    request.selectors = request.selectors.normalize()?;
    validate_limit(request.limit)?;
    Ok(Json(owner_page(server, request).await?).into_response())
}

fn peer_status(state: &str, detail: impl Into<String>) -> Value {
    json!({"state":state,"checkedAt":timestamp(),"detail":detail.into()})
}

async fn peer_page(
    server: &Server,
    peer: &FederationPeer,
    request: &OwnerRequest,
) -> Result<OwnerPage, Value> {
    let reachability = &server.federation.peer_reachability;
    let client = server.federation.http_client();
    if let Some(status) = reachability.failure(peer, client) {
        return Err(status);
    }
    let page = tokio::select! {
        page = fetch_page(client, peer, request, reachability) => page?,
        status = reachability.confirmed_down(peer, client) => return Err(status),
    };
    reachability.mark_reachable(peer);
    Ok(page)
}

async fn fetch_page(
    client: &reqwest::Client,
    peer: &FederationPeer,
    request: &OwnerRequest,
    reachability: &federation::PeerReachability,
) -> Result<OwnerPage, Value> {
    let unreachable = |detail: String| peer_status("unreachable", detail);
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|url| url.join(ROUTE))
        .map_err(|error| unreachable(error.to_string()))?;
    let response = client
        .post(url)
        .bearer_auth(&peer.token)
        .headers(federation::request_headers())
        .json(request)
        .timeout(PEER_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            let status = unreachable(federation::transport_text(&error));
            // A refused connection is a down peer. A timeout here is a slow one:
            // its health route answered, or `confirmed_down` would have won.
            if error.is_connect() {
                reachability.mark_unreachable(peer, status.clone());
            }
            status
        })?;
    match response.status() {
        StatusCode::NOT_FOUND => {
            return Err(peer_status(
                "unsupported",
                "peer has no member continuity reader",
            ));
        }
        status if !status.is_success() => {
            return Err(peer_status(
                "refused",
                format!("peer returned HTTP {status}"),
            ));
        }
        _ => {}
    }
    let page = response
        .json::<OwnerPage>()
        .await
        .map_err(|error| peer_status("invalid-response", error.to_string()))?;
    let mut last = request.after.as_ref();
    if page.entries.len() > request.limit || (page.more && page.entries.is_empty()) {
        return Err(peer_status("invalid-response", "invalid owner page length"));
    }
    for entry in &page.entries {
        if last.is_some_and(|key| key >= &entry.key)
            || entry.item.as_ref().is_some_and(|item| {
                entry.issue.is_some()
                    || item.node_id != peer.node_id
                    || item.scope_ref != entry.key.0
                    || ScopeRef::validate(&item.scope_ref).is_err()
                    || item.lane_ref != canonical_lane(&entry.key.1)
                    || item.session_ref != format!("{}/lane:{}", entry.key.0, entry.key.1)
                    || entry.key.1.starts_with("lane:")
                    || !item.identity.is_object()
                    || !item.work.is_object()
                    || item.host_session_id.is_empty()
                    || item.generation < 1
                    || item.work_etag < 1
            })
        {
            return Err(peer_status("invalid-response", "invalid owner page entry"));
        }
        last = Some(&entry.key);
    }
    Ok(page)
}

pub(super) async fn handle(server: &Server, body: &[u8]) -> Result<Response, ApiError> {
    let request: Request = decode(body)?;
    let selectors = request.selectors.normalize()?;
    let limit = validate_limit(request.limit)?;
    let nodes = selected_nodes(server, request.nodes.as_deref())?;
    let mut cursor = Cursor::open(request.cursor.as_deref(), &selectors, &nodes)?;
    let pages = join_all(nodes.iter().map(|node| {
        let owner_request = OwnerRequest {
            selectors: selectors.clone(),
            after: cursor.positions.get(node).cloned(),
            limit,
        };
        async move {
            let page = match server.federation.peer(node) {
                Some(peer) => peer_page(server, peer, &owner_request).await,
                None => owner_page(server, owner_request)
                    .await
                    .map_err(|error| peer_status("refused", error.message)),
            };
            (node, page)
        }
    }))
    .await;

    let mut items = Vec::new();
    let mut statuses = BTreeMap::new();
    let mut more = false;
    let mut complete = true;
    for (node, page) in pages {
        let status = match page {
            Err(status) => {
                complete = false;
                status
            }
            Ok(page) => {
                let issues: BTreeSet<_> = page
                    .entries
                    .iter()
                    .filter_map(|entry| entry.issue)
                    .collect();
                more |= page.more;
                for entry in page.entries {
                    if entry.item.is_some() && items.len() == limit {
                        more = true;
                        break;
                    }
                    cursor.positions.insert(node.clone(), entry.key);
                    items.extend(entry.item);
                }
                if issues.is_empty() {
                    json!({"state":"healthy","checkedAt":timestamp()})
                } else {
                    complete = false;
                    json!({"state":"incomplete","checkedAt":timestamp(),"coverageIssues":issues})
                }
            }
        };
        statuses.insert(node, status);
    }
    let mut response = json!({"items":items,"complete":complete,"peerStatus":statuses});
    if more {
        response["nextCursor"] = cursor.encode().into();
    }
    Ok(Json(response).into_response())
}
