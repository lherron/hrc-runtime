# 1. Server health

How you tell whether a daemon is up, which build it runs, and whether its node is healthy. Native on both sides
since 2026-10-26. Code: CLI `crates/hrc-cli/src/server_status.rs`, `local/doctor.rs` (node and target rows),
`local/server.rs` (`subscribers`, `tmux status`), `local/info.rs`, `server_start.rs`, `server_lifecycle.rs`;
daemon `crates/hrc-native/src/main.rs` (`server serve` dispatch), `server.rs` (`/v1/status`, logging),
`server/projection/doctor.rs` (every doctor row, served at `GET /v1/doctor` since 2c947087; the CLI only renders) and
`server/front/{front,release,hosting}.rs` (listen socket, release block, store admission). Docs: `docs/cli-reference.md`, `docs/operations-runbook.md`.

## Sub-features

- `~/.bun/bin/hrc server status` (human) and `--json`: pid, socket responsiveness, lock, tmux, `daemon {pid, pidAlive,
  pidFileExists}`, `.schema {readable, storeVersion, releaseVersion, pending, schemaAhead}`
  (`0149_session_index_ignores_refusals_and_repeats` since 2026-12-30: refused admissions, repeated hand-offs and
  `broker.seat.*` rows are not session activity; 0147 is `transcript_turn_identity` (6f673aaf, kept
  turns, T-16753), 0148 keeps `runtime.attached` out of session activity (bf421fbc), 0146
  `session_index_ignores_annotation_deletes`, 0145 `member_continuity_selectors`, 0144 `steer_admissions`;
  `0131_runtime_live_indexes` is the baseline, and a scratch's `store.created` names `baseline 0131` plus
  `forward [0132 … 0149]`, eighteen ids), `release` (`mode`, `releaseId`, `hrcBuild.sourceCommit`, `aspContracts`,
  `runningEqualsInstalled`), `binaryPath`, `node` (`nodeId`, `nodeIdProvenance` declared|derived, `mode`,
  `configPath`, `configExists`, `peerCount`, `peers`) and `api.aspd`. Live: `atomic`, and `binaryPath` (=
  `current_exe`) is the signed fixed exe `~/praesidium/var/hrc-owner/bin/rusthrc` that the plist now runs
  (2026-11-16; it was the owner link `hrc-owner/hrc-runtime-current/bin/rusthrc` through 2026-11-09; feature 6). Scratch: `release.mode unmanaged`, `releaseId
  null`, `binaryPath <copy>/bin/rusthrc`, `.node {nodeId max3, nodeIdProvenance derived, mode single-node,
  configExists false}` (2026-11-02, T-12291). `.api.listenSocketPath` is hard-coded equal to `.api.socketPath`
  (Gotchas). The Bun-behind-rusthrc front door and its `just front-door-*` recipes are deleted (e60e97a3).
- `~/.bun/bin/hrc doctor [target] [--json] [--strict]`: rows `hrc-daemon`, `node-identity`, `federation-config`,
  one `federation-peer:<node>` per peer (`healthy, answered … in Nms`; back since a46bdc4f, 2026-11-09),
  `placement-skew`, `placement-policy` (one warn row per cause for bindings with a live runtime, plus one `+` row
  counting dormant ones; Gotchas); with a target also `target-lookup`, `target-health`, `dm-capability`,
  `runtime` (`+ runtime (hrcpty:busy)` for this seat, 2026-11-09); a target that doesn't resolve adds one
  `x target-resolve (Invalid scope input …)` row after the owner rows, exit 1 (the scratch printed its four `+`
  rows, then the `x` row, 2026-11-16). The daemon builds the rows at
  `GET /v1/doctor` (`[{name,status,detail}]`, 200 on a scratch, 2026-11-16). A socket file whose `GET /v1/doctor`
  fails gives one `hrc-daemon` fail row (source-only, 2026-11-16: `crates/hrc-cli/src/local/doctor.rs#command`); no socket file gives no
  rows (Gotchas). `placement-skew` warns when the bindings scan hit its 20 s budget, which a loaded host does (feature 5). `--json` is
  `[{name, status, detail}]`, grouped `placement-policy` rows add `count` and `bindings[]`. Exit 0 with warns, 1
  with `--strict` and a warn.
- `.lastRestart {at, requestedBy, reason}` in `server status --json` names the last granted restart, read from the
  `server.stopped` row: on 2026-12-14 Mable primary and "deploy max3 to 2c2a4223…", and all 15 stops since
  2026-12-07T09Z wrote that row. Five on 2026-12-04 did not, and read `requestedBy: null` ("by external"); the cause
  is unknown and T-15943 is open. It is back: of 19 stops from 2026-12-21T10Z to 12-28, 11 wrote no `server.stopped`
  (10 of them granted restarts) and the successor wrote `server.previous_exit_unattributed`
  (`T-17823/01-server-health/drive-stops.txt`). An ungranted stop (SIGTERM, `stdin_closed`) also has no author: a null
  one on 12-28 was max3's 12-27 reboot (compare `sysctl kern.boottime`). The fallback is the
  `server.shutting_down` row's `grant` (query in `T-16515/01-server-health/drive.txt`).
- `~/.bun/bin/hrc info`: the agent runbook, including every `server status --json` path.
- `~/.bun/bin/hrc server subscribers [--json]`: follow-stream accounting (`active`, `recentlyClosed`; per subscriber
  `route`, `selector`, `enqueuedCount`, `pendingCount`, `receiptState`).
- `~/.bun/bin/hrc server tmux status [--json]`: `available`, `version`, `running`, `sessions`, `leases`, probed client-side
  with no daemon call, plus `leaseDiagnostics {total, probed, skipped}` (source-only, 2026-11-02:
  `crates/hrc-cli/src/local/server.rs#leases`). Scratch human status: `tmux: available (not running)`.
- `rusthrc server serve` has no harness guard. Use `hv` to scrub inherited harness and owner context.
  Native boot creates a missing store and applies forward migrations before binding, under its store lock
  (T-13056); a foreign or ahead migration set still refuses. Do not use `server start` for a scratch:
  it can kickstart a loaded launchd job. `serve --listen-socket rel` refuses before any store access, rc 1, one
  stderr `server.exit` line "--listen-socket rel is unsupported: rusthrc always listens on <run>/hrc.sock; a private
  listener is Bun's role"; `serve --front` (and `--bun-socket`) refuse "--front is retired: rusthrc no longer
  forwards to Bun", rc 1 (2026-11-16, `T-13633/01-server-health/drive-extra.txt`). Both are safe to run against a
  scratch copy's roots under `env -i`. `serve --shutdown-on-stdin-close` (c939fd87; hidden from `--help`, passed only by
  the Windows keeper) stops gracefully at stdin EOF: private roots and `</dev/null` gave `server.listening`, the
  `server.stop.step` lines, rc 0 and `server.stopped {reason: stdin_closed, grant: null, ungranted: true}`
  (2026-12-14, `T-16515/01-server-health/drive-extra.txt`). With only one of `HRC_KEEPER_SOCKET`/`HRC_KEEPER_GRANT` set
  every `hrc` command prints `Error: keeper_invalid_configuration`, rc 1. The binary also carries offline verbs that run before CLI dispatch:
  `rusthrc store migrate|state|backup` (feature 6) and `rusthrc federation rebuild-registry` (feature 5).
- `~/.bun/bin/hrc server restart|stop --reason`: operator only. Three Mable seats, in any project and on
  any node, hold the authority: `:primary`, `:alphawin`, `:minisvc` (`lifecycle/authority.rs`).
  Named here, never driven.
- The daemon log: live `~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log`, JSON lines `{ts, server:"rusthrc",
  level, component, event, data}`; a scratch logs to stdout, kept by `hv` as `/tmp/hv/<name>/serve.log`.
  `server.listening {pid, socketPath, owner:"rusthrc", role:"native", startupDurationMs}` at boot (no `bunSocket` key since
  e60e97a3; boot also logs `server.nofile_raised` and `store.created|store.migrating|store.migrated` first, then
  since e4b44eb4 ten `server.startup.phase {phase, pid, durationMs}` lines, `store_open` through `kernel`; scratch
  56 ms total on 2026-11-30, T-14885) and
  `http.request … servedBy: "native"` per request name the daemon that answered. The live log rotates to
  `rusthrc-owner.log.<UTC stamp>.<pid>.gz` beside it (7 on 2026-11-16 and on 2026-11-30, the oldest then two days old); read the rotated files for anything older
  than the current file's first line. On 2026-12-07 the seven reached back under two days and held no boot line
  (boot was 12-04), on 2026-12-14 about a day and a half; read older boots from `hrc_events` (`scope_ref='server:hrc'`, `server.*`). `hrc-server.log` (Bun owner, frozen 2026-10-26)
  and `~/praesidium/var/logs/hrc-server.err.log` are decoys.
- Capabilities are on `GET /v1/status` `.capabilities`, not in `server status --json`: `legacyLocalBridges` `[]`,
  every `bridgeDelivery` flag `false`, plus `serverLifecycle`, `selfRestart`, `sessionRestart`,
  `federatedSessionRead`, `runtimeListOmitState`; `semanticCore.ensureRuntime` is `false` since f682cba8
  (2026-11-16). `?includePeerHealth=true` adds `.peerHealth[]`
  (`{nodeId, state, checkedAt, answeredAt, latencyMs}`); `server status --json` carries it too (`[]` on a scratch).
  `?includeSessions=` takes only `true|false` (400 otherwise, 2026-11-16).
  `.eventLoop.intervalMs` is 1000; `stallCount` counts since boot and `maxLagMs` covers the last 5 minutes (396 stalls
  in 2.8 days, 2150 ms, on 2026-12-07; cause not looked at).
- Every non-stream request now writes one `http.request` line, `/v1/health` included, with a `caller` field from
  `x-praesidium-caller` (`unknown` for curl). `hv run` leaves the caller's seat identity in place, so scratch lines
  read `caller: "clod@hrc-runtime:T-12756"` for the CLI (2026-11-09, `T-12756/01-server-health/drive.txt`).
  A handler dropped before it answers logs `http.request` status 499 `code: client_cancelled` (cfa24abd; one live
  line on `/v1/status`, 2026-11-30), and a body that takes 1 s or more to flush, or ends other than `end`, logs
  `http.response.slow {bodyMs, bytes, outcome end|cancel|error}` (06a9ad75; feature 4 drives it).
- Store-lock telemetry (6cbb0c8f, 67c14f42): `store.lock_accounting {intervalMs, total, top[callerTag]…}` once a
  minute while the store was used (6 lines in ~8 min of scratch, 667 in the live file, 2026-11-30, T-14885),
  warn lines `store.lock_held` (≥250 ms) and `store.write_slow` (≥50 ms), and `store.lock_pressure` rows in
  `hrc_events` (scope `store:sqlite`, `raised|cleared` after 3 minutes over 60 s wait per minute): none on live on
  2026-11-30 beside a `turn.completed` control that answered (source: `server/front/store_lock.rs`).
- WAL checkpoints run on their own connection outside the store lock since d6449189: `sqlite.wal_checkpoint {trigger
  automatic|nightly, busy, frames, checkpointedFrames, durationMs}`, one at boot (`frames: 0` on a scratch), then at
  most one a second; failures log `sqlite.wal_checkpoint_failed` (911 lines, 0 busy, 0 failed in the live file,
  2026-12-07).
- The `server status` tmux probe times out at 750 ms idle / 5 s total and then reports `available`/`running` null
  and `tmux: unknown (…)` (source-only, 2026-11-09: 846648d8, `crates/hrc-cli/src/server_status.rs`; a healthy tmux
  only shows the non-null control).

## How to get to it

Live: `~/.bun/bin/hrc server status` and `~/.bun/bin/hrc doctor` from any shell. Scratch: `hv scratch up --name <task>` (native by
default), then `hv run <task> -- ~/.bun/bin/hrc server status --json` and `hv run <task> -- ~/.bun/bin/hrc doctor`.

## Driving it

```bash
~/.bun/bin/hrc server status --json | jq '{mode: .release.mode, rel: .release.runningEqualsInstalled, src: .release.hrcBuild.sourceCommit, top: .runningEqualsInstalled, bin: .binaryPath, aspd: .api.aspd.reachable, schema: .schema.storeVersion}'
~/.bun/bin/hrc doctor 2>&1 | grep -v '~ placement-policy'; ~/.bun/bin/hrc doctor 2>&1 | grep -c '~ placement-policy'   # 0 warns, one + row (2026-11-09)
~/.bun/bin/hrc doctor --json | jq -c '.[] | select(.name|test("placement-policy|federation-peer")) | {name,status,count}'
~/.bun/bin/hrc doctor --strict >/dev/null; echo "strict rc=$?"   # 1 while a live binding warns or the scan was cut (feature 5)
curl -s -w ' http=%{http_code}' --unix-socket /tmp/hv/<task>/run/hrc.sock http://hrc/v1/doctor | head -c 300
hv run <task> -- ~/.bun/bin/hrc server status --json | jq -c '{release: .release|{mode,releaseId}, node, binaryPath}'   # unmanaged, null, derived
hv run <task> -- ~/.bun/bin/hrc doctor                           # four + rows: single-node, no bindings
grep -m1 '"server.listening"' /tmp/hv/<task>/serve.log   # owner rusthrc, role native
hv run <task> -- ~/.bun/bin/hrc server tmux status --json
~/.bun/bin/hrc server subscribers --json | jq -c '{active: (.active|length), recentlyClosed: (.recentlyClosed|length)}'
grep -m1 '"store.created"' /tmp/hv/<task>/serve.log     # native boot created its private store before listening
grep -c '"server.startup.phase"' /tmp/hv/<task>/serve.log; grep -c '"store.lock_accounting"' /tmp/hv/<task>/serve.log   # 10; >=1 after a minute up
env -i HOME=$HOME PATH=/usr/bin:/bin HRC_METRICS=0 HRC_RUNTIME_DIR=/tmp/hv/<task>/run HRC_STATE_DIR=/tmp/hv/<task>/state /tmp/hv/<task>/release/bin/rusthrc server serve --listen-socket rel; echo rc=$?   # server.exit, rc 1, no store touched
HRC_METRICS=0 HRC_RUNTIME_DIR=/tmp/hv-none HRC_STATE_DIR=/tmp/hv-none-s ~/.bun/bin/hrc doctor; echo rc=$?   # no rows, "socket not found", rc 1
HRC_METRICS=0 HRC_RUNTIME_DIR=/tmp/hv-none HRC_STATE_DIR=/tmp/hv-none-s ~/.bun/bin/hrc server status --json | jq -c '{status, running, hasApi: has("api")}'
~/.bun/bin/hrc info | head -40
curl -s --unix-socket ~/praesidium/var/run/hrc/hrc.sock http://hrc/v1/status | jq -c .capabilities
```

## Gotchas

- **`top` is null on purpose.** `runningEqualsInstalled` lives at `.release.runningEqualsInstalled`; the
  top-level read answers `null` exactly like a dead field (2026-10-05, `T-10297`; no top-level key on native
  2026-11-02). Assert `.release.mode` first (`atomic` live, `unmanaged` scratch).
- **`listenSocketPath == socketPath` cannot be wrong on native.** Both come from `<runtime>/hrc.sock`
  (`crates/hrc-native/src/server.rs#status`), equal on live and scratch alike (2026-11-02; same at 4b31f208). Prove which daemon
  answered by the log's `server.listening` / `servedBy:"native"` lines, not by that comparison.
- **Nothing guards `rusthrc server serve` in an agent shell.** It creates a missing store and boots, and its births
  inherit your `CLAUDECODE` and friends (source-only, 2026-11-16: `crates/hrc-native/src/main.rs#main`). An empty store is no isolation guard. Start real daemons only through `hv scratch up`
  (scrubbed env, own ghostmux tab). Never run `~/.bun/bin/hrc server start` with scratch env vars: it kickstarts the loaded
  production job `com.praesidium.hrc-server` (source-only, 2026-11-16: `crates/hrc-cli/src/server_start.rs#prepare`).
  Native prunes no release dirs, unlike Bun (source-only, 2026-11-16: `hrc-runtime-releases` appears only in `crates/hrc-common/src/release.rs`; the daemon's runtime and worktree prunes touch store rows and worktrees, not releases), but from a
  production tree it pins itself to that release (SKILL.md).
- **The no-daemon controls write CLI metrics unless told not to.** `HRC_STATE_DIR=/tmp/hv-none-s ~/.bun/bin/hrc doctor`
  created `/tmp/hv-none-s/metrics/` on 2026-11-16 and wrote to it again on 2026-11-23, so the controls above set
  `HRC_METRICS=0` (T-14430).
- **Unreadable placement policies are registry data, and dormant ones no longer warn.** Since a46bdc4f
  (T-11372) doctor warns once per cause, only for bindings with a live runtime, and folds the rest into one
  `+ placement-policy (482 dormant binding(s) (no live runtime) have an unreadable declared policy (project root
  unknown for 185 project(s), 5 other); …)` row: 0 `~` rows and `--strict` rc 0 on 2026-11-23, 2026-11-30
  (482 of 9760 bindings), 2026-12-07 (499 of 10777) and 2026-12-14 (505 of 11358; 476 dormant on 2026-11-16, 466 on
  2026-11-09; 466 warns and strict rc 1 on 2026-11-02). The causes are still "project root unknown for <project>" (root null in
  `~/.local/bin/wrkq projects`) and a few `ENOENT … .Trash/…` retired worktrees.
- **`federation-peer:` rows are back on native** (a46bdc4f): live doctor printed `+ federation-peer:svc` and
  `+ federation-peer:hrcdev (healthy, answered … in 1ms)` (2026-11-09, again 2026-11-16), and since T-14846 added the
  Linux node also `+ federation-peer:delta` (2026-11-30, T-14885), and since T-16419 the Windows node
  `+ federation-peer:alphawin` (4 peers, 2026-12-14). A node that is off reads
  `~ federation-peer:<node> (unreachable … probe timed out)` and `doctor --strict` exits 1; plain `doctor` still exits 0
  (2026-12-28). hrcdev and delta are retired, so svc and alphawin are the peers now. Each probe also logs
  `federation.peer.probe` in `rusthrc-owner.log`. The scratch (single-node) has none.
- **A scratch logs one `kernel.start_failed` at boot, and that is normal.** Its error is "kernel runtime root must be
  <root>/run/hrc", because an `hv` root ends in `/run`: a scratch has no kernel socket, so `prae` can't be pointed at one.
  Live logged none (2026-12-21 and 2026-12-28).
- **A missing socket is not a fail row.** With no `hrc.sock` file `~/.bun/bin/hrc doctor` prints nothing on stdout, stderr
  "HRC daemon socket not found at …", rc 1; `server status --json` prints a document with `status:
  "not-running"`, `running: false`, no `.api` key, rc 1 (2026-11-02). `hv scratch up` waits on `.api.socketPath`.
- **Live `server subscribers` lists many idle follows** (28–30 active, `enqueued=0`, `awaiting-first-ack`, on the
  Bun daemon through 2026-10-26, `T-10350`, `T-11864`; 30 active, 0 recently closed on native 2026-11-09; 31 and
  4 on 2026-11-16; 29 and 32 on 2026-11-30; 31 and 32 on 2026-12-14);
  steady state, not a leak.

## Proven when

Live `server status --json` names an `atomic` release whose `hrcBuild.sourceCommit` you can name,
`.release.runningEqualsInstalled` is `true` and `binaryPath` is under `hrc-owner` (the fixed exe since the plist
switch, feature 6); `doctor` exits 0 with `hrc-daemon`, `node-identity` (declared, federated), `federation-config`,
one `federation-peer:` per peer (`+` for each node that is on) and `placement-skew` ok (a cut scan on a loaded host: rerun when it is quiet, feature
5); the scratch reports `unmanaged`, `releaseId null`, a derived
single-node identity and four `+` doctor rows, its serve log says `store.created` before `server.listening
{owner:"rusthrc", role:"native"}` (no guard: native boot creates the store and binds), and `--listen-socket rel` and
`--front` refuse rc 1 before any store access.

Driven 2026-12-28 (T-17823 upkeep) live read-only and on a native scratch (both release-20261227050647312-72593, 90fd93c2), evidence
`~/praesidium/var/wrkq-artifacts/T-17823/{01-server-health,live,evidence/t-17823}` (schema still 0148; 4 peers, hrcdev
unreachable, strict rc 1; 12673 bindings, 536 dormant; 10 startup phases; `store.lock_accounting`; `--listen-socket rel`
and `--front` rc 1).
