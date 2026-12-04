//! Paged namespace presence over the local session projection and exact home authority.
use super::{ApiError, Server, federation, parse_session_ref, sessions};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{StreamExt, stream};
use hrc_common::federation::FederationPeer;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{Instant, timeout_at};

pub(super) const ROUTE: &str = "/v1/sessions/annotation-presence/read";
const MAX_SCOPES: usize = 1_000;
const MAX_BODY: usize = 1024 * 1024;
const REMOTE_BUDGET: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    ns: String,
    lane_ref: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
    #[serde(default)]
    include_membership: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    ns: String,
    lane: String,
    since: String,
    after: String,
    #[serde(default)]
    include_membership: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerRequest {
    ns: String,
    lane: String,
    scopes: Vec<String>,
}

type OwnerResults = BTreeMap<String, Option<bool>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    scope_ref: String,
    lane_ref: String,
    node_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Issue {
    scope_ref: String,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Membership {
    scope_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    non_archived_host_session_id: Option<String>,
    has_archived_lane: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    items: Vec<Item>,
    issues: Vec<Issue>,
    complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    membership: Option<Vec<Membership>>,
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    if body.len() > MAX_BODY {
        return Err(ApiError::bad(
            "annotation presence request is too large",
            None,
        ));
    }
    serde_json::from_slice(body).map_err(|error| ApiError::bad(error.to_string(), None))
}

fn namespace(ns: &str) -> Result<&str, ApiError> {
    let ns = ns.trim();
    if ns.is_empty() || ns.len() > 200 || ns.chars().any(char::is_control) {
        return Err(ApiError::bad("ns must be a nonempty namespace", None));
    }
    Ok(ns)
}

fn lane_ref(lane: &str) -> Result<String, ApiError> {
    let raw = format!("scope/lane:{lane}");
    let (_, lane) = parse_session_ref(&raw)?;
    Ok(lane.to_owned())
}

impl Cursor {
    fn open(request: &Request) -> Result<Self, ApiError> {
        let ns = namespace(&request.ns)?;
        let lane = lane_ref(request.lane_ref.as_deref().unwrap_or("main"))?;
        let Some(raw) = &request.cursor else {
            return Ok(Self {
                ns: ns.to_owned(),
                lane,
                since: sessions::projection_since(None)?,
                after: String::new(),
                include_membership: request.include_membership,
            });
        };
        let invalid = || ApiError::bad("cursor must match the projection selectors", None);
        if raw.len() > 8192 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if cursor.ns != ns
            || cursor.lane != lane
            || cursor.include_membership != request.include_membership
            || cursor.after.is_empty()
        {
            return Err(invalid());
        }
        sessions::projection_since(Some(&cursor.since))?;
        Ok(cursor)
    }

    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("serializable presence cursor"))
    }
}

pub(super) fn peer_handle(server: &Server, body: &[u8]) -> Result<Response, ApiError> {
    let request: OwnerRequest = decode(body)?;
    if !(1..=MAX_SCOPES).contains(&request.scopes.len())
        || request.scopes.windows(2).any(|pair| pair[0] >= pair[1])
        || request
            .scopes
            .iter()
            .any(|scope| scope.trim().is_empty() || scope.contains('/'))
    {
        return Err(ApiError::bad(
            "provide 1 to 1000 distinct sorted scopes",
            None,
        ));
    }
    let found = server.read()?.annotation_presence(
        &request.scopes,
        &lane_ref(&request.lane)?,
        namespace(&request.ns)?,
    )?;
    let mut results: OwnerResults = request
        .scopes
        .into_iter()
        .map(|scope| (scope, None))
        .collect();
    results.extend(
        found
            .into_iter()
            .map(|(scope, present)| (scope, Some(present))),
    );
    Ok(Json(results).into_response())
}

async fn peer_batch(
    server: &Server,
    peer: &FederationPeer,
    request: &OwnerRequest,
    deadline: Instant,
) -> Result<Option<OwnerResults>, &'static str> {
    let url = reqwest::Url::parse(&peer.endpoint)
        .and_then(|url| url.join(ROUTE))
        .map_err(|_| "session_home_unreachable")?;
    timeout_at(deadline, async {
        let mut response = server
            .federation
            .http_client()
            .post(url)
            .bearer_auth(&peer.token)
            .headers(federation::request_headers())
            .json(request)
            .send()
            .await
            .map_err(|_| "session_home_unreachable")?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err("session_home_unreachable");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "session_home_unreachable")?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err("session_home_malformed");
            }
            body.extend_from_slice(&chunk);
        }
        let results: OwnerResults =
            serde_json::from_slice(&body).map_err(|_| "session_home_malformed")?;
        if !results.keys().eq(request.scopes.iter()) {
            return Err("session_home_malformed");
        }
        Ok(Some(results))
    })
    .await
    .map_err(|_| "session_home_unreachable")?
}

async fn foreign_presence(
    server: &Server,
    node: &str,
    request: OwnerRequest,
    deadline: Instant,
) -> Vec<(String, Result<bool, &'static str>)> {
    let batch = match server.federation.peer(node) {
        Some(peer) => match peer_batch(server, peer, &request, deadline).await {
            Ok(None) => {
                return stream::iter(request.scopes)
                    .map(|scope| {
                        let (lane, ns) = (&request.lane, &request.ns);
                        async move {
                            let present = timeout_at(
                                deadline,
                                federation::exact_annotation_presence(
                                    server, peer, &scope, lane, ns,
                                ),
                            )
                            .await
                            .unwrap_or(Err("session_home_unreachable"));
                            (scope, present)
                        }
                    })
                    .buffer_unordered(16)
                    .collect()
                    .await;
            }
            result => result,
        },
        None => Err("session_home_unreachable"),
    };
    match batch {
        Ok(Some(results)) => results
            .into_iter()
            .map(|(scope, present)| (scope, present.ok_or("unknown_host_session")))
            .collect(),
        Err(code) => request
            .scopes
            .into_iter()
            .map(|scope| (scope, Err(code)))
            .collect(),
        Ok(None) => unreachable!("unsupported peers use exact annotation reads"),
    }
}

pub(super) async fn handle(server: &Server, body: &[u8]) -> Result<Response, ApiError> {
    let request: Request = decode(body)?;
    let mut cursor = Cursor::open(&request)?;
    let limit = request.limit.unwrap_or(MAX_SCOPES);
    if !(1..=MAX_SCOPES).contains(&limit) {
        return Err(ApiError::bad(
            "limit must be an integer from 1 to 1000",
            None,
        ));
    }
    let (candidates, local_presence, next_cursor, membership) = {
        let db = server.read()?;
        let mut projected = db.annotation_projection_scopes(
            &cursor.since,
            &cursor.after,
            limit + 1,
            cursor.include_membership,
        )?;
        let more = projected.len() > limit;
        projected.truncate(limit);
        let next_cursor = if more {
            cursor.after.clone_from(&projected[limit - 1].scope_ref);
            Some(cursor.encode())
        } else {
            None
        };
        let scopes = projected
            .iter()
            .filter(|row| row.non_archived_host_session_id.is_some())
            .map(|row| row.scope_ref.clone())
            .collect::<Vec<_>>();
        let presence: BTreeMap<_, _> = db
            .annotation_presence(&scopes, &cursor.lane, &cursor.ns)?
            .into_iter()
            .collect();
        let candidates = scopes
            .into_iter()
            .map(|scope| {
                let home = federation::ledger_row(&db.sqlite, scope.trim());
                (scope, home)
            })
            .collect::<Vec<_>>();
        let membership = cursor.include_membership.then(|| {
            projected
                .into_iter()
                .map(|row| Membership {
                    scope_ref: row.scope_ref,
                    non_archived_host_session_id: row.non_archived_host_session_id,
                    has_archived_lane: row.has_archived_lane,
                })
                .collect()
        });
        (candidates, presence, next_cursor, membership)
    };

    let deadline = Instant::now() + REMOTE_BUDGET;
    let mut homes = stream::iter(candidates)
        .map(|(scope, ledger)| async move {
            let home = if scope.contains('/') || scope.trim().is_empty() {
                Err("invalid_argument")
            } else {
                timeout_at(
                    deadline,
                    federation::foreign_read_home_from(server, scope.trim(), ledger),
                )
                .await
                .map_err(|_| "session_home_unknown")
                .and_then(|result| result.map_err(|error| error.code))
            };
            (scope, home)
        })
        .buffer_unordered(64);
    let mut issues = Vec::new();
    let mut positives = BTreeMap::new();
    let mut foreign = BTreeMap::<String, Vec<String>>::new();
    while let Some((scope, home)) = homes.next().await {
        match home {
            Ok(None) if local_presence.get(&scope) == Some(&true) => {
                positives.insert(scope, server.federation.node_id().to_owned());
            }
            Ok(None) => {}
            Ok(Some(node)) => foreign.entry(node).or_default().push(scope),
            Err(code) => issues.push(Issue {
                scope_ref: scope,
                code,
                node_id: None,
            }),
        }
    }
    let mut reads = stream::iter(foreign)
        .map(|(node, mut scopes)| {
            scopes.sort_unstable();
            let request = OwnerRequest {
                ns: cursor.ns.clone(),
                lane: cursor.lane.clone(),
                scopes,
            };
            async move {
                let results = foreign_presence(server, &node, request, deadline).await;
                (node, results)
            }
        })
        .buffer_unordered(8);
    while let Some((node, results)) = reads.next().await {
        for (scope, result) in results {
            match result {
                Ok(true) => {
                    positives.insert(scope, node.clone());
                }
                Ok(false) => {}
                Err(code) => issues.push(Issue {
                    scope_ref: scope,
                    code,
                    node_id: Some(node.clone()),
                }),
            }
        }
    }
    issues.sort_unstable_by(|a, b| a.scope_ref.cmp(&b.scope_ref));
    let lane_ref = hrc_store::canonical_lane(&cursor.lane);
    let items = positives
        .into_iter()
        .map(|(scope_ref, node_id)| Item {
            scope_ref,
            lane_ref: lane_ref.clone(),
            node_id,
        })
        .collect();
    Ok(Json(Page {
        items,
        complete: issues.is_empty(),
        issues,
        next_cursor,
        membership,
    })
    .into_response())
}
