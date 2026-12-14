---
name: verify-hrc-runtime
description: Launch, check, drive and prove any HRC runtime feature (server health, runtime lifecycle, turns and monitor, the HTTP API, placement and federation, install and release, maintenance, attach) against the installed build, with evidence that survives. Use when changing, operating, debugging or grading hrc-runtime, or before claiming an HRC change works.
---

# verify-hrc-runtime

An HRC claim is proven by driving the installed `hrc` and its daemon and keeping the evidence. This skill
gives the one way to do that. [features/README.md](features/README.md) maps the eight features; each feature
file tells you how to reach the feature, drive it, what bites, and what "proven" looks like.

Only the hrc-runtime project composes this skill: `asp-targets.toml` in the hrc-runtime repo merges it into
clod, cody and the foundry resident when they run in project hrc-runtime.

## Launch

Scratch or live:

- **Scratch (the default for anything that writes).** `hv scratch up --name <task>` copies the installed
  release to `/tmp/hv/<name>/release` and starts the copy's `bin/rusthrc server serve` in a fresh
  ghostmux tab. Native boot creates and migrates a private `state.sqlite` under the store lock before
  binding, on its own runtime and state roots (`/tmp/hv/<name>/run`, `/tmp/hv/<name>/state`) and its own
  wrkq store (`/tmp/hv/<name>/wrkq`), then waits until it answers `server status`.
  Native is the only engine; no Bun executable or deleted TypeScript owner packages are needed.
  Run every `hrc` verb against it with
  `hv run <name> -- ~/.bun/bin/hrc …`. It is a real daemon with a fresh store: it births real harness runtimes (through
  the live aspd, which only prepares), and it never touches the live `state.sqlite`, ledger, ACP webhook or
  federation. Use it for starts, turns, sends, terminates, resumes, sweeps, captures and the HTTP API.
  - **Never run a daemon from the installed or owner tree.** A Bun daemon started from a release under
    `hrc-runtime-releases` reported `release.mode: atomic` and pruned that tree when it started; one deleted
    production's running release on 2026-10-26 (04:50Z, EN-36056). `rusthrc`
    prunes nothing, but from a production tree it pins itself to that release. The copy reports `unmanaged`
    (`releaseId` null in status; `hv scratch up` prints `engine`, `binaryPath`, `copyOf` and `sourceCommit`),
    `hv` refuses a root that names `hrc-runtime-releases`/`hrc-owner` or a copy carrying an
    `hrc-runtime-current` link, and it stops and refuses `atomic_release` if status ever says `atomic`. Record
    both release trees before and after a pass (`ls ~/.bun/install/hrc-runtime-releases/` and
    `ls ~/praesidium/var/hrc-owner/hrc-runtime-releases/`); neither may change.
  - The launcher drops every inherited `HARNESS*`, `TMUX*`, `HRC_*`, `AGENT*`, `ASP_*`, `CLAUDE*`, `CODEX*`,
    `WRKQ*` and `XPC_SERVICE_NAME` variable and sets `HRC_LAUNCHD_LABEL=hv.scratch.<name>` before it sets its
    own. Its daemon PATH appends `~/.local/bin` for internal owner clients; the
    calling shell keeps its filtered PATH. No child reaches the caller's broker, tmux server, the live ledger or the production launchd job (a
    native daemon whose `XPC_SERVICE_NAME` equals its label answers a granted stop with `launchctl bootout` of
    that job). Lifecycle project publication requires a validated atomic
    release on the canonical production runtime/state roots. A scratch keeps its local lifecycle facts
    but does not post `server.started` or `server.stopped`; native advances its excluded publication cursor.
    `HRC_WRKQ_DB` still isolates session facts and other ledger traffic: posts fail against the empty
    private store, which is the isolation working: since 7a094593 the store's permanent refusal
    logs `session_project_event.rejected` (warn, "project must resolve to a project") and the post is skipped,
    beside `project_registry.refresh_failed` (20 and 14 lines on 2026-11-09); older releases log
    `session_project_event.post_failed`, and releases older than the lifecycle publication gate also
    `server_project_event.post_failed`.
    The runtime config path is `/tmp/hv/<name>/state/federation.json`, not a repo file;
    `hv scratch up` does not create it, and the launcher scrubs any inherited `HRC_PEER_CONFIG_FILE` override.
    With that config absent the scratch is single-node (derived nodeId `max3`, the same as live: tell them
    apart by `.node.nodeIdProvenance` and `.node.configExists`).
  - Birth the blank agent `tabularasa@hrc-runtime:<slug>` (claude via `claude-hrcpty`, no spaces) with a
    one-word prompt ("Reply with exactly the word OK and nothing else. No tools."). Each turn is a real model
    call. Its seat runs under `hrc-pty`, not tmux (features 2 and 8).
  - `hv run` changes nothing but the two roots, so the CLI still runs as your seat (`HRC_RUNTIME_ID` set). Doors
    gated to a module or the operator (`hrc restart`, `/v1/seats/*`, `/v1/runtimes/retire`) therefore refuse
    `not_authorized` on a scratch too (since 7910b776). Drive the refusal; never unset the runtime
    variables or hand-set `x-hrc-principal-ref`/`--as` to pass as the operator: mark the success leg `needs
    operator` (feature 2).
  - The daemon runs in a ghostmux tab to keep it out of your harness's environment. `rusthrc server serve`
    has no harness guard (feature 1); the scrub is what keeps a scratch's births clean. Don't unset your own
    shell's variables to start one by hand; use `hv`.
- **Live (read-only).** The launchd daemon (`com.praesidium.hrc-server`, socket
  `~/praesidium/var/run/hrc/hrc.sock`). On it run `~/.bun/bin/hrc server status`, `~/.bun/bin/hrc doctor`, `~/.bun/bin/hrc target locate`,
  `~/.bun/bin/hrc monitor show|watch|events|transcript|stats|search`, `~/.bun/bin/hrc runtime list|inspect|diagnostics`,
  `~/.bun/bin/hrc admin metrics report|routes`, `~/.bun/bin/hrc target bindings` and dry-run `admin runs`. Its log is
  `~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log` (JSON lines `{ts, server:"rusthrc", level, component,
  event, data}`), rotated to `rusthrc-owner.log.<stamp>.<pid>.gz` siblings (read those for anything older than the
  current file, such as the nightly `retention.report`); `hrc-server.log` there is the Bun owner's, frozen at 2026-10-26T15:37Z. Use live when the claim is about the installed node itself: its release, its federation, its
  bindings.
- **Never** restart or stop the live daemon (`~/.bun/bin/hrc server restart|stop`), run `just install`, publish, deploy
  or retire on live from this skill. Those belong to Mable primary (restart) and the install doctrine
  (`~/praesidium/build_deploy_guide.md`). When a drive needs one, write the step down, mark it
  `needs operator`, and drive what you can around it.
- Test **what is installed.** `hv` runs the installed `hrc` CLI (`~/.bun/bin/hrc` → the current release's
  `bin/rusthrc`, the native CLI) and a byte copy of that release as the scratch daemon, not the checkout. A
  change is not testable here until it is installed; until then say so. Since 2026-10-26 production is native
  on both sides: the live daemon is `rusthrc server serve` from the owner tree's
  signed fixed exe (`~/praesidium/var/hrc-owner/bin/rusthrc`, a re-signed copy of the owner current release's bin,
  since the plist switch seen 2026-11-16; feature 6) and the CLI is `rusthrc`. Every CLI verb, its help and grammar errors are native; the hand-maintained
  `crates/hrc-cli/surface.json` owns the grammar. The CLI has no Bun fallback.
  `admin events drain` refuses incompatible ledgers without migrating: unsupported
  baseline/ahead sets name the runner's refusal, and pending forward migrations
  require `rusthrc store migrate <path>` before draining again. To tell
  which daemon answered a socket read, read the serve log's `server.listening` line (`owner: "rusthrc"`) or the
  per-request `http.request … servedBy: "native"`; `.api.listenSocketPath == .api.socketPath` is hard-coded
  on native and proves nothing (feature 1).

## Doctor

Always start with `~/.bun/bin/hrc doctor` (read-only) and `~/.bun/bin/hrc server status`, and run them again after anything
surprising. On a scratch: `hv run <name> -- ~/.bun/bin/hrc doctor`.

```bash
~/.bun/bin/hrc doctor                         # + ok, ~ warn, x fail; exit 0 unless a fail (--strict: warns too)
~/.bun/bin/hrc server status --json | jq '.release | {mode, releaseId, runningEqualsInstalled, src: .hrcBuild.sourceCommit}'
hv run t-xxxxx -- ~/.bun/bin/hrc doctor       # scratch: single-node, no bindings
```

On max3 `~/.bun/bin/hrc doctor` prints one `+ placement-policy` row counting dormant bindings whose declared policy
is unreadable (499 on 2026-12-07, 505 on 2026-12-14) and one `+ federation-peer:<node>` row per peer. It warns (`~ placement-policy`,
one row per cause) only for bindings with a live runtime, which is registry data, and `~ placement-skew` when a busy
host cuts the 20 s bindings scan (feature 5). Neither is a reason to stop, and
`--strict` turns them into exit 1 (rc 0 on 2026-11-23, feature 1). Every `~/.bun/bin/hrc server status
--json` path is nested (`.release.runningEqualsInstalled`, `.node.nodeId`); a top-level read answers `null`
for a path that doesn't exist. `~/.bun/bin/hrc info` lists the paths.

## Drive

1. Find the feature in [features/README.md](features/README.md) and read its file.
2. Doctor.
3. Drive it with `hv` and `hrc`, as the file's "Driving it" shows, recording each step with
   `hv rec <artifact_dir>/NN-<feature>/drive.txt '<command>'` as you go ("Evidence" below).
4. Check the file's "Proven when" against what you captured.
5. If the drive disagreed with the file, fix the file (Gotchas, with date and evidence) in the same change.

`~/.bun/bin/hrc --help` (agent view), `~/.bun/bin/hrc --human --help`, `~/.bun/bin/hrc admin --help` (the full cellar), `~/.bun/bin/hrc info` and
`~/.bun/bin/hrc <cmd> --help` give the live surface. `docs/cli-reference.md` describes the main workflows.

## Evidence

- **The installed surface, not a unit test.** A claim is proven by the installed build driven end to end and
  observed in its own outputs: `~/.bun/bin/hrc server status --json`, `~/.bun/bin/hrc monitor` (the lifecycle log and the
  invocation ledger), `hrc_events`, the pane (`~/.bun/bin/hrc peek`, ghostmux capture), the HTTP responses.
- **Grade a turn from the ledger, not the start response.** `~/.bun/bin/hrc start --json` answers at `accepted`; the
  turn's proof is `turn.completed` for its `runId` and the final `turn.message` (`~/.bun/bin/hrc monitor watch`,
  `~/.bun/bin/hrc monitor transcript`), or the `terminal.finalMessage` of `~/.bun/bin/hrc turn --wait final` on a warm seat (on a cold
  scope `--json` prints `render_frame` lines instead; feature 3 Gotchas).
- **An artifact that survives,** under your task's `artifact_dir` (`~/praesidium/var/wrkq-artifacts/<task>/`),
  in one layout:
  - `NN-<feature>/drive.txt` per feature, written by `hv rec`: a `## <UTC time>` line, `$ <command>`, its
    output and `exit <code>`, so the file reruns as written;
  - `evidence/<scratch name>/` per scratch, from `hv evidence <name> <artifact_dir>/evidence/<name>` before
    `hv scratch down` (`serve.log`, status, runtimes, sessions and an `hrc_events` dump). One scratch usually
    serves several features;
  - `live/` (or the feature's drive.txt) for reads against the live daemon.

  Never put evidence inside the scratch root, which `down` removes; `hv evidence` refuses that.
- **Repeatable.** Someone else can rerun `<artifact_dir>/NN-<feature>/drive.txt` on a fresh
  `hv scratch up` and see the same end state. Runtime ids differ per birth; read them from the start output.
- **Reproduce before you fix.** For a defect, capture the failing drive first. If you can't reproduce it,
  say so and show what you ran.
- **Name what you couldn't drive,** and the concrete prerequisite that stopped you (for example `needs
  operator: just install` or `needs operator: ~/.bun/bin/hrc server restart`).
- **Prove a negative with a discriminator.** A command that answers the same whether the thing is there or
  not proves nothing (`jq` on a missing key is `null`; `turn-finished` armed after the turn exits 20 on
  timeout, not "never finished"). Show the control case beside the subject.

## Cleanup

`hv scratch down <name>` terminates every non-terminated runtime on the scratch, stops the daemon it
started (SIGTERM, then SIGKILL after 5 s), closes its ghostmux tab and removes `run/`, `state/`, the release
copy and the wrkq store. It keeps
the daemon's log (serve.log), the launcher script hv wrote for it and its start time (up_at) in
`/tmp/hv/<name>/` for a post-mortem; they are scratch files, not repo paths. A terminated harness can still
name `/tmp/hv/<name>` for a few seconds after `down` returns (a resumed claude for ~3 s on 2026-10-05;
one process still at +5 s and none at +20 s on 2026-10-19; one, gone before it could be listed,
at ~+20 s and none at ~+30 s after a native hrcpty scratch on 2026-11-02; 1 at ~+27 s and 0 at ~+60 s
on 2026-11-30, and the same shape on 2026-12-07), so recheck before calling the scratch clean. A birth also leaves
`<project>_<agent>` directories outside the scratch root, in `~/praesidium/var/spaces-repo/codex-homes` and the agent's
`var/state/projects`; the tabularasa ones predate any pass and are shared, so remove only one your probe created.
`--dry-run` prints the plan first. `hv scratch list` shows what is up. Close any other ghostmux tab you opened
(`ghostmux kill-surface -t <id> --force`) and confirm no process still names the scratch:
`ps -axo pid,command | grep -c '/tmp/hv/<nam[e]>'` (0 when clean). Bracket one character so the grep doesn't
count itself, and keep the plain path out of the rest of that command line: `hv rec` runs it under `bash -c`,
whose argv is in `ps` too. On 2026-10-19 a check recorded in the same `hv rec` as `HV_HOME=<root> hv scratch
down` counted 4 processes that were only the probe itself; alone, it counted 0.

## Maintain

The upkeep pass keeps this skill true: index hygiene, one source read per feature, a drive of every
feature, triage (doc drift, harness gap, product gap), at most one commit, and a `verify.upkeep` fact at the
end. The procedure is [MAINTAIN.md](MAINTAIN.md).

## Helpers

`hv` (in this directory) is the one helper. Every verb except `run` and `rec` prints one JSON object; a
refusal prints `{error, message, next}` and exits 1. Put it on your path or call it by its path:
`~/praesidium/hrc-runtime/spaces/verify-hrc-runtime/skills/verify-hrc-runtime/hv`.

| Verb | Invocation | Does |
| --- | --- | --- |
| `scratch up` | `hv scratch up [--name N]` | Copies the installed native release to `/tmp/hv/N/release`, migrates a private wrkq store in `/tmp/hv/N/wrkq`, and in a new ghostmux tab with a scrubbed environment execs `<copy>/bin/rusthrc server serve`. Native boot creates/migrates `/tmp/hv/N/state/state.sqlite`. Waits up to 30 s for `server status`, prints name, engine (`native`), root, pid, surface, socket, stateRoot, binaryPath, releaseMode, copyOf and sourceCommit. Boot exit refuses `daemon_exited` with serve.log's last line; atomic mode is stopped and refused `atomic_release`. N defaults to `hv` and is lowercased |
| `scratch down` | `hv scratch down N [--dry-run]` | Terminates N's live runtimes, stops its daemon, closes its tab, removes `run/`, `state/`, `release/` and `wrkq/` |
| `scratch list` | `hv scratch list` | Every scratch under `/tmp/hv` with pid and liveness |
| `run` | `hv run N -- CMD…` | Runs CMD with only `HRC_RUNTIME_DIR` and `HRC_STATE_DIR` pointed at N, so `hrc` and `curl` address the scratch. Refuses `not_up` without a socket |
| `env` | `hv env N` | Prints the two `export` lines, for a shell or a ghostmux `--command` |
| `rec` | `hv rec FILE 'CMD'` | Runs CMD under `bash -c`, appends `## <UTC>`, `$ CMD`, output and `exit N` to FILE, echoes the output and returns CMD's exit code |
| `evidence` | `hv evidence N DIR` | Copies `serve.log`, the launcher generated by `hv scratch up` at `/tmp/hv/N/launch.sh` (to `DIR/launch.sh`), and the hrcpty supervisor logs (`run/logs/hrcpty/*.log`, into `hrcpty/`) and writes status, runtimes, sessions and an `hrc_events` dump into DIR |

`HV_HOME` overrides `/tmp/hv`; keep it short (feature 2: a long root fails each birth with "broker socket path too long" on native). `HV_ASPD_SOCKET` overrides
the aspd socket the scratch prepares through.
