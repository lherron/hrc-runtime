# 2. Runtime lifecycle

Births, reads and ends a managed runtime for a scope, and carries its conversation across ends. Code: CLI
`crates/hrc-cli/src/launch/entry.rs` and `launch.rs` (start, resume), `preview.rs` (`--dry-run`), `commands.rs`
(show, ls, `runtime list|inspect|status|capture|terminate`, `session resolve|meta get`, peek),
`commands/sessions.rs` (`session list|get`), `commands/messaging.rs` (send, summon, restart); daemon
`crates/hrc-native/src/server.rs` (routes), `server/turns/{control,resume,restart,io,input}.rs` (terminate, resume,
restart, capture, send) and `server/broker/{broker,start,hrcpty}.rs` (births, hrc-pty seats).
`session meta set|clear` and `session retitle` are native (`crates/hrc-cli/src/commands/sessions.rs`). Docs:
`docs/cli-reference.md` (handles, run/start/attach). Seat handoffs and seat work: CLI
`hrc handoff …`, `hrc seat work …` (native; grammar in `crates/hrc-cli/surface.json`), routes `/v1/seat-handoffs…`, `/v1/sessions/work`.

## Sub-features

- `~/.bun/bin/hrc start <scope> [-p <prompt>] [--dry-run] [--json]`: births through aspd and the harness broker. `--dry-run
  --json` is a daemon preview (`POST /v1/previews/run`, no side effects): `{preview: {selection {harness
  claude-hrcpty, model, provenance}, execution {recipeId claude-code, driver claude-code-hrcpty, protocol
  harness-broker/0.2, hosting {executionTransport pty, terminalRequired true, terminalHost hrcpty,
  processExecution supervisor-process}}}}` for tabularasa (model `opus[1m]`, 2026-11-16). The
  live answer is `{sessionRef, hostSessionId, created, runtime, follow}`; `runId`, `runtimeId`, `generation`,
  `startIdentity.invocationId`, `observation` and `stage: accepted` sit under `.runtime`. `--wait
  started|completed` waits past `accepted`; `completed` sends `turnPolicy: guarded` with a 6 h client bound, and an
  unwaited `start -p` turn is open (source-only, 2026-11-16: `crates/hrc-cli/src/launch.rs#execute_start`, 9e2ae5d0).
- `~/.bun/bin/hrc show <selector> [--json]`: resolves runtime, then host session, then message; prints `kind`. For a
  runtime the fields are top-level (`status`, `transport`, …).
- `~/.bun/bin/hrc runtime list --json` (a bare array of non-terminated runtimes; `--all` adds terminated ones), `~/.bun/bin/hrc runtime inspect <id> --json`
  (`{hrc, broker}`; `.hrc.contextReading {turnId, usedTokens, windowTokens, model {id, source}, observedAt}` after
  a turn that reported usage, else `null`), `~/.bun/bin/hrc session list --json`.
  Successfully started broker runtimes can also carry `execution` with the launch harness,
  model, reasoning effort and effort applicability. A null effort with `effortApplies: true`
  represents an unknown value for an applicable setting. A false applicability marks a model
  without the setting; `effortApplies` can also be `null` (live antigravity seats). Runtimes born before cf1b1400 and
  externally owned participant runtimes omit `execution`, and `runtime status` never shows it. tabularasa reads
  `{claude-hrcpty, opus[1m], null, true}` (2026-12-07).
- `~/.bun/bin/hrc ls <runtimes|sessions|messages> [--json]`: the inventory by noun; without one, "error: missing required
  argument 'noun'", rc 2 (2026-11-16).
- `~/.bun/bin/hrc runtime status <target> [--json]`: lifecycle plus the broker's capture snapshot (`capture.state`,
  `deferredCount`, `blockedUnknown[]`): `open`, 0, 0 on 2026-11-02; `open`, 0, 1 on 2026-11-09 and 2026-11-16, the one entry
  `{nativeType: "session-owner", family: "diagnostic", loadBearing: false, count: 3, message: "Unknown Claude
  transcript row type: session-owner"}` (Gotchas). On 2026-11-23, two: `session-owner` (3) and `data-flow-records` (4);
  on 2026-11-30 `data-flow-records` (2) and `session-owner` (1); on 2026-12-07 and 2026-12-14 only `api-request-route` (3).
  With nothing unknown the key is absent, not `[]` (`{state: open, deferredCount: 0}`, Claude Code 2.1.358, 2026-12-28).
- `~/.bun/bin/hrc session resolve --scope <scopeRef> [--json]`: `found`, `created: false`, `generation`, `hostSessionId`;
  `--create` makes one: `--lane lane:probe --create` answered `created: true`, rc 0 on 2026-11-23 (a 500 before
  a7194de1) and stores the continuity as bare `probe`; since 4ff43e87 (T-14440, closed) `session get <hostSessionId>`
  reads it back as `laneRef: lane:probe`, rc 0, and live prefixed-lane sessions read 3 of 3 (2026-11-30,
  `T-14885/02-runtime-lifecycle/drive-extra.txt`; `unknown continuity`, rc 2 on 2026-11-23). `~/.bun/bin/hrc session get <hostSessionId> --live --json`: `{session, runtimes}`.
  `~/.bun/bin/hrc session meta get <target> --json`: `{metadata, metadataSources}`, empty on a fresh scope.
- `~/.bun/bin/hrc runtime capture <runtimeId>`: the screen text, rc 0, on an hrcpty seat (substrate capture). A runtime with
  no pane refuses "cannot capture a non-interactive runtime; use the runtime event stream instead" (source-only,
  2026-11-02: `crates/hrc-native/src/server/turns/io.rs#capture`).
- `~/.bun/bin/hrc peek <target> [--lines N]`: the live screen tail; works on hrcpty though its help says "tmux pane".
- `~/.bun/bin/hrc send <target> <text> [--no-enter] [--json]`: literal input; works on hrcpty though its help says "live tmux
  runtime". No envelope or obligation, but a submitting send answers `{delivered, runId, status: started}` and its
  turn is in `hrc_events`. `--no-enter` is held by the daemon, not typed (Gotchas). `--idempotency-key` replays a
  retry (source-only, 2026-11-02: `crates/hrc-native/src/server/turns/input.rs`).
- `~/.bun/bin/hrc summon <target> --json`: ensure-target; on an existing scope `state: bound` and `lastAppliedIntentJson`,
  no birth.
- `~/.bun/bin/hrc runtime terminate <id> [--reason R] [--drop-continuation]`: ends the runtime and keeps an idle hrcpty
  seat's continuation (`droppedContinuation: false`); a seat with an active HRC-launched run drops it by default
  (source-only, 2026-11-16: `crates/hrc-native/src/server/turns/control.rs#terminate_runtime`). The reason is stored but not shown (Gotchas).
  Terminate is idempotent since 2df74cc2: a repeat on a terminated runtime answers the same `ok: true` JSON, rc 0,
  and writes no second `runtime.terminated` (1 row, the first reason, 2026-11-16; again 2026-11-30).
  Since f59abad4 (T-14633) a seat the broker reports turn-active is refused: `hrc: [runtime_busy] seat is
  turn-active; not terminated` with `{runtimeId, seatState, turnId}`, rc 1, nothing changed; `--force` (body
  `force: true`; a non-boolean is 400 "force must be a boolean") terminates it, and because the runtime then has an
  active run the continuation drops by default (`droppedContinuation: true`; pass `--no-drop-continuation` to keep
  it). The forced runtime stayed `terminated` in `runtime list --all` and `monitor show` for 20 s while its turn's
  broker events would still have been arriving (a291d496), 2026-11-30, `drive-busy-terminate.txt`.
  Since a8fc5013 a drop on a runtime a later runtime of the same host session superseded keeps the continuation:
  `terminate <predecessor> --drop-continuation` answered `droppedContinuation: false`, `warning: "continuation kept: a
  later runtime on this host session owns it"`, and the session row kept its continuation; the control (the forced
  busy terminate of a runtime nothing superseded) dropped it (2026-11-30, `drive-successor-continuation.txt`). Since
  72a1b3a1 the later runtime counts only if its birth was not refused and it is live, has started a turn or applied a
  non-Codex continuation (source-only: `crates/hrc-native/src/server/turns/control.rs`). A
  `start` on a scope whose runtime terminated idle re-births on the same host session and generation.
- `~/.bun/bin/hrc resume <scope> [--no-attach] [-p <prompt>]`: re-births from the stored continuation into a new host session
  and generation (`{sessionRef, hostSessionId, priorHostSessionId, continuation, runtime}`). A live seat refuses
  `resume_runtime_live`, rc 1. **An explicit model lasts one start** (57c32cd4, bac2045a): `start '<scope>+model=sonnet'`
  ran `sonnet`, and after an idle terminate a plain `resume` ran the profile's `opus[1m]` and still recalled the
  earlier word; only the harness and provider stay pinned (2026-12-07, `drive-model-revival.txt`).
- `GET /v1/sessions/generations?scopeRef=S&laneRef=main&limit=20&before=G` (T-18565; no CLI verb) lists a seat's
  generations, newest first, and travels to the seat's home. `canResume` is true for at most one generation per
  conversation (provider, kind and key): the newest that took a turn. Otherwise `reason` says why not. `continues` names
  the session whose conversation a generation was started with; `priorHostSessionId` doesn't, because fresh restarts set it
  too. `context` is the last reading, kept after the runtime ended. "Took a turn" is a started run or a kept transcript
  turn, because runs are pruned and kept turns are not. A page is a fixed number of indexed statements (32 ms for the
  slowest of 10,360 generations from max3's store, debug build, 2027-01-01). A home without an answer is 503
  `seat_home_unreachable`, and one that is too old is 409 `peer_upgrade_required`.
- `GET|POST /v1/sessions/revival` (febf81fc; no CLI verb) revives one exact reaped generation. GET
  `?hostSessionId=H&expectedGeneration=G`: a live seat is `state: unavailable, reason: runtime_live`; after an idle
  terminate `state: reaped, canContinue: true, canRecap: true`. POST `{hostSessionId, expectedGeneration, requestId,
  mode: "continue"}` answered `outcome: started` at G+1; the same body again gave the same runtime, and the same
  `requestId` with another generation is 409 `idempotency_key_conflict`. `mode: "recap"` admits only
  `agent:seat-restart` (403 anonymous) (2026-12-07, again 2026-12-14, `drive-model-revival.txt`). Since 0a4ba4e0, when
  ASP refuses the profile's model under the predecessor's harness, the birth is retried once with the predecessor's
  model, provider and effort, and a compile rejection settles the revival `refused` with ASP's reason in the message
  (source-only: it needs a profile that changed provider).
- `mode: "replace"` on `GET|POST /v1/sessions/revival` (T-18565) ends a seat's live session and continues an earlier one
  on the same seat as a new generation. It admits only `agent:seat-restart` and travels to the seat's home. The request is
  recorded before anything is told to stop, so `refused` always means that nothing was touched. The old session counts as
  ended only when its recorded broker and supervisor processes are gone; until then the outcome is `unknown` with
  `stop_unconfirmed`, and the seat gets no successor. A read settles an attempt that no longer runs from evidence only.
  In `session_revivals`, `start_retry` is this mode's `start_failed`. The resumed conversation gets one note about what
  ran in between (`materialization.sessionNote`), which never enters the stored intent.
  `started` waits until the harness reports the conversation (`continuation.updated`) or has lived for 10 seconds: Claude
  starts without a conversation it no longer has and exits about 3 seconds later, which is `harness_exited`.
- Tool policy (0cbf0d35, a9ab06b1; HTTP only, `+tools=` is `UNKNOWN_PROVISION_KEY`): `POST /v1/turns` with
  `runtimeIntent.provision.tools: "none"` on a seat born without it is 409 `provision_tools_mismatch`
  (`deliveryEvidence: not_written`, no new run), and literal input with `tools` is 400 (2026-12-07,
  `drive-tools-policy.txt`).
- A Codex seat (`tabularasasol@hrc-runtime:<slug>`, codex-hrcpty, `jsonrpc-stdio` under an hrcpty supervisor) starts
  with no viewer process since 3b2f33ab. The first `hrc seat screen` brings the TUI up (`Resuming session…`, then the
  rendered turn); the seat runs turns, terminates and resumes without it (`CODEX`, `CTWO`, resume `CODEX,CTWO`,
  2026-12-14, `drive-codex.txt`). A stream that finds no screen closes `no_screen`, not `runtime_ended` (a626b698;
  source-only).
- `runtime capture` and `peek` are not activity since ebed43b1: `last_activity_at` did not move after either, and a
  `send` moved it (2026-12-07).
- `~/.bun/bin/hrc restart <scope> [--force] [--json]` (`POST /v1/sessions/restart`). **Since 7910b776 (T-14514) the
  door admits only `agent:seat-restart` and the operator** (`x-hrc-principal-ref: agent:lance`, which `hrc restart`
  sends only when `HRC_RUNTIME_ID` is unset). From an agent seat, `hv run` keeps that variable, so every restart leg
  answers `ok: false, code: not_authorized` "only agent:seat-restart (agent:seat-restart:project:hrc-runtime) may
  restart a session; caller anonymous is not authorized", rc 1, before any busy probe (2026-11-30, busy and idle
  seat). Never strip the runtime env or hand-set the header to pass it: the success, busy and `provision` legs
  below are `needs operator` (an operator shell outside any HRC runtime). The module-only doors
  `POST /v1/seats/restart`, `/v1/seats/force-new-session` and `/v1/runtimes/retire` refuse anonymous callers the
  same way, 403 (feature 4). Seats restart through the seat-restart module (`prae seat restart`). As last driven
  (2026-11-23 and earlier): it archives the host session, births
  generation+1 with no continuation (`{ok, priorHostSessionId, hostSessionId, generation, launch: {status,
  runtimeId}}`) and terminates the old runtime. A seat that is not idle is refused `ok: false`, `code:
  runtime_busy` ("seat is turn-active; not restarted" on 2026-11-02), rc 1, nothing changed; a seat it cannot probe is refused
  `seat_unobservable` (source-only, 2026-11-02: `crates/hrc-native/src/server/turns/restart.rs#assert_idle` at 4b31f208);
  `--force` skips the check. Native replays no `initialPrompt` and answers at launch (source-only, 2026-11-02:
  `crates/hrc-native/src/server/broker/broker.rs#prepare_dispatch`, `crates/hrc-native/src/server/turns/restart.rs#rotate_and_launch`); the historical Bun replay is outside the native scratch surface. Not `restartme` and not `server restart`.
  Since 5f13a397 (T-13969) `POST /v1/sessions/restart` also takes `provision: {model?, reasoning_effort?}`, HTTP only
  (`hrc restart` sends none): another key, an effort outside low|medium|high|xhigh or a non-object answers 400
  `malformed_request` and nothing changes; an accepted override answers `summonDirectives` beside `launch` and the
  successor runs that model (`◇ Sonnet` in its TUI, 2026-11-23,
  `T-14430/02-runtime-lifecycle/drive-extra.txt`). Since 57c32cd4 a later plain restart goes back to the profile
  (it kept the override before). The module's cold restart with `provision` starts from the predecessor's applied
  execution and refuses 409 when that is missing or changed (9f424df7), and Force New Session is fenced to its exact
  successor (7298e9c5) (all source-only, 2026-12-07: `crates/hrc-native/src/server/turns/restart.rs`).
- `POST /v1/terminate` with an `x-hrc-lifecycle-*` header checks operator authority: from a caller that is not
  the runtime's seat it answers 403 `server_lifecycle_refused` "only mable@<project>:primary or the runtime's own
  seat may terminate a runtime …" (`refusal: credential_missing`), nothing terminated (2026-11-09, T-12756). The
  CLI's `runtime terminate` sends no lifecycle header, so its drive is unaffected.
- `~/.bun/bin/hrc handoff create --scope <seat> -t <title> --body-file <f>` → `{id H-…, state pending, etag 1}`;
  `handoff list [--scope] [--all]`, `handoff get <id>`, `handoff acknowledge <id> --if-match <etag> --note <n>`
  (`--note` is required, rc 2 without; a stale etag is `[handoff_stale]`, rc 1). `seat work get <scope>` →
  `{kind, work {kind none|task}, workEtag}`; `seat work set <scope> --task T|--workstream W|--none --if-match <n>`,
  stale etag `[stale_seat_work] work etag changed`, rc 1. Since aef5a510 a second `create` in the same generation
  replaces the seat's own pending handoff: the answer has `replaced {id, title}` and the old row reads `acknowledged`,
  "Replaced by H-… before a successor read it". One left by an earlier generation is refused `[handoff_pending]`, rc 1,
  naming its id, etag, title and the acknowledge command. `get` and `acknowledge` take an id prefix of at least 8 hex
  digits (7 is `handoff_not_found`); two matches are `handoff_ambiguous` (source-only). `GET /v1/seat-handoffs/get`
  with another seat's `scopeRef` is 400 (2026-12-28, `T-17823/02-runtime-lifecycle/drive-handoffs.txt`). Each write lands as `session.handoff.changed` /
  `session.work.changed` in `hrc_events` (2026-11-09, `T-12756/02-runtime-lifecycle/drive-handoff-seat.txt`).
- A start or turn on a host session a rotation retired is refused 409 `stale_context` (`reason:
  host_session_retired`), and a resume whose harness differs from the carried continuation 409
  `continuation_harness_mismatch` (source-only, 2026-11-09: 846648d8, `crates/hrc-native/src/server/broker/broker.rs#require_active_host`,
  `crates/hrc-native/src/server/broker/compile.rs#continuation_gate`; the CLI's `send`/`turn` take no `host:` selector to reach it).
- Birth JSON strings of 4096 bytes or more (`runtime_operations.preparation_json`, broker projections, participant
  graphs) are stored once by content hash since 66c657f2 (migration 0137): the row holds a `{"$hrcPayload":
  "sha256:…"}` stub, the body sits in `payloads`, `payload_refs` ties it to the runtime. A birth with a 7 KB `-p`
  wrote 1 payload (7078 bytes) and 1 ref, `monitor events` showed the prompt text with 0 stubs; a 7 KB prompt sent
  to a warm seat stored none (2026-11-30, `drive-payloads.txt`).
- `~/.bun/bin/hrc seat screen <scope> [--lane L] [--styled]`: JSON lines `{text, cursor, cols, rows, screen}` of the seat's
  current screen, a read-only alternative to `peek` that ends on close (`timeout 4` → rc 124 after one line on
  2026-11-16); an unknown seat is `unknown_seat (HTTP 409)`, rc 2 (`T-13633/09-new-verbs/drive.txt`).
- `~/.bun/bin/hrc session annotation list|put|delete|act <target>`: seat and generation annotations (`--ns`, `--kind`,
  `--id`, `--subject seat|generation`, `--expect-*` fences). `list` on a fresh scope answered `{annotations: []}`,
  rc 0 (2026-11-16); the writes are not driven.
- New birth refusals (source-only, 2026-11-16): `cwd_missing` (`crates/hrc-native/src/server/broker/compile.rs#require_cwd`), aspd errors as 422
  `aspd_refused` / `aspd_compile_rejected` (7c58dede). Live task births get `SCRATCH=var/scratch/<project>/<task>`;
  an hv scratch birth gets none (its root is not named `hrc`, `crates/hrc-native/src/server/broker/dispatch_env.rs#scratch_dir`).
- `~/.bun/bin/hrc start <scope> --force-restart -p …` (58b5977b, T-16730): ends the live runtime, even mid-turn, and
  births a fresh one on the same host session and generation that resumes the conversation. The old runtime's
  `runtime.terminated` reads `{reason: "replaced by a forced restart", source: "force-restart", droppedContinuation:
  false}`; the busy check is only in the terminate door. A plain `start` (or `--no-viewer`) on a live seat exits 0
  and returns the same `runtimeId` ("a live runtime keeps its own presentation"). Driven 2026-12-21 on a scratch:
  generation 2 `rt-cee94744` replaced by `rt-338e9b7d`, which answered `FR`
  (`T-17040/02-runtime-lifecycle/drive.txt`).
- Every birth records the selection ASP launched, and stored intents (`sessions.last_applied_intent_json`) no longer
  carry `initialPrompt` or `attachments` (764e419f): the scratch's three intents held only `placement`, `harness`,
  `execution`, `provision` (and `summonDirectives` on the `+model` seat) (2026-12-21; no older-release control).
- **A Claude seat reaped before its first turn has nothing to resume** (d7964c25; Codex already worked this way). A
  promptless `start`, then `terminate`, leaves `sessions.continuation_json` null: revival reads `canContinue: false,
  continueReason: no_resumable_continuation`, `resume` refuses with that code, rc 1, and `start -p` births a fresh seat on
  the same generation that answers. The control seats that ran a turn hold a key (2026-12-28, `drive-never-turned.txt`).
- `POST /v1/seats/summon` (cdfe1b7a, T-17118) is the kernel's `seat.summon` over HTTP: `{session_ref, request_id, body?,
  fresh?, continuation?: "resume", provision?, images?, …}` → `{session_ref, host_session_id, runtime_id, status,
  replayed, hrc}`. On a scratch only the resume leg can run: it resumed a reaped seat at generation 2, which recalled
  `COLD`; a live seat is 409 `resume_runtime_live`, one with no conversation 409 `no_resumable_continuation`. A fresh
  summon needs federation: 503 `runtime_unavailable` "exact-scope provisioning requires federation configuration".
  An unknown or missing field, a handle instead of a full session ref, `fresh` with `continuation`, and images without a
  body are 400 `invalid_input` (2026-12-28, `drive-summon-door.txt`).
- A `+key=value` suffix has one parser for the CLI, the declaration door and summon (`hrc_common::directives`,
  e0829a69). `start '<scope>+…' --dry-run` refuses rc 1 with `AMBIGUOUS_DIRECTIVE` (a key twice), `DENIED_PROVISION_KEY`
  (`yolo`, `sandbox`), `UNKNOWN_PROVISION_KEY` or `INVALID_PROVISION_VALUE` (2026-12-28, `drive-directives.txt`).
- `runtime terminate|capture` and `session rotate|drop-continuation` find a seat on any node by its scope (ede093b1):
  live `runtime capture mable@hrc-runtime:minisvc` printed svc's screen, rc 0 (2026-12-28; feature 5). An `rt-` id
  carries no scope and stays local.
- A birth's scratch folder is made on its own thread with a 5 s limit; past it the start goes on and logs
  `broker.scratch_dir_failed` (cb23154d, source-only).
- Not driven here: `start --new-session|--app-server-viewer|--on-conflict`,
  `~/.bun/bin/hrc run` (feature 8 covers attach), `~/.bun/bin/hrc restartme`, `session rotate`, `session drop-continuation`, `runtime
  interrupt`, and the native metadata writes `session meta set|clear`, `session retitle`.

## How to get to it

`hv scratch up --name <task>` (native by default), then every verb through `hv run <task> -- ~/.bun/bin/hrc …`. Birth the
blank agent `tabularasa@hrc-runtime:<slug>` (claude via `claude-hrcpty`, no spaces) with a one-word prompt.

## Driving it

```bash
T=tabularasa@hrc-runtime:hvprobe
hv run <task> -- ~/.bun/bin/hrc start $T --dry-run --json | jq -c '{h: .preview.selection.harness, ex: .preview.execution|{recipeId,driver,protocol,hosting}}'
hv run <task> -- ~/.bun/bin/hrc start $T -p "Reply with exactly the word OK and nothing else. Do not use any tools." --json
R=<.runtime.runtimeId from the start output>
hv run <task> -- ~/.bun/bin/hrc runtime list --json | jq -c '.[] | {runtimeId,status,transport}'   # ready, hrcpty
hv run <task> -- ~/.bun/bin/hrc show $T --json | jq -c '{kind, status, transport}'
hv run <task> -- ~/.bun/bin/hrc runtime inspect $R --json | jq -c '{hrc: (.hrc|{status,transport}), broker: (.broker|keys)}'
hv run <task> -- ~/.bun/bin/hrc peek $T --lines 15
hv run <task> -- ~/.bun/bin/hrc ls runtimes --json | jq -c '.[] | {runtimeId,status,transport}'
hv run <task> -- ~/.bun/bin/hrc runtime status $T --json | jq -c '{status, capture: (.capture|{state, deferredCount, n: (.blockedUnknown|length)})}'
hv run <task> -- ~/.bun/bin/hrc session resolve --scope agent:tabularasa:project:hrc-runtime:task:hvprobe --json | jq -c '{found, created, generation, hostSessionId}'
hv run <task> -- ~/.bun/bin/hrc session get <hostSessionId> --live --json | jq -c keys
hv run <task> -- ~/.bun/bin/hrc session meta get $T --json
hv run <task> -- ~/.bun/bin/hrc send $T 'Reply with exactly the word SENT and nothing else.' --json
hv run <task> -- ~/.bun/bin/hrc monitor transcript $R --tail 4                  # wait for 'SAYS | SENT'
hv run <task> -- ~/.bun/bin/hrc summon $T --json | head -20
hv run <task> -- ~/.bun/bin/hrc session list --json
hv run <task> -- ~/.bun/bin/hrc runtime terminate $R --reason '<task> drive'
hv run <task> -- ~/.bun/bin/hrc runtime list --json          # [] once terminated
sqlite3 -readonly /tmp/hv/<task>/state/state.sqlite "select event_kind, payload_json from hrc_events where runtime_id='$R' and event_kind='runtime.terminated'"   # the reason (Gotchas)
hv run <task> -- ~/.bun/bin/hrc resume $T --no-attach -p 'Which single words did you reply with earlier in this conversation? Answer as a comma-separated list, nothing else. No tools.' --json | jq -c '{rt: .runtime.runtimeId, gen: .runtime.generation, prior: .priorHostSessionId}'
hv run <task> -- ~/.bun/bin/hrc monitor transcript <new runtimeId> --tail 6   # OK, SENT
hv run <task> -- ~/.bun/bin/hrc runtime capture <new runtimeId> | tail -8         # the screen, rc 0
hv run <task> -- ~/.bun/bin/hrc runtime inspect <new runtimeId> --json | jq -c '.hrc | {status, transport, contextReading}'
hv run <task> -- ~/.bun/bin/hrc send $T 'Write the numbers from 1 to 300 as English words, one per line. No tools.' --json | jq -c .status
for i in $(seq 10); do s=$(hv run <task> -- ~/.bun/bin/hrc runtime list --json | jq -r '.[0].status'); echo "t+$i $s"; [ "$s" = busy ] && break; sleep 1; done   # gate on busy (Gotchas)
hv run <task> -- ~/.bun/bin/hrc runtime terminate <live runtimeId> --reason busy; echo "rc=$?"   # runtime_busy "not terminated", rc 1
hv run <task> -- ~/.bun/bin/hrc restart $T --json; echo "rc=$?"                   # not_authorized from a seat, rc 1
hv run <task> -- ~/.bun/bin/hrc start 'tabularasa@hrc-runtime:hvmodel+model=sonnet' -p 'Reply with exactly the word SON. No tools.' --json   # inspect .hrc.execution.model: sonnet; terminate idle, resume: opus[1m]
# (or, with a second seat: --force, then poll runtime list --all for 20 s: stays terminated, droppedContinuation true)
V=tabularasa@hrc-runtime:hvnoturn; hv run <task> -- ~/.bun/bin/hrc start $V --json   # no -p; terminate it, then resume: no_resumable_continuation, rc 1; start -p answers
hv run <task> -- ~/.bun/bin/hrc handoff create --scope $T -t a --body-file <f> --json   # twice: the second has .replaced; again after a resume: handoff_pending, rc 1
curl -s -w ' http=%{http_code}' --unix-socket /tmp/hv/<task>/run/hrc.sock -X POST -H 'content-type: application/json' -d '{"session_ref":"<scopeRef>/lane:main","request_id":"r1","continuation":"resume"}' http://hrc/v1/seats/summon   # reaped seat: generation+1; live: 409
# operator shell only (needs operator): restart -> generation+1, launch.status started; wait for 'bypass permissions';
# the recall turn answers NONE; a busy seat is refused runtime_busy, rc 1
```

## Gotchas

- **`peek` and `runtime capture` fail on a Codex seat nobody has viewed.** Both answer `[internal_error] … no_child:
  nothing spawned yet`, rc 1, though the seat is `ready`; run `timeout 5 hrc seat screen <scope>` first and they print
  the screen. Each new generation starts over (2026-12-14, `drive-codex.txt`; product gap T-16536).
- **A long root fails each birth on native, not the boot.** The broker's sockets must fit 104 bytes; native checks
  at birth ("broker socket path too long", an internal error; `<runtime>/btmux/<12>-<32>.sock` is root+57 bytes)
  (source-only, 2026-11-16: `crates/hrc-native/src/server/broker/broker.rs#launch`). Historical Bun behavior (outside the native scratch surface):
  the boot refusal "runtime root socket path too long" since 955416e9 (T-10330), which `hv scratch up` reports
  as `daemon_exited` (2026-10-19, `T-11363`). That is why `hv` roots live under `/tmp/hv`.
- **`~/.bun/bin/hrc start --json` is not turn evidence.** It answers `stage: accepted`; read `turn.completed` and the final
  message (feature 3). A `monitor wait --until turn-finished` armed after the turn had already finished waited
  out its 120 s and answered `result: timeout`, `exitCode: 20` (2026-11-02).
- **`~/.bun/bin/hrc start --json` answers `transport: headless`** at accept; the hosted runtime is `hrcpty` for tabularasa
  (`runtime list`, `show`, `inspect`; it was `tmux` on the Bun daemon). Read the transport after the birth.
- **`~/.bun/bin/hrc runtime list --json` is a bare array**, not `{runtimes: […]}`. Terminated runtimes drop out of it, and
  `~/.bun/bin/hrc show <scope>` then refuses "did not match any runtime among 0 known candidates", rc 2.
- **`terminate --reason` is stored but not surfaced.** The reason lands in `runtime_state_json.terminationReason`
  (1f63a58b; `crates/hrc-native/src/server/turns/control.rs#terminate_runtime`) and in the `runtime.terminated` event payload, but `~/.bun/bin/hrc runtime inspect` shows neither
  (`.hrc.terminationReason` null, no path holds the string) (2026-11-02; product task filed by T-12291). Read it
  from `hrc_events`.
- **`runtime.terminated` says `transport: "sdk"` for an hrcpty runtime** (`audit_transport`,
  `crates/hrc-native/src/server/turns/control.rs#audit_transport`, maps anything not `headless` to `sdk`) (2026-11-02;
  product task T-12306; still `sdk` on 2026-12-14). Don't grade the transport from that event.
- **A restart or terminate right after `send` can race the busy check.** After `send`, `runtime list` stays `ready` ~1 s
  before `busy`. `send`, `sleep 3`, `restart` restarted (generation 4) instead of refusing; polling saw `ready` at
  t+1 and `busy` at t+2, and the restart then refused `runtime_busy`, rc 1 (2026-11-02). Gate on `status ==
  busy` before testing the refusal (terminate's busy refusal shares the probe: `busy` at t+2 twice on 2026-11-30).
- **`send --no-enter` is not visible in `peek`, by design.** The daemon holds the text in memory (event
  `target.literal-input`, `delivery: broker-buffered-literal`, no `runId`) and prepends it to the next `send` that
  presses enter; a daemon restart drops it (2026-10-05 on Bun, `T-10331/item5/repro.txt`; same on native,
  source-only, 2026-11-02: `server/turns/input.rs`). Prove an unsubmitted `send` by the next submission.
- **`restart` and `resume` differ by the continuation.** Resume's generation 2 recalled `OK, SENT`; a restarted
  generation answered `NONE` to the same question (2026-10-19, 2026-10-26 on Bun; 2026-11-02 on native).
- **Wait for the TUI before the post-restart turn (T-11870).** On Bun a turn 0.2 s after `restart` returned was
  admitted but never typed into the booting claude TUI; the seat stayed `starting` for minutes and later restarts
  refused `runtime_busy: seat is starting` until `--force` (2 of 3 tries, 2026-10-26). No commit names T-11870.
  On native the `bypass permissions` peek passed at once (waited=1) and the turn answered `NONE` (2026-11-02);
  that drive waits first, so it neither reproduces nor clears the wedge: T-11870 stays open, uncertified on native.
- **`monitor wait --until idle` right after `send` races the send.** Armed 0 s after `send` returned, it answered
  `already_true` from the previous idle (2026-10-05). Confirm a send by its `SAYS` line or `turn.completed`.
- **`blockedUnknown` can hold a Claude row type HRC doesn't know yet.** On 2026-11-09 and 2026-11-16 every claude-hrcpty seat
  reported `session-owner` (`family: diagnostic`, `loadBearing: false`, count 4, then 3; on 2026-11-23 also
  `data-flow-records`, count 4): drift in the claude CLI's
  transcript, not HRC. `capture.state` stayed `open`; it is not a capture failure unless `loadBearing` is true.
- `~/.bun/bin/hrc runtime terminate` always prints its result as JSON; `--json` changes nothing.
- On a single-node scratch, `target locate` shows `authority: unbound` even with a live runtime (feature 5).

## Proven when

The start's runtime reaches `ready` on `hrcpty`, `peek` shows the model's one-word answer, `inspect` returns both
authority views, `terminate` answers `ok: true` and `runtime list` empties, and `resume` births a new generation
whose transcript recalls `OK, SENT`; a seat gated on `busy` is refused `runtime_busy` by terminate, rc 1, and a
seat's `hrc restart` is refused `not_authorized`, rc 1. (Operator only: `restart` births generation+1 that answers
`NONE`, and refuses a busy seat `runtime_busy`.)

Driven 2026-12-28 (T-17823 upkeep) on a native scratch (release-20261227050647312-72593, 90fd93c2): generations 1–2 (`OK`, `SENT`, resume `OK, SENT`),
terminate `runtime_busy` rc 1 at t+2, `--force-restart` replacing a live runtime (`FR`), the same-runtime `--no-viewer`
start, `--force` terminate (`terminated` for 20 s, continuation dropped, a repeat idempotent), restart `not_authorized`,
the one-start model (`sonnet` = `claude-sonnet-5-6` on Claude Code 2.1.358, then `opus[1m]`), the never-turned seat,
handoff replacement, the summon door's resume, directive and seat-work refusals; evidence
`~/praesidium/var/wrkq-artifacts/T-17823/{02-runtime-lifecycle,evidence/t-17823}`. Not driven: the restart success, busy
and `provision` legs and revival `recap` (operator or module only), a fresh summon through the door (needs federation),
the retired-scope rotate refusal (09b63946), payload stubs and the superseded-predecessor drop (last driven 2026-11-30,
T-14885), a Codex seat (last 2026-12-14, T-16515) and a Muse seat (14597047, source-only).
