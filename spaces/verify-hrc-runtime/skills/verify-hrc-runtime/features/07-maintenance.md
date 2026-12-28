# 7. Maintenance

The native repair and inspection cellar (`~/.bun/bin/hrc admin --help`) and the scheduled retention job. Native CLI: `crates/hrc-cli/src/admin.rs` →
`admin/run_repair.rs`, `admin/metrics_report/{mod,report,routes}.rs`, `admin/broker_verify.rs`,
`admin/worktrees.rs`; `local/sweep.rs` (runtime sweep|prune), `local/diagnostics.rs`; `commands.rs` (admin status,
capture status). Daemon `crates/hrc-native/src/server/broker/{sweeps,reconcile,maintenance,seat_retirement,
first_turn}.rs`, `broker/startup/sweeps.rs`, `front/accounting.rs` (request log, metrics file), `server.rs`
(`/v1/status`). The historical Bun prune/repair script is retired (T-13053). Native nightly
retention: `broker/ledger_prune.rs`, `broker/ledger_prune/retention.rs` and
`crates/hrc-store/src/maintenance.rs`. Docs: `docs/state-retention.md`, `docs/operations-runbook.md`.

## Sub-features

- `~/.bun/bin/hrc admin runs sweep-zombies|reconcile-active [--older-than D] [--dry-run|--yes] [--json]`: NDJSON, one line
  per matched row and the summary last (`sweep-zombies`: `matched`, `zombied`, `skipped`, `errors`;
  `reconcile-active`: `matched`, `reaped`, `repaired`, `suspect`, `skipped`, `errors`), so read it with
  `| tail -1`; `--older-than` defaults to 30m. Native `reconcile-active` checks sdk and tmux runs and runs owned by an hrcpty runtime. For hrcpty it protects an identified supervisor even when the runtime row reports an idle or terminal state, and reports `transport: "hrcpty"` even if the run was recorded as headless (T-12303). Its abandoned pass takes every transport. A non-dry `sweep-zombies` or
  `reconcile-active` first withdraws unwritten broker submissions (`broker.zombie_withdraw`, 98e11490, b386d2e2), and a
  non-dry `reconcile-active` settles dead-broker submissions on its own read connection (`broker.submission.settled`,
  e8adf1dd); a dry-run shows neither (source-only, 2026-11-23; this skill never `--yes`es live).
  The Bun-only accepted-never-started settlement emits `unstarted_submission_settled` rows (ed974915).
  The native reconciliation passes are in `crates/hrc-native/src/server/broker/reconcile.rs#once`.
  A silent run whose broker turn is live is spared since 15427b1f, but the dry-run still lists it: during a 45 s silent
  tool call `sweep-zombies --dry-run --older-than 5s` said `matched 1`, the real `--yes` sweep (scratch) `skipped 1`,
  `reconcile-active --dry-run` `suspect / runtime_may_still_be_live`, and the tool call finished (2026-12-07,
  `drive-extra.txt`). A dry-run `matched` is not "would be zombied".
- `~/.bun/bin/hrc admin participants release --scope S --reason R [--lane L]` (c98bb856, 9a6e8c8b): frees a held participant
  address. It writes, has no dry-run and admits only a verified credential of the five Mable operator seats (feature 1;
  d11b5fb1, source-only). Bare it refuses
  "required option '--scope <scope>' not specified", rc 2; on the scratch with both flags `server_lifecycle_refused`,
  `credential_missing`, rc 1 (2026-12-07). Never pass both flags on live.
- `~/.bun/bin/hrc admin metrics report [--since D] [--json]`: `commands`, `counters`, `routes`, `slowest`, `largest`,
  `launch`, `diagnostics`, `uncorrelatedServerCount`. Since fda12fed it reads every dated
  `<writer>-YYYY-MM-DD.ndjson` file (`cli`, `rusthrc-server`, `script`; the Bun `server` files have aged out, 15/16/15
  day files on 2026-11-30) and counts the `rusthrc` bin:
  `--since 1h` scanned 3 files and listed 40 `rusthrc …` command rows (2026-11-16; `crates/hrc-cli/src/admin/metrics_report/mod.rs#file_could_contain_window`).
  The daemon deletes every writer's day files older than 14 d (`crates/hrc-native/src/server/front/accounting.rs#Writer.flush`).
- `~/.bun/bin/hrc admin metrics routes [--since D] [--by route|client|route,client] [--listener main|ingest|peer|registry]
  [--idle] [--json]` (T-11541): read-only rollup of server request records (`count`, `records`,
  `errors`, `errorRate`, `ms.p50|p95|max`, `firstSeen`/`lastSeen`; `client` is the User-Agent `<name>/<version>`).
  It reads the native `rusthrc-server-<day>.ndjson` files since fda12fed (T-12304, completed): `--since 1h --by
  client` gave 11 rows from 8316 records, `praesidium-kernel/0.1.0` first with `count` 19185 over `records` 4346
  (2026-11-16; 5666 records from 3 files, `praesidium-kernel/0.1.0` 10319 over 3080 on 2026-11-30). Server records are sampled, so `count` (weighted) exceeds `records` (lines); read `diagnostics
  {filesScanned, recordsScanned}` before trusting an empty answer (it was blind on native, 0 rows, through 2026-11-09). `--since` defaults to 7d; `suppressedPoll` is gone from the
  rows and `--idle` (06521944; 0 occurrences, 2026-11-09).
- L3 request line: every listener writes one `component: http`, `event: http.request` line per request with
  `{listener, servedBy, method, route, path, status, durationMs, client, caller, requestId?, remote?, peer?}`
  (`caller` from `x-praesidium-caller`, `unknown`/`invalid` otherwise; last 2000 live lines: `praesidium-kernel:hrc@max3`
  662, `hrc-mail-injector` 582, `unknown` 18, 2026-11-09). Native-only routes are named by path, not `unmatched`
  (0 live `unmatched`; only unserved routes log it). On live
  it lands in `var/logs/hrc-runtime/rusthrc-owner.log` (`hrc-server.log` is the frozen Bun log), on a scratch in
  `serve.log` (148 `servedBy: "native"` lines, 2026-11-02, T-12291). All completed non-stream
  requests write a line, and since cfa24abd so does one the client abandoned (status 499, `code:
  client_cancelled`); a slow or cut-short body adds `http.response.slow`; `POST /v1/turns` lines carry
  `turnTiming` (features 1, 3, 4); streams log open/close.
  `grep '"event":"http.request"' ~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log | tail`
- `~/.bun/bin/hrc runtime sweep [--dry-run|--yes] [--older-than D] [--json]`: liveness-gates aged ready/busy runtimes
  (summary `matched`, `stale`, `terminated`, `skipped`, `errors`). `--transport hrcpty` protects an identified hrcpty
  supervisor; the separate lease aging pass handles broker or harness exits while the supervisor still exists (T-12303).
- `~/.bun/bin/hrc runtime prune --dispose-retained-evidence --runtime-id <id> --reason <text> [--yes] [--json]`: records
  an operator's disposition of held evidence (`disposed`, `operator_disposed`) and deletes nothing; a runtime with none
  held is 409 `retained_evidence_not_held`. Without `--dispose-retained-evidence` it is a usage error, and the unmarked
  HTTP forms are 400 (T-16753).
- `~/.bun/bin/hrc admin load-turns --file <jsonl> [--yes] [--json]` and `GET /v1/transcript-turns?scopeRef=…`: load and
  read turns kept past the window. Never `--yes` on live: a loaded turn can't be removed.
- `~/.bun/bin/hrc admin recover-prompts --file <jsonl> [--yes] [--json]` (18ba46ae, T-16741; `POST
  /v1/recovered-prompts`): adds user messages HRC never recorded, taken from the harness's session files, one JSON
  record per line `{rowUuid, sessionId, kind: opened_turn|mid_turn, submittedAt, deliveredAt, text, imageCount,
  sourceFile}`; starts no turn; previews unless `--yes`, and `--yes` writes permanent rows (never on live without the
  owner's say). On the scratch (2026-12-21, `T-17040/07-maintenance/drive-recover-prompts.txt`): an unknown harness
  session previews `runtime_not_found` ("no runtime on this node reported this session"), a bad `kind` `invalid`, the
  seat's own continuation key (`sessions.continuation_json.key`) `recovered` with the `runtimeId`, `invocationId`,
  `runId` and `anchorSeq` it would join, and nothing written (rc 0 each); `--yes` wrote one `turn.user_prompt` and a
  second `--yes` answered `already_recovered`. The prompt then folds into its turn in `monitor search` (feature 3).
- `hrc admin events drain` is deleted (4d951237, T-16819): `hrc admin events …` is `unknown command: events`, rc 2
  (2026-12-21).
- `~/.bun/bin/hrc runtime prune-window [--window D] [--max-minutes N] [--dry-run|--yes] [--json]` (5a27be45, T-12855): the
  mark-gated prune the nightly job runs (POST `/v1/runtimes/prune` `markGated: true`), which selects every
  unavailable runtime whatever its transport, hrcpty included. Since 66bcf5e0 it also admits terminal participant
  runtimes that cannot reattach (once skipped `external_lifecycle_owner`), releases held evidence whose frozen
  `release.json` is gone, and runs an orphan pass over rows with no runtime row; `--json` gains
  `deletedExternalTerminal`, `deletedAfterEvidenceSettled`, `orphanRuntimesDeleted`, `orphanRuntimesRemaining` and
  the `wouldDelete*` / `orphanRowsWouldDelete` dry-run twins (the human output omits them; scratch, 2026-11-30). Since 6f673aaf (T-16753) it also reports `turnsKept`, the turns under 64K characters it kept as transcript rows before deleting their events (`0` on the scratch dry-runs, 2026-12-21). It needs a window (`--window` or the daemon's
  `HRC_RUNTIME_PRUNE_WINDOW`) and the lake's `<state>/prune-mark.json`: on the scratch it answered
  `stopReason: no_window` (`detail.env`), and with `--window 1s` `no_mark` (`detail.path`), rc 0, nothing deleted
  (2026-11-16, `T-13633/09-new-verbs/drive.txt`). A concurrent second call is 409 `prune_in_progress` (source-only). Dead ready/busy hrcpty seats are staled
  by the daemon's own aging pass instead (source-only, 2026-11-02: `broker/maintenance.rs` `hrcpty_aging`,
  logged as `runtime.hrcpty_aging_complete`).
- `~/.bun/bin/hrc admin status --json`: prints `/v1/status .aspToolchain`. **Vacuous on native:** `crates/hrc-native/src/server.rs#status`
  hard-codes `{toolchainRootActive:false, binaries:[]}` (product gap T-12306, open). Live no longer shows the conflict:
  the job set `HRC_ASP_TOOLCHAIN_ROOT` on 2026-11-02 and has not since at least 2026-12-21, so prove the gap
  from the source line, not from this answer.
- `GET /v1/broker-releases` (feature 4) is the list ASP's release cleanup reads. Live on 2026-12-28: 19 releases,
  `running` 40, `revivable` 155, `paused_needs_disposition` 15; the last needs `runtime prune
  --dispose-retained-evidence` by an operator, and holds its releases until then.
- `~/.bun/bin/hrc runtime diagnostics [selector] [--json]`: `first_turn_missing` watchdog trips (read-only).
- `~/.bun/bin/hrc capture status <target> --json`: the broker-authoritative capture state (`open`, `deferredCount`); native
  also projects that state into the DB, so it is a scratch verb (source-only, 2026-11-02:
  `crates/hrc-native/src/server/turns/io.rs#capture_status`).
- `~/.bun/bin/hrc admin broker-verify candidates <scopeRef> --json`: `{scopeRef, candidates: [{schema, invocationId,
  runtimeId, runId, generation, driver, brokerDriver, state, …}]}`; native reads `state.sqlite` read-only
  directly, no daemon (source-only, 2026-11-02: `crates/hrc-cli/src/admin/broker_verify.rs#candidates`).
- `~/.bun/bin/hrc admin worktrees audit --json` (`mode`, `projectsInspected`, `results`, `summary`): completed-task linked
  worktrees. It calls `~/.local/bin/wrkq` by path since 6cf48b52 (T-12759, completed; `crates/hrc-cli/src/admin/worktrees.rs#wrkq`),
  so it works in a prae seat and even with `PATH=/usr/bin:/bin`: `mode dry-run`, `summary {matched 9, wouldPrune 2,
  skipped 7}`, rc 0 (2026-11-16; it failed `spawnSync wrkq ENOENT` through 2026-11-09). `worktrees prune` (native)
  is not driven.
- A `sweep-zombies` that takes a lost run from a seat whose broker still answers returns the runtime to `ready`, not
  `stale` (7278774b), and a broker event read back offline is compared by content, so it no longer records
  `projection_halted` for a complete runtime (aa96acde) (both source-only).
- Nightly retention is native (`ledger_prune/retention.rs`): backups, three metadata
  tables, first-turn bundles, mark-gated runtime prune, PASSIVE checkpoint and
  incremental vacuum.
  The 04:00–04:25 local schedule produces `retention.report` and `prune.report` (component `maintenance`), one
  each per night at 10:00–10:01Z: 2026-11-12..15 all `stopReason: complete`, retention `pagesReturned 20000`,
  `maxWriteHoldMs` 61–77, prune `eligible` = `deleted` 35–158, `window 14d`. The live log rotates, so read the
  `rusthrc-owner.log.*.gz` siblings: the current file starts after the last run and holds neither line
  (2026-11-16, `T-13633/07-maintenance/drive-extra.txt`). 2026-11-18..22 were all `complete` too, prune `deleted`
  9–145 with `maxWriteHoldMs` 81–740 and retention `maxWriteHoldMs` 53–612 (T-14430). After 66bcf5e0 the 11-29
  prune deleted 2204 (407 of them orphan runtimes; the source read counts 1947 external-terminal and 162 evidence
  settled) at `maxWriteHoldMs` 1149, against 54 on 11-28 on the old build; expect the counts to fall once that
  backlog is gone. Only 7 rotated files are kept (oldest 2026-11-28 on 2026-11-30), so a pass sees one to
  three nights (one on 2026-12-07; one on 2026-12-14, when the files reached back about a day and a half: 12-13
  `complete`, prune `deleted` 130, `maxWriteHoldMs` 662, retention 20000 pages, hold 481 ms;
  `07-maintenance/drive-live-retention.txt`). On 2026-12-21 the 08:40Z read held no night: the oldest of the 7 files
began 2026-12-20T18:15Z (the current file grew 57 MB in 3.3 h), so the 12-20 reports were gone within a day (product
gap T-17063). If the rotated files no longer reach back to the last 10:00Z, read the next night live after 10:01Z.
That night (`T-17040/07-maintenance/drive-nightly.txt`) wrote `prune.report` `complete`, `eligible` = `deleted`
157, `turnsKept` 814 (6f673aaf: turns kept as transcript rows before their events go), hold 916 ms, `window 14d`,
and `retention.report` `complete`, 20000 pages, hold 108 ms, `imagesRemoved` 0 (T-16986: seat images older than
7 days are aged out). On 2026-12-28 at 08:37Z the 7 files reached back 27 h and held the 12-27 night: both reports
`complete`, prune 29 of 29, `turnsKept` 34, hold 181 ms; retention 4986 pages, hold 82 ms
(`T-17823/07-maintenance/drive-nightly.txt`). The daemon's session sweep logs
  `session.retention_sweep_complete` (off with `HRC_SESSION_RETENTION_SWEEP_ENABLED=0`; since 2c2a4223 an annotation delete no longer
  postpones its idle archive, feature 4).
- The node-local Praesidium `seat-retirement` module decides eligibility,
  including task completion and idle windows. HRC exposes `POST /v1/runtimes/retire`
  to the module, checks runtime guards and the last activity fence, and logs
  `runtime.seat_retired` with `source: seat-retirement-module`. Its refusals are 409 with `code`
  (`active_run`, `nonterminal_run`, `external_lifecycle_owner`, `not_ready`, `attached_client`, … ; live census on 2026-11-30: 15 × 200,
  5 `active_run`, 2 `external_lifecycle_owner`, 1 `not_ready`, 0 `attached_client`; 208 × 200, 36
  `external_lifecycle_owner`, 10 `not_ready` in the logs kept on 2026-12-07; 181 × 200, 16 `not_ready`, 10
  `external_lifecycle_owner`, 7 `nonterminal_run` on 2026-12-14). Since a295f100 `attached_client`
  holds only while someone typed into a read-write pane within 30 min (`humanIdleMs`); an attached, untouched viewer
  no longer protects the seat (source-only beyond the census). The door refuses every other caller 403 (feature 4).
  `crates/hrc-native/e2e/seat_retirement.py` drives the door and the separate hrcpty aging pass
  against a private native daemon.
- Launchd `com.praesidium.reap-headless-ghostmux` runs every 30 min and reaps
  eligible tmux-backed Ghostty panes idle more than 30 minutes, with
  `source: close-headless-ghostmux`. The viewer owns pane teardown.

## How to get to it

Writes and per-scope reads on a native scratch (`hv run <task> -- ~/.bun/bin/hrc admin …`); `--dry-run` repairs, reports
and projections on live. The Bun prune script is retired (888278a0); the scratch's mark-gated prune is
`runtime prune-window`.

## Driving it

```bash
T=tabularasa@hrc-runtime:hvprobe
hv run <task> -- ~/.bun/bin/hrc admin runs sweep-zombies --dry-run --json | tail -1
hv run <task> -- ~/.bun/bin/hrc admin runs reconcile-active --dry-run --json | tail -1
~/.bun/bin/hrc admin runs sweep-zombies --dry-run --json | tail -1       # live, read-only
~/.bun/bin/hrc admin metrics report --since 1h --json | jq -c keys
~/.bun/bin/hrc admin metrics routes --since 1h --by client --json | jq -c '{diag: .diagnostics, top: [.rows[:3][]? | {client, count, records}]}'   # native rows since fda12fed
ls ~/praesidium/var/state/hrc/metrics/ | sed -E 's/-[0-9].*//' | sort | uniq -c   # rusthrc-server files exist
~/.bun/bin/hrc admin status --json | jq -c .                              # {"toolchainRootActive":false,"binaries":[]}
~/.bun/bin/hrc runtime diagnostics --json | jq -c '(.trips // .) | length'
hv run <task> -- ~/.bun/bin/hrc capture status $T --json
hv run <task> -- ~/.bun/bin/hrc admin broker-verify candidates agent:tabularasa:project:hrc-runtime:task:hvprobe --json | head -c 700
hv run <task> -- ~/.bun/bin/hrc runtime sweep --dry-run --json | tail -1
hv run <task> -- ~/.bun/bin/hrc runtime prune --yes; echo rc=$?        # usage error naming prune-window
sqlite3 -readonly /tmp/hv/<task>/state/state.sqlite "select runtime_id, transport, status from runtimes where status='terminated'"   # the control
~/.bun/bin/hrc runtime sweep --dry-run --json | tail -1                  # live, read-only
hv run <task> -- ~/.bun/bin/hrc runtime prune-window --dry-run --json; hv run <task> -- ~/.bun/bin/hrc runtime prune-window --window 1s --dry-run --json   # no_window, no_mark
~/.bun/bin/hrc admin worktrees audit --json | jq -c keys
# Native C1b acceptance, offline copied store only (not in verify gate):
python3 crates/hrc-native/e2e/nightly_retention.py --binary <built-rusthrc> --source <offline-state.sqlite> --out <artifact-dir>/retention
# After operator deployment, inspect the actual owner log for both nightly reports:
for f in $(ls -tr ~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log.*.gz); do gzcat $f | rg '"event":"(retention|prune).report"'; done   # rotated logs
```

## Gotchas

- **Show eligible and protected rows.** For hrcpty maintenance, record the runtime rows and supervisor state before
  the drive. Aged, unencumbered terminal rows with no supervisor should be prunable. The reported omission on
  2026-11-02 (T-12291) was fixed in T-12303.
- **C1b is daemon-owned (T-13046).** At 04:00 local it ages backups, deletes eligible
  buffers/dispositions/stop counters, ages first-turn bundles, runs the mark-gated prune,
  then returns at most 20,000 free pages in chunks of at most 100. Every phase shares
  the 04:25 deadline. No window/no mark skips only the ledger prune; require both
  `retention.report` and `prune.report`, and check largest write hold (retention's `MAX_WRITE_HOLD` 500 ms; the
  prune's batches aim at ~250 ms but one runtime is the floor, so its `maxWriteHoldMs` can exceed both by design:
  418, 863, 200 and 1114 ms on 2026-11-12..15, 1149 on the 11-29 backlog night, `docs/state-retention.md`), deleted
  counts and pages returned. A fresh store with no eligible rows proves only scheduling.
  Use the keep-manual real-store differential for deletion evidence, with APFS clones
  under /tmp and relocated absolute paths. The old LaunchAgent is retired only after
  deploy readback proves the new running sourceCommit; `just install` alone does not
  activate this change or retire a job. This skill never alters installed jobs.
- **The native CLI no longer panics when a pipe reader closes early** (36e30532; T-12760 completed). Live
  `runtime list --json` (1.8 MB) piped to `head -c 5` exits 0 with no panic text (2026-11-23); through 2026-11-16 it
  printed `write stdout: … Broken pipe` as a panic (now handled by `crates/hrc-cli/src/metrics.rs#stdout`) and exited 1. A check needs
  output bigger than the 64 KB pipe buffer: a 39 KB `monitor events` piped to `head -c 200` passes either way.
- The dry-run `admin runs` verbs on live answer `matched: 0` in steady state; a non-zero `matched` is the signal
  to inspect the rows (2026-10-05 `reconcile-active` matched a `run_abandoned_by_runtime` run on
  `clod@wrkq:T-10327`, T-10350). This skill never `--yes`es live.

## Proven when

Each verb answers its documented shape on the scratch (zero matches on a clean scratch), `capture status`
names the scratch runtime with `state: open`, `broker-verify candidates` lists each scratch invocation,
`runtime prune-window` stops at `no_window`/`no_mark` on the scratch, the rotated live log holds a `complete`
`retention.report` and `prune.report` per night the rotated files still hold, and the open product gap (status vacuous T-12306) still reproduces or is gone with a commit to cite.
T-12303 covers hrcpty maintenance on a native scratch (artifact directory `T-12303`).

Driven 2026-12-28 (T-17823 upkeep) on a native scratch (release-20261227050647312-72593, 90fd93c2) and live read-only (both `admin runs` dry-runs 0 on
each; live `runtime sweep --dry-run` matched 0; 7 diagnostics trips, the newest 2026-12-27; `prune
--dispose-retained-evidence` 409 and the bare `prune --yes` usage error; `prune-window` at `no_window`/`no_mark`;
worktrees audit 7 matched, 5 would prune; `recover-prompts` previews and one scratch `--yes`; `participants release`
refusals; the 12-27 night): evidence
`~/praesidium/var/wrkq-artifacts/T-17823/{07-maintenance,evidence/t-17823}`.
