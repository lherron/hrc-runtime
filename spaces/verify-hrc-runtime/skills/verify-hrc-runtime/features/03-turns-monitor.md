# 3. Turns and monitor

Tracked work into a runtime, and every way to watch it: the lifecycle log (`hrcSeq`) and the broker
invocation ledger (invocation-local `seq`). Native code (installed `hrc` = rusthrc): CLI `crates/hrc-cli/src/turn/`,
`crates/hrc-cli/src/monitor/` (spec.rs, wait.rs, engine.rs, state.rs, watch/), `crates/hrc-cli/src/forensics.rs`
(events, transcript, stats), `crates/hrc-store/src/monitor_read.rs`; daemon `crates/hrc-native/src/server/turns/`,
`server/projection/{forensics,transcript}.rs`, `server/projection/projection/{events,context}.rs`. `monitor search`
is native (`crates/hrc-cli/src/monitor/search.rs`, with the SQLite FTS5 index in
`crates/hrc-store/src/transcript_index.rs`) and always asks the daemon (`POST /v1/transcript-search`,
`server/projection/transcript.rs`, `crates/hrc-cli/src/monitor/search.rs#command`); the `hrc index status|rebuild` group and its
`/v1/transcript-index/*` routes are gone (f682cba8; `unknown command: index`, 404, 2026-11-16). Docs: `docs/cli-reference.md` "Follow a turn" (a workflows guide since 27ba2c2d; the flag tables are gone, use `--help`).

## Sub-features

- `~/.bun/bin/hrc turn <target> [prompt] [--dry-run] [--wait final] [--timeout D] [--as P] [--queue|--steer|--preempt]`:
  the default door is steer (`POST /v1/submissions/{steer,enqueue,preempt}`, `crates/hrc-cli/src/turn/mod.rs#waited`; a scope with no
  session births through `/v1/messages/turn-handoff`, `crates/hrc-cli/src/turn/mod.rs#dispatch`; a session with no applied runtime intent falls through
  to the same birth after its steer is refused `missing_runtime_intent`, notice "the session has no applied runtime
  intent; birthing it with the resolved intent", ac0783f8, source-only). `--wait` takes only `final`
  ("unsupported --wait mode for turn", rc 2) and defaults to `--timeout 45m`; `--queue|--preempt --wait` add
  `turnPolicy: guarded` (source-only, 2026-11-16: `crates/hrc-cli/src/turn/options.rs#parse`, `crates/hrc-cli/src/turn/mod.rs#dispatch`). `--dry-run` prints the plan (`placementResolution`,
  `runtimeIntent`) without dispatching. `--wait final` blocks and prints one JSON with `outcome`, `effectiveDoor`,
  `stage: terminal` and `terminal.finalMessage` (2026-11-02, T-12291: `completed`, `steer`, `TWO`). A `--wait`
  timeout exits 1 `result: wait_timeout`, a failed terminal exits 4 `turn failed: <code>` (source-only, 2026-11-02:
  `crates/hrc-cli/src/turn/mod.rs#wait_timeout`, `crates/hrc-cli/src/turn/mod.rs#check_failed`).
- `~/.bun/bin/hrc turn --attach <target>`: observe the single admitted active run; with none, exit 6, no frame,
  `hrc: turn: no active turn on <t> (no runtime has an active run)` (2026-11-02, T-12291).
- `~/.bun/bin/hrc monitor show [selector] [--json]`: snapshot keys `counts`, `daemon`, `eventLog`, `kind`, `matches`,
  `runtime`, `scope`, `selector`, `session`, `socket`, `tmux` (2026-11-02, T-12291).
- `~/.bun/bin/hrc monitor wait <selector> --until <cond> --timeout D [--json]`: conditions `turn-finished`, `idle`, `busy`,
  `response`, `runtime-dead`. Exit 0 matched, 10 `already_true` at arm, 20 timeout `not_matched`, 2 usage error
  (`error: <msg>`). The rules and strings are `crates/hrc-cli/src/monitor/spec.rs#until_plan`: the three families are
  mutually exclusive (checked first), an exact selector (one target) takes only `--until`, a set-shaped one only
  `--until-any|--until-all`, `--until-all` takes level conditions only (`idle`, `busy`, `runtime-dead`). With no
  condition a blocking wait arms on `turn-finished, runtime-dead` (`crates/hrc-cli/src/monitor/spec.rs#until_plan`). Also 11 `no_session_ever`, 12
  `runtime_death_obstruction`, 13 terminal failure, 21 stalled (`--stall-after`), 22 context changed, 23 monitor
  error, and `--since <seq|duration>` (turn-finished only) fences the edge so an already-finished turn matches
  (source-only, 2026-11-02: `crates/hrc-cli/src/monitor/engine.rs#exit`, `crates/hrc-cli/src/monitor/wait.rs#run`). Since f748a301 `wait` and `watch
  --until` wake from `GET /v1/events/bounded-stream?follow=true` instead of polling the store; a stream that ends
  exits 23 "monitor event stream ended" (source-only, 2026-11-09: `crates/hrc-cli/src/monitor/live.rs#Wake.open`). Armed before a turn,
  `--until turn-finished` exited 0 `phase: after-arm` and the scratch logged `bounded-stream` requests (2026-11-09,
  `T-12756/03-turns-monitor/drive-extra.txt`).
- `~/.bun/bin/hrc monitor watch [selector] [--last N|--from-seq N] [--follow] [--format compact|…]`: the lifecycle events.
  One `--wait final` turn wrote 17 rows (108..124): `turn.user_prompt`, `submission.admission`, `turn.accepted`,
  `turn.started`, `broker.submission.milestone`, `broker.turn.origin`, `broker.seat.transition`, `turn.message`,
  `turn.completed`, three `runtime.context.updated` (2026-11-02, T-12291, `hrc_events.tsv`). That last follows each
  turn that reports usage (T-10934), fires mid-turn when the stored reading is missing or 30 s old (T-11448,
  `crates/hrc-native/src/server/projection/projection/context.rs#IN_TURN_INTERVAL_MS`) and carries `~/.bun/bin/hrc runtime inspect`'s `.hrc.contextReading`. `runtime.settled`
  is written only when an idle seat clears a stale owner (T-10841); a clean drive has none.
- `~/.bun/bin/hrc monitor events|transcript|stats <runtimeId|invocationId|scope>` (native; events and transcript read
  `GET /v1/broker-forensics`, stats reads `GET /v1/broker-stats` since 2c947087, counted by the daemon): the
  invocation ledger (`user.message`, `assistant.message.started|completed`, `usage.updated`, `turn.completed`,
  `admission.*`, `submission.executed`, …), a rendered `<seq> USER|SAYS | text` transcript
  (since fc533b42 also `TURN FAILED <code> | …`, `FAILED <tool> <code> | …` and `ERROR | …`: live `rt-c61ab0aa`,
  cody@arris:T-13710, seq 3875–3877 on 2026-11-23)
  (long turns `… [clipped N chars]`), and `{targetKind, targetId, runtimeIds, invocationIds, eventTypes}` stats
  (2026-11-02, T-12291); stats also emits `turnCount`, `toolCallCount`, `perTurn[]` (2026-11-09, T-12756).
- A cold-scope turn (no session; births through `/v1/messages/turn-handoff`) writes one `message.response`
  lifecycle row; a warm steer writes none (1 vs 0 on 2026-11-09, `T-12756/03-turns-monitor/drive-extra.txt`).
- `~/.bun/bin/hrc monitor search <query> [--json]`: SQLite FTS5 search through the daemon (no local path; it needs a
  socket). Answer `{mode: "discovery", hits: [{turnRowid, invocationId, runtimeId, agent, project, task,
  scopeRef, generation, seqFrom, seqTo, terminalStatus, userText, finalText, snippet, score, …}], index}`
  (2026-11-16). Listed under `hrc monitor --help`, no longer in the agent-view top-level help.
  It needs neither Bun on PATH nor the retained CLI package (T-13053, T-13058).
  Hits carry `laneRef` (2026-12-21); a kept turn whose events were pruned also carries `eventsGone` and `nodeId`, and
  the human output says "[transcript in the lake]" (source-only: `transcript_index.rs`, `monitor/search.rs`; a fresh
  scratch has no pruned turn). A recovered prompt (feature 7) folds into its turn's `userText` in the index
  (`TWO\n\nprobe recovered prompt`, 2026-12-21) but `monitor transcript` does not show it.
- Fenced steer (T-16601, HTTP only: `hrc turn` sends no fences): `POST /v1/submissions/steer` with
  `fences: {expectedHostSessionId, expectedGeneration}` plus an `idempotencyKey`. On the scratch (2026-12-21,
  `T-17040/03-turns-monitor/drive-fenced-steer.txt`, rerun with its `fsteer.sh`): a fence missing either field, one
  with `followLatest`, `freshContext` beside fences, and no key are each 400 `malformed_request` with
  `deliveryEvidence: not_written`; a wrong generation is 409 `stale_context` "generation fence is stale" with
  `{expectedGeneration, activeGeneration, deliveryEvidence: not_written, keyLookup: miss}`; a good fence is 202
  `admitted` and its repeat returns the same `submissionId`/`runId` with `replayed: true` and one `turn.completed`.
  Rows whose seat is active and homed here carry `capabilities: {fencedSteer: true}` (`GET /v1/sessions/get`,
  session index); a scratch seat's home is `unbound`, so it has none, while live `clod@…:T-17040` had it. A steer for a
  seat homed elsewhere runs on its home node (`POST /v1/federation/steer`, peer capability `fencedSteer`; source-only).
  An unresolved delivery reports `steer_delivery_indeterminate`, and a broker milestone `delivery_unconfirmed` with a
  `reason` reaches the seat's timeline (76f4a8fe; source-only, needs the fault-shim rig).
- `~/.bun/bin/hrc monitor session-report --runtime <id> [--json]`: `{target, runtimeId, scopeLabel, finalSummary,
  finalSummaryRecovery}`; on a ready runtime `finalSummary: null`, `state: terminal_fenced`, "runtime is ready;
  report-only summary recovery skipped" (2026-11-02, T-12291).

## How to get to it

On a native scratch with a live runtime (feature 2): `hv run <task> -- ~/.bun/bin/hrc turn …`, `hv run <task> -- ~/.bun/bin/hrc monitor …`.
Read-only monitor verbs also work on live (`~/.bun/bin/hrc monitor stats clod@hrc-runtime:<task> --json`).

## Driving it

```bash
T=tabularasa@hrc-runtime:hvprobe; R=<runtimeId>
hv run <task> -- ~/.bun/bin/hrc turn $T 'Reply with exactly the word TWO and nothing else. No tools.' --dry-run
HRC_RUNTIME_DIR=/tmp/hv-none HRC_STATE_DIR=/tmp/hv-none-s ~/.bun/bin/hrc turn $T x --dry-run >/dev/null 2>&1; echo "rc=$?"   # 1: dry-run needs the daemon
hv run <task> -- ~/.bun/bin/hrc turn $T 'Reply with exactly the word TWO and nothing else. No tools.' --wait final --timeout 3m --json | jq -c '{generation, runId, final: .terminal.finalMessage}'   # no --as: it names the sender principal, never another caller's
hv run <task> -- ~/.bun/bin/hrc monitor show $T --json | jq -c keys
hv run <task> -- ~/.bun/bin/hrc monitor wait $T --until idle --timeout 10s >/dev/null 2>&1; echo "rc=$?"                  # 10 already_true
hv run <task> -- ~/.bun/bin/hrc monitor watch $T --last 20 --format compact
hv run <task> -- ~/.bun/bin/hrc monitor events $R --ndjson | jq -c '{seq, type}' | tail -6
hv run <task> -- ~/.bun/bin/hrc monitor stats $R --json
hv run <task> -- ~/.bun/bin/hrc monitor transcript $R --tail 20
hv run <task> -- ~/.bun/bin/hrc monitor search TWO --json | head -c 800                     # SQLite FTS5 search
hv run <task> -- ~/.bun/bin/hrc turn --attach $T; echo "rc=$?"                                # 6: no active turn
hv run <task> -- ~/.bun/bin/hrc monitor wait $T --until bogus --timeout 1s; echo "rc=$?"     # 2
hv run <task> -- ~/.bun/bin/hrc monitor wait $T --until-any idle --timeout 1s; echo "rc=$?"  # 2: exact selectors require --until
hv run <task> -- ~/.bun/bin/hrc monitor wait $T --until idle --until-any busy --timeout 1s; echo "rc=$?"   # 2: mutually exclusive
hv run <task> -- ~/.bun/bin/hrc monitor wait $T tabularasa@hrc-runtime:other --until-all turn-finished --timeout 1s; echo "rc=$?"  # 2: levels only
hv run <task> -- ~/.bun/bin/hrc monitor wait bareword --until idle --timeout 1s; echo "rc=$?"                       # 2: unknown session
hv run <task> -- ~/.bun/bin/hrc monitor wait $T $T --until-all idle --timeout 5s --json | tail -1                  # 10; read .members
hv run <task> -- ~/.bun/bin/hrc monitor session-report --runtime $R --json
```

## Gotchas

- **`turn --wait final --json` has two output shapes.** On a warm seat it prints the turn-result object
  (`stage: "terminal"`, `.terminal.finalMessage`). On a cold scope (no runtime; the turn births it) it prints
  `render_frame` NDJSON instead (`{"type":"render_frame","phase":"queued"|"final","blocks":[{"t":"markdown",
  "md":"OK"}]}`, two lines) and no `.terminal`, so `jq .terminal.finalMessage` reads `null` for a turn that
  completed (2026-11-02, T-12291 `10-hv-redrive/cold-turn.json`; product task T-12306 item 5; same two frames on
  2026-11-16). On a cold scope
  read the last frame with `phase == "final"` (`hrc turn` births a cold scope on its message; no separate start is needed).
- **`--until turn-finished` armed after the turn has finished waits for the next one.** On 2026-11-02 it armed
  4 s after the seat went idle, sat out 120 s and ended `result: timeout`, `outcome: not_matched`, `exitCode: 20`
  (`T-12291/02-runtime-lifecycle/drive.txt`; same on 2026-10-05, T-10297; on 2026-10-19 a late arm matched the
  *next* turn, T-11363). A timeout here is not "the turn never finished". Wait on `idle` (exit 10 when it holds),
  use `~/.bun/bin/hrc turn --wait final`, or arm with `--since` (source-only, above).
- **`turn --dry-run` consults the daemon, whatever its note says.** It prints `"note": "local plan preview — no
  server state consulted, nothing dispatched"` (`crates/hrc-cli/src/turn/mod.rs#run`), but with no daemon it fails `HRC daemon socket
  not found at …/hrc.sock` rc 1, and on the scratch it POSTed `/v1/placements/resolve` and
  `/v1/declarations/resolve` (serve.log 08:48:32.67; 2026-11-02, T-12291). It proves the plan (daemon + aspd),
  not admission.
- **The turn response's `transport` is not the seat's.** `--wait final` answered `transport: headless` for a
  runtime whose `~/.bun/bin/hrc runtime list --json` row says `hrcpty` (2026-11-02, T-12291, `evidence/t-12291/runtimes.json`).
  Read transport from the runtime row.
- **A set wait on handles arms the live generation; on a prefix it arms dead ones too.** b9637a8b (T-11869) resolves
  target, scope and session selectors by generation. Proven on 2026-12-07 with the discriminator: dead gen 1 `a912…`
  sorted after live gen 2 `6564…`, and `$T $T --until-all idle` armed only the live runtime, exit 10 (12 before the
  fix); `--until-any runtime-dead` timed out, 20. A run where the live hsid sorts last proves nothing. Task and
  scope-prefix selectors still take every generation: `'scope:agent:tabularasa:project:hrc-runtime:*' --until-all
  idle` exited 12 `runtime_death_obstruction` with the live seats idle (product gap T-15944; again 2026-12-14). Read the
  `monitor.armed` members before you trust a prefix wait's exit code.
- **`monitor wait --json` splits its output.** `monitor.armed` and the prose go to stderr, `monitor.completed` to
  stdout; pipe stdout alone to `jq` (2026-12-07).
- **A steer into a foreground Bash call moves that call to the background.** Claude Code 2.1.346 answered a steer sent
  12 s into `sleep 45` at once ("It was moved to the background when your message arrived"), the seat went `ready`,
  and a `<task-notification>` prompt started another turn when the command ended (2026-12-14,
  `T-16515/07-maintenance/drive-extra.txt`). To hold a seat busy on a tool call, don't steer it.
- `turn.tool_call` rows can carry `displayCommand` (2a97470b; 55 of the newest 200 live rows, none of the three Claude
  rows checked, 2026-12-07). `/v1/turns` attachments reach only a runtime's birth (f48f8ae5, source-only).
- **HRC mints the submissionId (91cd6b3d, T-13704).** A send's or turn's run carries `hrc-<uuid>` in
  `runs.minted_submission_id` and in `turn --wait final --json`'s `submissionId` (4 of 6 scratch runs on 2026-11-23;
  the launch-prompt runs of `start -p` and `resume -p` keep the broker's `human_submission_…` id and a null column).
  The `submission.admission` event's payload doesn't carry it. A broker that refuses the id is sent the submission
  again without one and serve.log logs `broker.submission_id_unsupported` (0 lines on 2026-11-23; source-only, 8f801493).
  Also source-only (they need a broker fault rig): a terminal wait returns when HRC fails the run itself (307a737b),
  and a lost submission fails its run as `submission_lost`, not `runtime_unavailable` (bb728784).
- **A bare word is an agent, not a task.** `~/.bun/bin/hrc monitor wait bareword …` resolves `agent:bareword/lane:main`:
  `error: unknown session "agent:bareword/lane:main"`, rc 2 (2026-11-02, T-12291). For a set-shaped selector
  in a drive, pass two selectors. Still so after the selector grammar moved onto `hrc_common::scope` (6c630307;
  2026-11-16).
- **`monitor watch --last 10` misses the turn's `turn.user_prompt`.** One turn writes 17 rows; `--last 10`
  started at `turn.started` (2026-11-02, T-12291). Use `--last 20` or `--from-seq` from `observation.lifecycle.fromSeq`.
- **The monitor CLI reads the store directly.** `show`, `wait`, `watch` open the dialed daemon's `/v1/status`
  `dbPath` read-only (source-only, 2026-11-02: `crates/hrc-cli/src/monitor/state.rs#open_store`) and, for `wait`/`watch
  --until`, follow the daemon's bounded stream; a CLI without the scratch's `HRC_RUNTIME_DIR` reads the live
  ledger. Use `hv run`.
- **Claude births log `capture.warning` rows (`blocked_unknown`, `loadBearing: false`), and which ones moves with
  the claude CLI** ("Unknown Claude attachment type: …" on 2026-10-05, "Unknown Claude transcript row type:
  api-request-blob|api-request|…" on 2026-10-19 and 10-26). The parser is ASP's (`agent-spaces/harness/
  harness-broker/src/drivers/claude-code-tmux/hook-transcript.ts`). Count them from `monitor stats --json`
  `.eventTypes["capture.warning"]` (4 on 2026-11-09, 3 on 2026-11-16) or `~/.bun/bin/hrc runtime status --json` / `capture status`
  `.capture.blockedUnknown[]` (`session-owner` on 2026-11-09; feature 2). Not a turn failure; don't pin a count or a
  type list.
- `monitor show --json` has no top-level `status`; the runtime's status is under `.runtime`.
- **Turn-start timing rides `POST /v1/turns` only.** Since e4b44eb4/4808160f (always on) the serve.log
  `http.request` line for that route carries `turnTimingId` and `turnTiming {hostSessionId, runId, waitFor,
  admissionDecisionMs, admittedMs, sessionGateWaitMs, runtimeLookupMs, brokerPath birth|reuse, broker*Ms,
  outcome, storeWaitMs, storeSites[]}`. `start -p` and `resume -p` post it (4 lines, birth and reuse, on
  2026-11-30); `hrc turn` and `send` use `/v1/submissions/steer` or turn-handoff, whose lines carry none (control:
  the steer line, `hasTiming: false`), T-14885 `03-turns-monitor/drive-extra.txt`.
- **A turn that never started renders an empty transcript.** Live `rt-a2644484` (`turn.failed broker_start_refused`
  on the HRC ledger, 2026-11-28) has broker events `lifecycle.policy.accepted`, `terminal.surface.reported`,
  `diagnostic`, `invocation.failed` and `monitor transcript` prints 0 lines, rc 0; the failure shows in `monitor
  events` and `/v1/events/tail?eventKind=turn.failed` (`errorCode`, `payload.reason`). The `TURN FAILED` rendering
  needs a turn that ran (control `rt-c61ab0aa`, still rendering on 2026-11-30, `drive-live.txt`).
- **A launch run whose turn never reported its end is settled by the next turn's end** (7278774b): before it, mail that
  landed seconds after launch could leave that run owning the seat until the 30-minute sweep marked the runtime stale.
  The sweep now returns a runtime to `ready` when its broker answers idle, and `turn.zombied` no longer counts as a
  newer turn for attention (source-only: it needs a lost turn end).
- **A terminated runtime stays terminated** when its turn's broker events land after the terminate (a291d496):
  feature 2 forces a busy terminate and polls 20 s. A mid-turn terminate now needs `--force` (f59abad4).

## Proven when

`turn --wait final` returns `outcome: completed`, `effectiveDoor: steer` and the expected `finalMessage`;
`monitor watch` shows that run's `turn.user_prompt`, `turn.message`, `turn.completed`; `events`/`stats` count
the turns; `search` finds the prompt; `wait --until idle` exits 10;
`turn --attach` with nothing in flight exits 6; an invalid condition exits 2; `--until-all turn-finished` on a set
exits 2 and `$T $T --until-all idle` on a resumed scope exits 10 with only the live runtime armed.

Driven 2026-12-28 (T-17823 upkeep) on a native scratch (release-20261227050647312-72593, 90fd93c2), scratch `t-17823`: the warm turn `TWO`
(`effectiveDoor: steer`) with `turn-finished` armed before it (exit 0, `phase: after-arm`), the cold-scope turn (two
`render_frame` lines, one `message.response`), the wait refusals, the set wait (exit 10 `already_true`), search, the
fenced steer refusals, replay and one turn, session-report:
`~/praesidium/var/wrkq-artifacts/T-17823/{03-turns-monitor,evidence/t-17823}`. Not driven this pass: the failed-turn and
start-refused transcripts (last read live 2026-11-30, T-14885), `delivery_unconfirmed`, a cross-node steer.
