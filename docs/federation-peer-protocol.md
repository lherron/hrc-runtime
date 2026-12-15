# Federation peer HTTP contract

The peer listener is a dedicated HTTP surface on an explicitly configured
tailnet address. Every request requires a bearer token matching a configured
peer. Missing or invalid authentication returns `401 unauthorized`; unmatched
routes return `404 not_found`.

Federation v1.3 has no protocol-version negotiation. Peers do not send or
require a federation-version header, health and operation responses do not
carry a protocol version, and an obsolete version header is ignored. Feature
availability is discovered from health capabilities and route presence.

## Routes

| Method | Route | Purpose |
| --- | --- | --- |
| `GET` | `/v1/federation/health` | Health, observation time, and additive capabilities. `includeRuntimes=true` adds local runtime rows with attach and armed-restart information where present. |
| `POST` | `/v1/runtimes/read` | Node-local batch read (T-14810). Accepts 1–500 total selectors across `scopeRefs`, `runtimeIds` and `hostSessionIds`, plus optional boolean `omitState`. Returns `{ runtimes }` with the peer projection, including recent terminal rows. |
| `POST` | `/v1/federation/locate` | Resolve one scope using the receiver's local placement view. |
| `POST` | `/v1/federation/observed-runtimes` | This node's runtimes for one scope (`{scopeRef}`), from the local store only; the registry host asks every peer when an unbound sender's first mail needs a birth designation (T-13508). A `404` (older release) counts as not running it. |
| `POST` | `/v1/federation/establish` | Ask the selected home to perform an ordinary implicit establishment. |
| `POST` | `/v1/federation/roster-start` | Start through the authenticated home-node roster surface. |
| `POST` | `/v1/federation/exact-start` | Provision one exact scope on its authoritative home. |
| `POST` | `/v1/federation/steer` | Deliver a fenced, keyed steer to a seat homed on the receiver (T-16601). Advertised by `capabilities.fencedSteer`. |
| `GET` | `/v1/sessions/page` | Read a bounded node-local session page. |
| `GET` | `/v1/sessions/facets` | Read node-local session facets. |
| `POST` | `/v1/sessions/member-continuities/read` | Read one node’s bounded member continuity page for an authenticated requesting owner. |
| `GET` | `/v1/sessions` | List session generations in ascending order using the existing filters and response shape. The Unix socket routes a nonblank `scopeRef` to its home and forwards the original query. Unscoped requests and requests with literal `localOnly=true` on the Unix socket read local rows. Peers refuse literal `localOnly=true` with `403 local_only_forbidden`. Home-routing failures use the same errors as `/v1/runs`. |
| `GET` | `/v1/sessions/get` | Read home-node continuity, identity, facts and metadata; literal `localOnly=true` refuses `403 local_only_forbidden` on peers. |
| `GET` / `PUT` | `/v1/sessions/work` | Read or write the session's work link on the continuity home. |
| `GET` / `PATCH` | `/v1/sessions/metadata` | Read or patch API metadata on the continuity home; cosmetic writes need no additional authority check. |
| `GET` / `PUT` | `/v1/sessions/annotations` | Read or put annotations on the home; GET with literal `localOnly=true` refuses `403 local_only_forbidden`. |
| `POST` | `/v1/sessions/annotation-presence/read` | Read namespace presence for a bounded set of scopes from the receiving node's own store. |
| `POST` | `/v1/sessions/annotations/delete` | Delete a home annotation with its fence. |
| `POST` | `/v1/sessions/annotations/act` | Append an annotation action on the home. |
| `POST` | `/v1/sessions/resolve` | Read-only resolve on the scope home (T-10418). The body must be exactly `{ sessionRef, create?: false }`; `create: true`, `summonIntent` or `runtimeIntent` is `403 peer_read_only` before any create path. |
| `GET` | `/v1/events/tail` | Scope-filtered bounded tail page from the home ledger (T-10418); `scopeRef` required. |
| `GET` | `/v1/events/page` | Node-local covering event page (T-12257); required `afterSeq` and `limit`, valid limits clamped to 200. |
| `GET` | `/v1/events/bounded-stream` | With `scopeRef`: scope-filtered bounded follow on the home ledger (T-10418). Without: bounded follow of the receiving node's own ledger (T-12432), same validation as the local route. |
| `GET` | `/v1/runs` | Scope-filtered run list on the home (T-10418). Requires `scopeRef`, supports exact `dispatchIdempotencyKey` filtering and returns `400` for unknown query keys. |
| `POST` | `/v1/federation/history/replicate` | Replicate one collective-history record. |
| `POST` | `/v1/federation/history/query` | Query collective history. |
| `POST` | `/v1/federation/history/checkpoint` | Record a history checkpoint. |
| `POST` | `/v1/federation/server-lifecycle` | Attested remote HRC restart (T-09861); advertised by the `serverLifecycle` health capability. |
| `POST` | `/v1/federation/interrupt` | Interrupt a runtime on the receiving node (T-12177). Requires `runtimeId` and drops any `node` field before local dispatch. |
| `GET` | `/v1/federation/stream` | Carried seat stream (T-13420 spec 3.4, `hrc-runtime.seat-streams`): the `GET /v1/streams/open` query and `hrc-stream/1` upgrade, answered from the home's own seats without consulting placement, so a carry is one hop. Advertised by `capabilities.streams` (the kinds served, `["pty","screen"]`). |

Forwarded session reads are dispatched `localOnly` on the home, so a
forwarded read never takes a second hop, and the three event/run routes refuse
any non-`GET` method with `403 peer_read_only`. The origin relays the bounded
stream record by record (see `hrc-runtime.bounded-lifecycle-event-observation`)
and tags forwarded answers with `x-hrc-home-node`. Health advertises the
`federatedSessionRead` capability.

Per-peer runtime batch reads, session pages/facets, event pages and unscoped bounded follows answer
only the receiving node;
they do not fan out or route to another home. Event pages keep the local
exclusive `afterSeq`, optional `ledgerIncarnationId` fence and response fields
`ledgerIncarnationId`, `head`, `rows`, `scannedThrough`. The local socket's
event-page limit remains 1,000; the peer ceiling is 200. These bounded reads
support per-node projectors without granting write or input authority: the
unscoped follow is the projector's commit wake, and the event page remains its
cursor-authoritative read.

The old federation message accept routes are deleted. Cross-node agent talk is
carried by the shared wrkq ledger; the peer surface retains placement, birth,
summon, locate, session projection, and collective-history responsibilities.

## Exact member continuity discovery

`HrcClient.readMemberContinuities(request)` calls
`POST /v1/sessions/member-continuities/read` on the Unix control socket. Supply
1–200 total selectors across `tasks`, `roleChildrenOf`, and `workstreamIds`.
Task selectors use the canonical project slug and full task token, including a
dotted subtask suffix. Role selectors match the base scope and its immediate
roles. A role-qualified selector matches its own scope. Supply `laneRef` for
one lane or omit it to include all matching lanes. A workstream selector
matches the exact workstream ID attached to that lane's current work. Each
matching owner scope and lane appears once, including stopped lanes with a
persisted current host.

`nodes` defaults to `all` and also accepts `local` or a comma-separated set
of configured node IDs. `limit` defaults to 50 and accepts integers from 1
through 200. Use the returned `nextCursor` byte-for-byte with the same
normalized selectors and node set. Each page reflects current owner state.
A peer receives a bounded request for its own ledger and cannot forward
discovery to another peer.

A page is `complete` when all selected owners answer with adequate coverage.
An older peer is `unsupported`. A responding owner may return verified rows
and report `incomplete` with `legacy_lane_unsupported` for a matching legacy
key outside exact lookup or `session_home_unresolved` when exact authority is
unknown or pending. A positively resolved foreign shadow is excluded. The walk
ends when `nextCursor` is absent, even if the last page is incomplete. Carry
coverage across every page and selector batch before treating absence as
confirmed. Start a fresh walk to refresh coverage.

Recheck the exact owner, scope and lane before using its host or work fence
for an action. Reachability for discovery provides no delivery authority or
transport. See the [member continuity contract](../architecture/contracts/member-continuity-read.yaml).

## Annotation presence discovery

`HrcClient.readSessionAnnotationPresence({ ns, laneRef?, limit?, cursor?, includeMembership? })`
calls `POST /v1/sessions/annotation-presence/read` on the Unix control socket.
Candidates are scopes with at least one non-archived lane in the local
`listSessions({ latestGeneration: true })` projection. The read checks the
requested annotation lane (default `main`) through exact home authority.
An annotation on the continuity or any of its generations counts. The
same bare-lane and legacy-lane precedence as the exact annotation read applies.
Each positive returns its scope, lane and answering node.

`limit` bounds scopes examined, defaults to 1,000 and accepts 1–1,000.
Follow `nextCursor` even when a page reports no positive items. Use the same
namespace and lane throughout the walk. The cursor carries the initial
projection cutoff and an exclusive scope key. Each page reads current state.
Use the annotation event stream to reconcile edits during a walk.

With `includeMembership: true`, the page also returns compact `membership`
for every examined scope, including scopes with only archived lanes.
`hasArchivedLane` reports whether any projected latest lane is archived.
`nonArchivedHostSessionId` is the last non-archived host in the latest-session
list's stored-lane order and is omitted for archive-only scopes. This
membership describes the entry node's projection, even when annotation home
coverage is partial. Keep the membership selector consistent across pages.

Every page reports coverage through `complete` and scope-specific `issues`.
Retain verified positives from all pages. A walk establishes namespace absence
only after reaching its last page with complete coverage on every page.
The entry node groups foreign scopes by home. An authenticated home reads
only its own ledger. A home lacking the batch route uses exact scoped reads
with bounded concurrency. An issue for one scope does not invalidate
successful reads for other scopes on that home.

## Fenced steer

`POST /v1/submissions/steer` with `fences` runs on the seat's home node. The
fence carries both `expectedHostSessionId` and `expectedGeneration`, and
`idempotencyKey` is required. `followLatest` and `freshContext` are refused.
An unfenced steer is never forwarded.

When another node is the home, the origin checks that peer's health and its
`fencedSteer` capability, then makes one `POST /v1/federation/steer` and returns
the home's status and body unchanged. It waits 30 s. The body takes exactly
`target`, `body`, `origin`, `fences`, `idempotencyKey`, `wait` and `waitFor`, so
`responseFormat` is refused for a remote seat. The receiver never forwards
again: a seat homed elsewhere is `409 stale_context` with `homeNodeId`.

The home looks the key up under the expected host session before it compares the
fence, so a repeat returns the first receipt even after the seat has rolled.
Delivery runs on its own task and does not stop when the caller hangs up.

| Answer | Meaning |
| --- | --- |
| `detail.deliveryEvidence: "not_written"` | This attempt's text never reached the harness. It says nothing about an earlier attempt. |
| `detail.keyLookup: "miss"` | Added to `not_written` once the home looked the key up: it has no earlier attempt under that key for that host session. |
| `409 peer_upgrade_required` | The home does not serve fenced steers. Nothing was sent. |
| `503 steer_outcome_unknown` | The home may have received the text and its answer was lost. Repeat with the same key. |
| `detail.reason: "steer_delivery_indeterminate"` | A repeat found an earlier attempt whose outcome HRC cannot establish, including one cut off by a restart. Further repeats answer the same and never send. |

An error proved `not_written` frees the key in the same write that records it,
so the same key can be retried and delivers once. Every other result keeps it.

Active session rows in `/v1/sessions/page` and `/v1/sessions/get` carry
`capabilities: {"fencedSteer": true}` when the answering node is the seat's home.

## Placement contract

An established binding is only:

```json
{
  "scopeRef": "agent:cody:project:hrc-runtime:task:T-07032",
  "homeNodeId": "svc",
  "createdAt": "2026-09-01T00:00:00.000Z",
  "updatedAt": "2026-09-01T00:00:00.000Z"
}
```

There is no placement epoch, birth class, establishment provenance, prior-home
field, or movement transition. A receiver that is not the established home
refuses or redirects discovery to the current home. Registry failure is never
collapsed into "unbound".

For an implicit birth designated from an unbound sender's observed runtime,
placement refusals describe the designated node as the node running the sender.
When the designation comes from a binding, they describe it as the sender's home.

Retirement is a local daemon operation, not a peer route. The authenticated old
home durably fences itself before conditionally deleting its registry row; see
[Federation ordered retirement](federation-registry-retirement.md).

## Error model

Malformed bodies return `400 invalid_request`. A missing optional capability
returns a route-appropriate `404` refusal (for example `peer_upgrade_required`
on `server-lifecycle`). Temporary authority or runtime
failures return a structured retryable refusal. Unexpected handler failures are
redacted to `500 internal_error`; tokens and request-controlled details are not
reflected.
