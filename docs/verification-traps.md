# Verification traps: commands that answer confidently while checking nothing

Moved from the root `AGENTS.md`; linked from there and from [README.md](README.md).

The failures below all read as a clean result. A probe
that cannot fail is worse than no probe, because it manufactures confidence: on
2026-09-06 the first four turned up in a single day's work, twice producing a
"finding" that did not exist and once nearly stranding a landing. Before citing
any verification, ask what output it would produce if the thing being checked
were absent — if that output is indistinguishable from success, the check is not
one.

- **A missing key is not a null value.** `hrc server status --json` has no
  top-level `runningEqualsInstalled`; it lives at `.release.runningEqualsInstalled`
  and `.api.release.runningEqualsInstalled`. Querying the top level returns
  `null` in jq, just like an explicit null. For the installed node, check
  `prae node get --json | jq -e '.result.status.release | .mode == "atomic" and .runningEqualsInstalled == true'`.
  To distinguish a missing field from a mismatch, inspect
  `.result.status.release | has("runningEqualsInstalled")`.
- **`_` is a wildcard in SQL `LIKE`.** `LIKE '%submission_…_50%'` matched
  essentially every event on the runtime and returned 110 KB of noise that looked
  like data. Use `json_extract(col, '$.id') = '<literal>'` for an id.
- **A dirty-tree list is a snapshot of a tree several agents are mutating.**
  `just install`'s refusal is the authoritative read AT THE INSTANT IT RAN, and
  the tree moves underneath it — a reverted edit leaves no commit, so
  `git log -1 -- <path>` afterwards cannot see that the file was ever dirty and
  will contradict a correct report. Re-read when you act; never carry a snapshot
  into an attribution about who is holding what.
- **Never integrity-check a `cp` of the live state DB.** `state.sqlite` is
  WAL-mode and the daemon writes continuously, so a plain `cp` (even with the
  `-wal` sidecar) can produce a torn copy. `PRAGMA integrity_check` can then report
  `wrong # of entries in index` even when the live store is sound.
  Snapshot with `sqlite3 -readonly <db> "VACUUM INTO '<snap>'"`, which is
  consistent. Run `PRAGMA integrity_check` on that snapshot and require `ok`.
  Use the snapshot for migration dry runs too.
- **A pipeline can hide a rejected push.** Without `pipefail`, the status of
  `git push | tail -3` comes from `tail`. Run `git push` directly and check its
  exit status. Confirm that `git status -sb` shows no `ahead` against the
  intended upstream. Another agent may have pushed while you were working.
- **`runtimes.updated_at` alone cannot identify a turn.** The broker controller
  schedules a probe every five seconds while bound. That interval gives no
  guarantee about when a runtime row changes. Compare `status`,
  `active_invocation_id`, and `runtime_state_json.broker.brokerPid` for the same
  runtime. Check events over the interval to catch changes between snapshots.
- **A warmup count hides which brokers failed.** `broker.warmup.complete`
  reporting the same `attached`/`total` after a restart says nothing about
  whether the SAME runtimes are unreachable, and its `byCategory` counts name no
  runtimes. Read the per-runtime `broker.warmup.runtime` lines and diff the ids
  in category `ipc_unreachable_nonterminal` against the known set; a new id at
  an unchanged count is a regression.
- **The start response is not turn evidence.** On the headless route
  `hrc start --wait completed --json` returned `runtime.terminal: null` and no
  `finalMessage` for a turn that completed. Grade a turn from `hrc_events`: the
  final `turn.message` content and a `turn.completed` row for that `run_id`.
