# 4. HTTP API on the daemon socket

The daemon's HTTP surface on its unix socket, served by `rusthrc server serve`. Every native `hrc` verb rides it
(serve.log `client: rusthrc/0.1.0`), alongside the harness broker
(`harness-broker/0.1.0`); ACP and the viewer are its other clients; the hosted kernel enters the dispatcher
in-process. 114 method+path routes at 90fd93c2 (source count, 2026-12-28: the 112 at d6b2297e plus GET
`/v1/broker-releases` and POST `/v1/seats/summon`). Since 4a0f567b the list is the seat operations table
(`server/placement/federation/seat_ops.rs#ROUTES`): the daemon serves a route only if it has a row there, and the row says
whether a request for a seat travels to its home (14), is relayed (18), stays local (47) or is not about one seat (35).
T-18565 added GET `/v1/sessions/generations` (relayed).
History: 112 at d6b2297e was the 108 at 2c2a4223 plus GET and POST
`/v1/transcript-turns`, POST `/v1/recovered-prompts` and POST `/v1/sessions/images`; the 108 were 103 at 66bcf5e0 plus POST
`/v1/participants/release`, GET and POST `/v1/sessions/revival`, POST `/v1/sessions/member-continuities/read` and
`/v1/sessions/annotation-presence/read`; the 103 were 98 at 439a7d34 plus POST `/v1/runtimes/read`,
`/v1/sessions/read` (65d0d507) and the module doors `/v1/runtimes/retire`, `/v1/seats/restart`,
`/v1/seats/force-new-session`; the 98 were 103 at 846648d8, less the seven f682cba8
retired — GET `/v1/surfaces`, `/v1/transcript-index/status`; POST `/v1/runtimes/ensure`, `/v1/runs/recover-unstarted`,
`/v1/surfaces/unbind`, `/v1/capture/recover`, `/v1/transcript-index/rebuild` — plus GET `/v1/streams/open` and POST
`/v1/participants/unpark`). This feature drives the
observation routes a consumer pages. Code: `crates/hrc-native/src/server.rs` (`dispatch_inner`,
`implemented`), `server/placement/federation/seat_ops.rs`, `server/broker/retained/needed.rs`, `server/projection/{lifecycle_events,streams}.rs`, `server/placement/federation/routing.rs`,
`server/front/proxy.rs`, `crates/hrc-store/src/events.rs`. Contract: the
`bounded-lifecycle-event-observation` record and the hrc-core event types.

## Sub-features

- `POST /v1/submissions/steer` with `waitFor: "admitted"` returns HTTP 202 after HRC
  commits the receipt. The response has `responseStage: "admitted"`, `submissionId`,
  `runId`, `runtimeId`, `hostSessionId`, and `generation`. Reusing the idempotency key
  returns the same receipt even during delivery. The default waits for the broker
  reply (`responseStage: "accepted"`); `wait: true` requests terminal
  (`responseStage: "terminal"`) and cannot be combined with admission-only mode.
  Read settlement with `GET /v1/broker-events/query?op=disposition&runtimeId=...&submissionId=...`.
  A result of `submission.indeterminate` reports an unresolved delivery. Later
  matching broker evidence takes precedence. Use `includeRetained=true` to include
  retained producer evidence. On the scratch (2026-12-07, `drive-steer-admission.txt`) the receipt came in 9 ms, the
  repeat had the same ids and `replayed: true`, and the disposition read `submission.executed`. `origin.principalRef`
  is required: name yourself. `waitFor` with `wait: true`, or any other value, is 400; on enqueue it is 422
  `unknown_field`. Failure paths: T-15450's artifacts.
- `GET /v1/health` → `{"ok":true}`.
- New since 2026-12-14, driven on the scratch 2026-12-21 (`T-17040/04-http-api/drive-new-routes.txt`):
  - `POST /v1/sessions/images` `{sessionRef, data}` (T-16986, `seat.image.put`): padded base64 of a PNG, JPEG, GIF or
    WebP up to 20 MiB, written under `<run>/images/<uuid>.<ext>` → 200 `{path, node, mediaType, bytes}` and one
    `seat.image.stored` log line; a non-image is 415 `image_type_unsupported`, no `data` is 400. Over 20 MiB is 413, a
    seat homed on a peer is forwarded (peer capability `seatImage`), an unknown home is 503 `session_home_unknown`
    (source-only). Nightly retention ages images older than 7 days (feature 7).
  - `GET /v1/transcript-turns?scopeRef=…[&limit=1..200&cursor=…]` (T-16753): `{nodeId, turns, nextCursor}`, only
    kept turns whose events are gone (empty on a fresh scratch and, on live, for a 7-day-old task); missing `scopeRef`,
    an unknown key, `limit` 0 or 201 and a foreign cursor are each 400. `POST /v1/transcript-turns` (what `hrc admin
    load-turns` posts) and `POST /v1/recovered-prompts` (`hrc admin recover-prompts`, feature 7) preview unless
    `yes: true`; `yes: "y"` and an empty `records` are 400. The socket's 0600 mode is the only authentication: the
    recovered-prompts door checks no caller (`hosting.rs` comment).
- New since 2026-12-21, driven 2026-12-28 (`T-17823/04-http-api/{drive-new-routes,drive-declarations}.txt`):
  - `GET /v1/broker-releases` (15c99fc5, T-15402): `{nodeId, observedAt, releases: [{releaseId, reasons: {<reason>:
    n}}]}`, the ASP releases this node still needs, whole or a 500; ASP deletes installed releases it does not name.
    Reasons are `running`, `revivable`, `prepared`, `not_attempted` or the held outcome. The scratch named its one ASP
    release; live named 19 (feature 7).
  - `POST /v1/seats/summon` (feature 2).
  - `POST /v1/declarations/resolve` takes a mail address's suffix as `materializationIntent: "+model=sonnet"` and returns it
    as `intent.provision` (e0829a69); an unknown key is 422 `invalid_provision_value`, and with `provision` beside it 400.
    A scope homed elsewhere that this node cannot place is 409 `foreign_seat` naming the home (9e340c4c, source-only).
- `GET /v1/events/head` → `{hrcSeq, brokerCommit}` (`{"hrcSeq":124,"brokerCommit":106}`, 2026-11-02, T-12291).
- `GET /v1/events/tail?limit=N[&beforeHrcSeq=S&ledgerIncarnationId=I][&<filters>]`: newest page in
  ascending `hrcSeq`, with `ledgerIncarnationId`, `headHrcSeq` (the global head, not the page's) and
  `truncated` (older matching rows exist). Filters: `hostSessionId`, `generation`, `scopeRef`, `laneRef`,
  `runtimeId`, `runId`, `category`, `eventKind`, `sourceRef`, and since d01da18b `fromTs`/`toTs` (inclusive) and
  `liveOnly=true|false` (`evidence_origin IS NULL`) (`crates/hrc-native/src/server/projection/lifecycle_events.rs#filters`, `crates/hrc-native/src/server/projection/lifecycle_events.rs#handle`). `afterSeq=S` is an
  exclusive lower bound that returns the newest `limit` rows above S. Live read-only on 2026-11-16: `afterSeq=head-10&limit=3`
  gave the newest three, `truncated: true`; `afterSeq=-1` 400 "afterSeq must be a safe integer greater than or equal
  to 0"; `liveOnly=x` 400 "liveOnly must be true or false"; `liveOnly=true&fromTs=…&toTs=…` stayed inside the window
  (`T-13633/04-http-api/drive-live.txt`).
  Since 84dfd19d `category` and `eventKind` each take a comma list, and with both a row passes if it matches
  **either**: `category=session&eventKind=turn.completed` returned `session.*` rows and `turn.completed` rows
  (2026-11-09, `T-12756/04-http-api/drive-extra.txt`). An empty list (`eventKind=,`, `category=,`) is 400
  "eventKind|category must name at least one value".
- A `scopeRef` read routes by the scope's home node before any validation (T-10418, `federation/routing.rs`
  `scope_of` :37): a scope homed elsewhere answers with `x-hrc-home-node: <node>` and that node's incarnation and
  head; a local one answers here with no header (live, 2026-11-02, T-12291: minisvc → `svc`, the T-12291 seat →
  none). An unresolvable home is a retryable 503 `session_home_pending|unknown|unreachable|malformed`, and `GET
  /v1/runs`, `GET /v1/sessions?scopeRef=` (b1a55f10; minisvc → `svc`, and `localOnly=true` drops the header, live
  2026-12-07), bounded-stream, `sessions/get|metadata|work|annotations` and `POST /v1/sessions/resolve` route too
  (source-only, 2026-11-02: `crates/hrc-native/src/server/placement/federation/routing.rs#scope_of`, `crates/hrc-native/src/server/placement/federation/routing.rs#route_request`). `.capabilities.federatedSessionRead` is hard-coded
  `true` (`crates/hrc-native/src/server.rs#status`). `localOnly=true` on `GET /v1/sessions/get|annotations` skips home routing on the unix
  socket: live minisvc `sessions/get` answered `x-hrc-home-node: svc` without it and no header with it
  (2026-11-09); the peer listener refuses it 403 `local_only_forbidden` (source-only: `crates/hrc-native/src/server/placement/federation/peer_listener.rs#route_request`).
- `GET /v1/events/page?afterSeq=S&limit=N[&ledgerIncarnationId=I]` (T-11441, the kernel's forward reader):
  `{ledgerIncarnationId, head, rows, scannedThrough}`, rows ascending from `afterSeq+1`; `scannedThrough` is the
  last row on a full page (`afterSeq=0&limit=5` → 5), else `head`. `afterSeq` is required, `limit` is 1..1000, a
  wrong incarnation is 409 `cursor_invalid` (2026-11-02, T-12291). It is not scope-routed, and `head` is the
  allocated sequence (`sqlite_sequence`), which can exceed the tail's `MAX(hrc_seq)` after a delete (source-only,
  2026-11-02: `crates/hrc-native/src/server/placement/federation/routing.rs#scope_of`, `crates/hrc-store/src/events.rs#Store.allocated_hrc_seq` and `crates/hrc-store/src/events.rs#Store.event_page`); equal on the drive (124/124).
- Unserved routes answer Bun's plain-text `404 Not Found` and log one serve.log line each:
  `route.not_served {method, path, servedBy: "native", reason: "not-served-natively"}` (the reason lost its
  `-no-bun-socket` suffix with e60e97a3; `crates/hrc-native/src/server/front/proxy.rs#not_served`). Driven 2026-11-02 for the retired `/v1/registrations/gc`, `/v1/bridges`,
  `/v1/launches` and the never-ported Bun routes `/v1/messages/wait`, `/v1/in-flight-input`,
  `/v1/runtimes/capture/release` (6 × 404, 6 lines), and on 2026-11-16 with the f682cba8-retired
  `/v1/transcript-index/status` too (7 × 404, 7 lines). Native 404s any unimplemented method+path, so a GET suffices.
- `GET /v1/sessions[?latestGeneration=true]`: a bare array of host sessions; `latestGeneration` keeps only each
  scope's newest generation (T-10832; one row, gen 4 `active`, 2026-11-02). `POST /v1/sessions/restart` is what
  `~/.bun/bin/hrc restart` calls (feature 2).
- Refusals (`malformed_request` 400 unless noted, 2026-11-02, T-12291): no `limit` → "limit is required"; 501 →
  "limit must be between 1 and 500"; 0 → "limit must be a safe integer greater than or equal to 1"; `generation=x`
  → "generation must be a non-negative integer"; `beforeHrcSeq` without the incarnation → "beforeHrcSeq requires
  the ledgerIncarnationId it was minted against"; a wrong incarnation → 409 `cursor_invalid` "event ledger
  incarnation is no longer current" with `detail {expectedLedgerIncarnationId, currentLedgerIncarnationId}` and no
  events. Page: 1001 → "limit must be between 1 and 1000"; no `afterSeq` → "afterSeq is required".
- `GET /v1/events?limit=N` is bounded and chunked since 02161fee: `limit=2` gave 2 lines, `limit=0` 400
  (2026-11-09). `GET /v1/runtimes?omitState=true` drops `runtimeStateJson` from every row
  (`capabilities.runtimeListOmitState: true`; no CLI flag). `GET /v1/doctor` answers the doctor rows (feature 1);
  `GET /v1/broker-stats` needs a selector (400 bare; `monitor stats` calls it, feature 3).
- `GET /v1/streams/open?scopeRef=…&laneRef=…&kind=pty|screen` is the seat stream behind `hrc seat screen` and
  `hrc-pty attach --seat` (feature 8): without an `hrc-stream/1` upgrade 400 "hrc-stream/1 upgrade is required",
  without `scopeRef` 400 "scopeRef is required" (2026-11-16), and a malformed one 400 before the upgrade check;
  `kind=pty` without `mode=read-only|take-control` is 400 "mode must be read-only or take-control" and another `kind` 409
  `stream_kind_unsupported` (2026-12-28). `GET /v1/runs` gained `acceptedSince`,
  `acceptedBefore`, `completedSince`, `open=true`, `order=updatedAt|completedAt`, and `GET /v1/runtimes` exact
  `runtimeId|scopeRef|laneRef` (source-only, 2026-11-16: d01da18b). `sessions/get|page` rows carry `home`,
  `disposition`, `dispositionAt` (feature 5).
- `GET /v1/runs` refuses an unknown filter: 400 "unknown run filter: bogus" with `detail.accepted` (03abbede;
  `localOnly` is unknown here too), and `dispatchIdempotencyKey=<key>` returned the one run of the steer above
  (cbe103a7, 2026-12-07).
- `inputPresentation=v1` on `/v1/events/tail` and bounded-stream (ccfebf45) needs exact `scopeRef`, `laneRef`,
  `hostSessionId` and `generation` (400 without); the scratch answered `inputPresentation {version: v1, coverage:
  complete}` and per-row kinds `startup`, `startup_echo`, `admission`, `executed` and, for a steer taken into a running
  turn, `absorbed` on the `broker.submission.milestone` row (2026-12-14, `drive-absorbed-annotation.txt`). Only Claude
  seats are decorated. Since b7a50b3f and 8a091943 a steer absorbed into a turn Claude started itself, and a later
  native turn carrying the launch run's id, read `complete` instead of `partial` (source-only: both need a prompt
  typed in the pane). It is safe on live since b22b74d6 pinned its ledger reads to the per-invocation index (T-15945:
  no slow statement for them after max3 took that build on 2026-12-13; ACP's mobile timeline sends it).
- `lastActivityAt` on `GET /v1/sessions/page` (and its order) ignores an annotation delete since 2c2a4223: a `put`
  moved it, the `delete` 2 s later did not (2026-12-14, `drive-absorbed-annotation.txt`).
- A tail or bounded-stream read with both `hostSessionId` and `generation` uses the generation index (3f9e0e6a); pass
  both with `scopeRef` when you want one generation, since a scope-only read that filters rows out can walk the
  seat's history (source-only).
- More batch reads (2026-12-07, `drive-new-routes.txt`): `POST /v1/sessions/member-continuities/read {tasks?,
  roleChildrenOf?, workstreamIds?, nodes?, limit?, cursor?}` → `{items, complete, peerStatus}` (`{}` is 400 "provide 1
  to 200 member selector entries"; an unknown top-level field is ignored), and `POST
  /v1/sessions/annotation-presence/read {ns, laneRef?, limit?, cursor?, includeMembership?}` → `{items, issues,
  complete, nextCursor, membership}` (`limit` counts scopes examined, so an empty page can have a cursor).
- `GET|POST /v1/sessions/revival` is driven in feature 2; `{}` is 400 there, because it parses the body before the
  caller check. `POST /v1/participants/release {}` is 403 `server_lifecycle_refused`, `refusal: credential_missing`
  (feature 7).
- Batch reads, POST but non-mutating and served locally (not scope-routed): `POST /v1/runtimes/read {scopeRefs?,
  runtimeIds?, hostSessionIds?, omitState?, all?}` → `{runtimes: […]}` (an unknown id is simply absent; `{}` → 400
  "provide between 1 and 500 scopeRefs and runtimeIds in total"; `omitState: true` drops `runtimeStateJson`), and
  `POST /v1/sessions/read {hostSessionIds? | seats?, updatedSince?, cursor?, limit? 1..200}` → `{items, nextCursor}`
  (`limit: 1` returned one item and a cursor; an unknown field → 400 "unknown field: bogus"; a missing hsid is an
  item with `error.code not_found`, live), 2026-11-30, `T-14885/04-http-api/drive-new-routes.txt`. The peer
  listener serves `POST /v1/runtimes/read` too (31927 calls, 0 errors in 7 days on max3, feature 5).
- The module doors `POST /v1/runtimes/retire` (`agent:seat-retirement`), `/v1/seats/restart` and
  `/v1/seats/force-new-session` (`agent:seat-restart`), and since 7910b776 `/v1/sessions/restart`, refuse every
  other caller before parsing the body: 403 `not_authorized` "only <principal> (<scope>) may <action>; caller
  anonymous is not authorized", one `server.lifecycle.refused` serve.log line each (4 of 4 anonymous `{}` on the
  scratch, 2026-11-30). Never forge `x-hrc-principal-ref` to get past them.
- A `GET /v1/broker-events?follow=true&runtimeId&invocationId&generation&afterSeq` open when the daemon stops ends
  with `{"type":"daemon_stopping"}` and a clean close (e395cf4e); a lifecycle `/v1/events?follow=true` open at the
  same stop ends on its last row with no such line (both at `hv scratch down`, 2026-11-30, `follow-*.ndjson`).
- Not driven here: `/v1/events/bounded-stream` (the forward stream), the write routes (driven through the CLI in
  features 2, 3 and 7), the federation peer routes (TCP listener, not this socket).

## How to get to it

`curl --unix-socket <socket> http://hrc/<route>`. Scratch socket (native by default): `/tmp/hv/<task>/run/hrc.sock`.
Live socket (read-only routes only): `~/praesidium/var/run/hrc/hrc.sock`, also rusthrc.

## Driving it

```bash
S=/tmp/hv/<task>/run/hrc.sock
curl -s --unix-socket $S http://hrc/v1/health
curl -s --unix-socket $S 'http://hrc/v1/events/tail?limit=3' | jq -c '{seqs: [.events[].hrcSeq], ledgerIncarnationId, headHrcSeq, truncated}'
INC=<ledgerIncarnationId>; OLD=<oldest hrcSeq on that page>
curl -s --unix-socket $S "http://hrc/v1/events/tail?limit=3&beforeHrcSeq=$OLD&ledgerIncarnationId=$INC" | jq -c '{seqs: [.events[].hrcSeq], headHrcSeq, truncated}'
curl -s --unix-socket $S "http://hrc/v1/events/tail?limit=500&beforeHrcSeq=4&ledgerIncarnationId=$INC" | jq -c '{seqs: [.events[].hrcSeq], truncated}'   # [1,2,3], false
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?limit=501'                                       # 400
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?limit=0'                                         # 400
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?'                                                # 400 limit is required
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?limit=3&generation=x'                            # 400
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?limit=3&beforeHrcSeq=10'                         # 400
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/tail?limit=3&beforeHrcSeq=10&ledgerIncarnationId=bogus'  # 409
curl -s --unix-socket $S 'http://hrc/v1/events/tail?limit=50&eventKind=turn.completed' | jq -c '{truncated, rows: [.events[] | {hrcSeq, runId}]}'
curl -s --unix-socket $S http://hrc/v1/events/head
curl -s --unix-socket $S 'http://hrc/v1/sessions?latestGeneration=true' | jq -c '[.[] | {hostSessionId, generation, status}]'
curl -s --unix-socket $S 'http://hrc/v1/events/page?afterSeq=0&limit=5' | jq -c '{ledgerIncarnationId, head, scannedThrough, n: (.rows|length)}'
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/page?afterSeq=0&limit=1001'      # 400
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/page?limit=5'                    # 400 afterSeq is required
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/events/page?afterSeq=0&limit=5&ledgerIncarnationId=bogus'   # 409
for p in /v1/registrations/gc /v1/bridges /v1/launches /v1/messages/wait /v1/in-flight-input /v1/runtimes/capture/release; do curl -s -o /dev/null -w "$p %{http_code}\n" --unix-socket $S http://hrc$p; done   # 404
grep -o 'route.not_served[^}]*}' /tmp/hv/<task>/serve.log; grep -o '"event":"server.listening"[^}]*}' /tmp/hv/<task>/serve.log
SR=agent:tabularasa:project:hrc-runtime:task:hvprobe/lane:main; PNG=<base64 of any small PNG>
curl -s -w ' http=%{http_code}' --unix-socket $S -X POST -H 'content-type: application/json' -d "{\"sessionRef\":\"$SR\",\"data\":\"$PNG\"}" http://hrc/v1/sessions/images   # 200 {path,node,mediaType,bytes}
curl -s -w ' http=%{http_code}' --unix-socket $S -X POST -H 'content-type: application/json' -d "{\"sessionRef\":\"$SR\",\"data\":\"$(printf hi | base64)\"}" http://hrc/v1/sessions/images   # 415
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/transcript-turns?scopeRef=agent:tabularasa:project:hrc-runtime:task:hvprobe'   # {nodeId, turns: [], nextCursor: null}
curl -s -w ' http=%{http_code}' --unix-socket $S 'http://hrc/v1/transcript-turns?scopeRef=x&bogus=1'   # 400 unknown field
curl -s -w ' http=%{http_code}' --unix-socket $S -X POST -H 'content-type: application/json' -d '{"records":[]}' http://hrc/v1/recovered-prompts   # 400
curl -s --unix-socket $S http://hrc/v1/broker-releases | jq -c '.releases'   # the scratch's one ASP release, with reasons
L=~/praesidium/var/run/hrc/hrc.sock    # live, read-only: remote-homed scope vs local control
curl -s -D- -o /dev/null --unix-socket $L 'http://hrc/v1/events/tail?limit=1&scopeRef=agent:mable:project:hrc-runtime:task:minisvc' | grep -iE '^HTTP|x-hrc-home-node'
curl -s -D- -o /dev/null --unix-socket $L 'http://hrc/v1/events/tail?limit=1&scopeRef=agent:clod:project:hrc-runtime:task:<task>' | grep -iE '^HTTP|x-hrc-home-node'
```

## Gotchas

- **`/v1/sessions/by-host/hrc-sweep-summary` answers without `identity`** (since 4b31f208; it was a 500). Live: 200,
  `scopeRef system:hrc/sweep`; a fresh scratch answers 404 `unknown_host_session` until a `runtime sweep --yes`
  creates the row, then 200 with no `identity` key (2026-11-23: live in `04-http-api/drive-extra.txt`, scratch in
  `02-runtime-lifecycle/drive-extra.txt`).
- **`GET /v1/broker-events/query` takes only `op=unique-submission-after|disposition`** since e7094822 (T-13692):
  `op=input-accepted` answers 400 "op must be one of unique-submission-after, disposition"; POST is 404
  (2026-11-23, `04-http-api/drive-extra.txt`).
- The host part of the URL is ignored; `http://hrc/…` is a convention, not a name that must resolve.
- **A retired route and an un-ported Bun route look the same on the wire.** Both are the bare plain-text 404;
  only serve.log's `route.not_served` line (native, no Bun socket) says a route was unserved rather than handled
  with a 404. Grade unserved routes by that line, and count lines per path (2026-11-02, T-12291).
- `/v1/federation/health` on the unix socket is a plain-text 404 too (peer routes live on the federation TCP
  listener; read federation health through `~/.bun/bin/hrc doctor`, feature 5). A routed `scopeRef` read carries the home's
  incarnation and head (2026-10-19: svc head 123941 vs max3's 3035766, T-11363); don't page it with the local one.
- **`turn.completed` is per turn, not per HRC run.** A turn the broker takes without an HRC dispatch (typed
  in the pane, a participant's own prompt) has no `runId` since e822f2a9 (T-11306), so "one per run" holds
  only when every turn came through `start`/`send`/`turn` (source-read; the five rows read on 2026-11-02 all carried a runId).
- **An `eventKind` page of exactly `limit` rows is not the total.** On 2026-11-02 `limit=5&eventKind=turn.completed`
  returned 5 distinct runIds while the scratch had 7 (`hrc_events.tsv`); read `truncated` before counting.
- `/v1/sessions` is a bare array; `.sessions` on it is a jq error.
- **Which daemon answered:** read serve.log's `server.listening {owner: "rusthrc", role: "native"}` (no
  `bunSocket` since e60e97a3) and the per-request `http.request … servedBy: "native"` (2026-11-02, T-12291). `.api.listenSocketPath ==
  .api.socketPath` is hard-coded on native (`crates/hrc-native/src/server.rs#status`) and proves nothing. Every non-stream request is
  logged now, with `caller` (from `x-praesidium-caller`, `unknown` for curl) beside `client` (the user-agent).
  The six unserved-route lines log `http.request … route: "unmatched"` too (2026-11-09). A handler the client
  abandoned logs `http.request` status 499 `code: client_cancelled` (cfa24abd; 1 live line, `/v1/status`), and a body
  that takes 1 s or more to flush, or is cut short, logs `http.response.slow {bodyMs, bytes, outcome}`: a
  `--limit-rate 20000` read of `/v1/events?fromSeq=1` (124 KB) logged `outcome: end, bodyMs 5728`, and `-m 1` logged
  `outcome: cancel` (scratch, 2026-11-30, `drive-request-log.txt`; live had 4, `/v1/events/page` `error` ×3). Count
  requests by `http.request`, and expect 499s among them.
- `headHrcSeq` stays the global head on a history page (124 on every page on 2026-11-02; 59 on T-10297, 46 on
  T-11363); bound your paging by `truncated`, not by `headHrcSeq`.

## Proven when

Paging backwards from the newest page with the returned incarnation walks contiguous, ascending pages to
`truncated: false` at `hrcSeq` 1; the tail refusals answer 400 (limit missing/0/501, bad generation, beforeHrcSeq
without incarnation) and 409 `cursor_invalid` with the documented strings; an `eventKind` filter returns only that
kind, one `turn.completed` per run the scratch drove when `truncated` is false; `/v1/events/page` answers from
`afterSeq` with its own 400/409 refusals; retired and never-ported routes are 404 with one `route.not_served` line
each; serve.log shows `owner rusthrc`; on live a remote-homed scope's tail carries `x-hrc-home-node` and the local
control does not; the batch reads answer their 400s and `omitState`/`nextCursor` shapes; the module doors refuse an
anonymous caller 403; a broker-events follow ends `daemon_stopping` at scratch down.

Driven 2026-12-28 (T-17823 upkeep) on a native scratch (release-20261227050647312-72593, 90fd93c2), scratch `t-17823`: 176 rows paged back from
`hrcSeq` 177 to 1 with none missing; nine `turn.completed`, one per run; the tail and page refusals; seven unserved routes,
seven `route.not_served` lines; images, transcript-turns, recovered-prompts, broker-releases, declarations; the batch
reads; the four module doors 403; both follows at `down` (`daemon_stopping` on broker-events, lifecycle ends on its last
row); live read-only for the routed tail (`x-hrc-home-node: svc`, none on the local control) and broker-releases:
`~/praesidium/var/wrkq-artifacts/T-17823/{04-http-api,evidence/t-17823}`.
