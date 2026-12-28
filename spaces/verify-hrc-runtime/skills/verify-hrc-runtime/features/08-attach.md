# 8. Attach

A human (or ghostmux) joins a live runtime's terminal and leaves it running. A claude seat (`claude-hrcpty`,
which `tabularasa` is) runs under an `hrc-pty` supervisor, so attach means an `hrc-pty attach` client on the
seat's socket, not tmux. Code: native CLI `crates/hrc-cli/src/launch/entry.rs` (attach dispatch: runtimeId
descriptor, `--dry-run`, `run`) and `launch/terminal.rs` (resolve, POST `/v1/runtimes/attach`, Ghostty bind,
spawn the argv and wait); daemon `crates/hrc-native/src/server/projection/surfaces.rs` (POST
`/v1/runtimes/attach`; hrcpty descriptor, tmux `:tui` path), `server/turns/io.rs` (GET `/v1/attach`),
`server/broker/hrcpty.rs` (attach argv, supervisor log path); client and supervisor `crates/hrc-pty/src/attach.rs`,
`attach_seat.rs` (`attach --seat`), `serve.rs`; seat streams `server/projection/seat_streams.rs` (GET
`/v1/streams/open`) and the CLI's `commands/seat_screen.rs`. Docs: `docs/cli-reference.md` ("Start and attach"), `docs/isolated-daemon-smoke-recipe.md`.

## Sub-features

- `~/.bun/bin/hrc attach <scope>` in a TTY: picks the scope's latest runtime, POSTs `/v1/runtimes/attach` and spawns the
  returned argv, `<release>/bin/hrc-pty attach --socket <run>/bipc/<hash>/hrcpty.sock`, which puts the tty in
  raw mode and relays bytes. The supervisor log `<run>/logs/hrcpty/<rt>.log` records `event client.attached
  {attachId, readOnly: false}`. Leaving = SIGTERM the client (`pgrep -fl 'hrc-pty attach --socket
  <run>/bipc'`): the log adds `client.detached`, `hrc` exits 0 with no banner, the runtime stays `ready`
  (2026-11-02, T-12291; again 2026-11-30). The descriptor's `argv[0]` is the release copy, but on an owner node
  since c6bc8c22 the seat's supervisor runs from `~/praesidium/var/hrc-owner/bin/hrc-pty` (feature 6): find a live
  seat's supervisor by `hrc-pty serve --socket <its bipc>`, not by release path. A scratch's supervisor runs from
  its own release copy (2026-11-30).
- `~/.bun/bin/hrc attach <runtimeId>`: prints the attach descriptor JSON (GET `/v1/attach`) and never attaches, TTY or not:
  `{transport: "hrcpty", argv: [<release>/bin/hrc-pty, attach, --socket, <run>/bipc/<hash>/hrcpty.sock],
  bindingFence: {generation, hostSessionId, runtimeId, supervisorPid}}`; no windowId, paneId or `:tui`.
  Concurrent callers each get a whole descriptor (b6468220, T-10760; 2026-11-02, T-12291). Only an id starting
  `rt-` takes this form; any other selector is a scope. The daemon runs a lease liveness reconcile first, which
  can stale a dead seat (source-only, 2026-11-16: `crates/hrc-native/src/server/turns/io.rs#attach`). The HTTP door also takes
  `GET /v1/attach?scopeRef=<scopeRef>[&laneRef][&mode]`: on the scratch it returned the same hrcpty descriptor,
  and both selectors together are 400 "scopeRef and runtimeId are mutually exclusive" (2026-11-16); a peer-homed
  scope (`mode=read-only` adds `--read-only` only there: a local seat's argv came back without the flag, read-write,
  on 2026-12-07, 2026-12-14 and 2026-12-28, product gap T-15946; `mode=x` is 400) answers `{transport: "hrc-stream", node, argv: [hrc-pty, attach, --seat, <scope>, --lane, <lane>]}`
  (source-only: `crates/hrc-native/src/server/projection/surfaces.rs#seat_descriptor`). `GET /v1/presentation/runtimes` rows carry attach discovery
  `{transport: hrcpty, node, streams: [pty, screen], modes: [read-only, take-control]}` (2026-11-16).
- `~/.bun/bin/hrc attach <scope> --dry-run [--json]`: the static local plan, `{dryRun, scope, sessionRef, runtimeLookup,
  recovery, action, serverConsulted: false}`; its `recovery` text still says detached OpenAI sessions
  "materialize a fresh tmux runtime". `attach <runtimeId> --dry-run` is a usage error: "attach --dry-run expects
  a scope, not a runtimeId", rc 2 (2026-11-02, T-12291).
- `~/.bun/bin/hrc attach <scope> </dev/null` (no TTY) on an hrcpty seat does **not** fail: the client runs as a read-write
  client with nothing to read and hangs (`timeout 5` → rc 124); when killed it leaves no client behind (a
  `client.attached`/`client.detached` pair ~5 s apart in the supervisor log) (2026-11-02, T-12291).
- `~/.bun/bin/hrc run <target>`: start-or-reattach and attach; interactive only (without a TTY it refuses, rc 2, 2026-12-07;
  not driven separately: its attach half is
  this feature, its start half is feature 2). `run --attach-only` is `attach`: on an `rt-` id it printed the same
  hrcpty descriptor (four fence keys) and with `--dry-run` refused rc 2 (2026-11-09, T-12756).
- A scope with no session refuses "no session exists for "<scope>". Start one with: hrc start <scope>", rc 1
  (2026-11-09, T-12756); one with no live runtime says to resume, and every candidate unavailable is
  `runtime_unavailable`, rc 1 (source-only, 2026-11-09: `crates/hrc-cli/src/launch/terminal.rs#attach`).
- Caller attribution (d1505962): the `hrc-pty attach` client runs with `PRAESIDIUM_CALLER=hrc-cli`, the supervisor
  with `rusthrc`, its `harness-broker` child with `hrc-pty`, and the claude child has none (`env_remove`,
  `crates/hrc-pty/src/serve.rs#spawn`; walked by pid on the scratch, 2026-11-09). The attach request logs
  `route: /v1/runtimes/attach, caller: <your seat>`.
- tmux seats (codex `harness=codex`, e.g. arris): the argv is `tmux -S <run>/btmux/<driver>--<rt>.sock
  attach-session -t hrc-<driver>-<rt>:tui`, a `tmux detach-client` prints `[detached (from session …)]` and exits
  0, the descriptor fence has windowId/paneId, and a scope with no TTY fails `open terminal failed: not a
  terminal`, rc 2 (source-only, 2026-11-16: `crates/hrc-native/src/server/projection/surfaces.rs#descriptor_value`, last driven 2026-10-26, T-11864).
- `hrc-pty attach --seat <scopeRef> [--lane L] [--read-only] [--status-fd N]` (cfc206f1): a seat-addressed client over
  the daemon's `/v1/streams/open`, reconnecting with backoff (250 ms to 5 s), exit 0/2 (first open refused)/64
  (usage). Run from the scratch release with the scratch roots, `--read-only --status-fd 3` wrote
  `{"state":"connected","node":"max3","runtimeId":…}` and the supervisor logged `client.attached {readOnly: true}`
  then `client.detached` at the `timeout 4` kill, rc 124; `--seat` with `--socket` refuses "attach takes --seat or
  --socket, not both", rc 64 (2026-11-16, `T-13633/08-attach/drive-extra.txt`).
- `hrc seat screen <scope>` reads the same stream as JSON screen snapshots (feature 2). It never attaches, except that
  the first read of a Codex seat with no viewer holds the writer slot for up to 3 s to bring one up: the supervisor log
  then shows `client.attached {readOnly: false}` with no human there (3f1cec8b; 2026-12-14, `drive-extra.txt`).

## How to get to it

A live scratch hrcpty runtime (feature 2) and a ghostmux tab that carries the scratch roots:
`ghostmux new --tab --title hv-attach --cwd /tmp/hv/<task> --command "$(hv env <task> | tr '\n' ';') ~/.bun/bin/hrc attach <target>" --keep-open --json`.
Read the tab by its id, not its title.

## Driving it

```bash
T=tabularasa@hrc-runtime:hvprobe; R=/tmp/hv/<task>/run
hv run <task> -- ~/.bun/bin/hrc runtime list --json | jq -c '.[]|{runtimeId,transport,status}'   # transport "hrcpty"
hv run <task> -- ~/.bun/bin/hrc attach <rt> </dev/null | jq -c '{transport,argv,f:(.bindingFence|keys)}'
(hv run <task> -- ~/.bun/bin/hrc attach <rt> </dev/null | jq -c '.bindingFence|keys' & hv run <task> -- ~/.bun/bin/hrc attach <rt> </dev/null | jq -c '.bindingFence|keys' & wait)   # both whole
hv run <task> -- ~/.bun/bin/hrc attach $T --dry-run --json; hv run <task> -- ~/.bun/bin/hrc attach <rt> --dry-run; echo rc=$?   # plan; rc 2
ghostmux new --tab --title hv-attach --cwd /tmp/hv/<task> --command "HRC_RUNTIME_DIR=$R HRC_STATE_DIR=/tmp/hv/<task>/state ~/.bun/bin/hrc attach $T; echo hrc-exit=\$?" --keep-open --json
ghostmux capture-pane -t <id> | grep -v '^\s*$' | tail -8                 # the claude TUI, this seat's last turn
pgrep -fl "hrc-pty attach --socket $R/bipc"                               # the one client pid
kill -TERM <pid>; sleep 2; ghostmux capture-pane -t <id> | grep -v '^\s*$' | tail -3   # status 0, no banner
grep -hE 'client\.(attached|detached)' $R/logs/hrcpty/<rt>.log | tail -2  # attached, then detached
hv run <task> -- ~/.bun/bin/hrc runtime list --json | jq -c '.[]|select(.runtimeId=="<rt>")|.status'   # "ready"
timeout 5 env HRC_RUNTIME_DIR=$R HRC_STATE_DIR=/tmp/hv/<task>/state ~/.bun/bin/hrc attach $T </dev/null >/dev/null; echo rc=$?   # 124
pgrep -fl "hrc-pty attach --socket $R/bipc" || echo 'no attach client left'
ghostmux kill-surface -t <id> --force
```

## Gotchas

- **There is no detach key.** The client passes every byte raw, so a ghostmux `send-keys` ^C interrupts claude
  and ^D reaches it (source-only, 2026-11-02: `crates/hrc-pty/src/attach.rs`, raw mode). Detach by SIGTERM to the
  `hrc-pty attach` pid; never send control chords to an attached tab. SIGHUP (which a closing tab sends) is not
  a clean leave: the client exits 129 and `hrc` prints "attach command exited with code 129", rc 2 (2026-11-16;
  SIGTERM gives 0).
- **A no-TTY scope attach hangs, it does not fail.** Always `</dev/null` and `timeout`; the old "rc 2" check is
  tmux-only. While it hangs it is a read-write client.
- **A read-write client changes the seat** (`broker/seat_retirement.rs`, `guard`,
  and `crates/hrc-pty/src/serve.rs#data_connection`): since a295f100 the retire door refuses `attached_client` only
  while a read-write client typed within 30 min (`humanIdleMs`); an attached, untouched client no longer holds the
  seat (source-only, 2026-11-30; 0 live `attached_client` refusals, feature 7). Typed keystrokes hold
  back queued broker input until the human is idle, and since 8a94a921 the PTY is sized to the smallest writable
  client (an equal-size tab left `seat screen`'s 98×35 unchanged on 2026-11-16, so that drive did not discriminate).
  Attach to a live seat only read-only (`hrc-pty attach --read-only --socket …` or `--seat <scope> --read-only`), never through `~/.bun/bin/hrc attach`; take descriptors (`~/.bun/bin/hrc attach <rt>`,
  which can write) on a scratch.
- **Find the scratch's claude child by its own supervisor, never `pgrep claude`.** A `pgrep -f claude -P <pid>` with an
  empty or wrong parent matched a live production seat's claude on 2026-11-09; resolve the supervisor by its
  `/tmp/hv/<name>/run/bipc/<hash>` socket and list `pgrep -P` of that pid.
- Scope attach binds the Ghostty surface when `GHOSTTY_SURFACE_UUID` is set, which every ghostmux tab sets
  (source-only, 2026-11-02: `crates/hrc-cli/src/launch/terminal.rs#spawn_attach`).
- tmux seats only: bound every `tmux -S` with `timeout` and glob only `btmux/*-rt-*.sock`
  (`codex-app-server-renderer-control.*.sock` is not tmux and hangs it); the socket name is truncated, the
  session name carries the full runtime id (source-only, 2026-11-16: `crates/hrc-native/src/server/broker/startup/sweeps.rs#lease_sweep`; last driven
  2026-10-26, T-11864).

- A runtime the daemon marks detached at boot writes `runtime.attached` when it comes back (bf421fbc; schema 0148 keeps
  that event out of session activity). Live 2026-12-21 (`T-17040/08-attach/drive-reattach-event.txt`): the 05:38Z
  restart wrote 10 `runtime.detached` and 10 `runtime.attached` within the same three minutes (60 attached and 142
  detached in the newest 300000 events). A scratch has no boot-detached runtime, so it shows neither; an `hrc attach`
  client writes only the supervisor's `client.attached`/`client.detached`.
- Windows (alphawin): the supervisor loads the release's bundled `bin\conpty.dll` by full path, falls back to the
  inbox ConPTY, and logs `conpty provider bundled <path>` or `conpty provider inbox` to
  `var\logs\hrc-runtime\hrcpty\<rt>.log`; a `conpty.dll` that is not a regular file fails the start (T-16989,
  `crates/hrc-pty/src/serve/windows.rs`). 2 of 2 matching lines in alphawin's 38 supervisor logs said `bundled` on
  2026-12-21 (`T-17040/08-attach/drive-windows.txt`, its `conpty-provider.ps1` piped to `ssh alphawin powershell
  -Command -`). `hrc-pty attach` on Windows reads its size from `CONOUT$` when stdout is a pipe (4ab34c1b) and keeps the
  column on a bare LF (f316a2d4): source-only, they need an attach from a Windows terminal. An idle `attach --seat` pane
  there no longer hangs at start or reconnect until a key is pressed (386d9f51, T-17132), and a seat launch no longer
  opens a blank terminal window (4fc47de8); `just check-alphawin` checks both after each deploy (feature 6).

## Proven when

The ghostmux tab shows the claude TUI with this seat's own last turn (the word the scratch drove), the supervisor log has one
`client.attached` (`readOnly: false`) and `pgrep` one client, a SIGTERM to it adds `client.detached`, `hrc`
exits 0 with no banner and the runtime is still `ready`; `attach <runtimeId>` without a TTY prints an hrcpty
descriptor whose `argv` is `hrc-pty attach --socket <run>/bipc/…/hrcpty.sock` and whose fence has the four
keys, twice concurrently; `--dry-run` on a runtimeId is rc 2; a no-TTY scope attach times out (124) and leaves
no client.

Driven 2026-12-28 (T-17823 upkeep) on a native scratch (release-20261227050647312-72593, 90fd93c2), tabularasa `claude-hrcpty` runtime `rt-b7123e9f`
(generation 2, resumed): descriptor ×2 concurrent, `--dry-run` scope plan and runtimeId refusal rc 2, ghostmux tab
attach/detach (`client.attached`/`client.detached`, exit 0, runtime `ready`), no-TTY rc 124, no client left; the
`--seat --read-only` client (`connected`, `readOnly: true`, rc 124 at its timeout; `--seat` with `--socket` rc 64); the
local `mode=read-only` gap; evidence `~/praesidium/var/wrkq-artifacts/T-17823/{08-attach,evidence/t-17823}`. Not driven:
the supervisor's `humanIdleMs` status (ops socket, unmapped), a Windows-terminal attach.
