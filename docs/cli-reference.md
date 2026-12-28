---
id: hrc-runtime/cli-reference
title: HRC CLI workflows
kind: guide
authority: descriptive
status: active
visibility: internal
provenance: authored
---

# HRC CLI workflows

Agents use `prae` for seat coordination, observations and task or room work.
Use `hrc` for the operator and daemon surfaces. `hrc <command> --help`
shows the options supported by the installed CLI. `hrc info` explains the
agent and human views, and `hrc admin --help` lists maintenance commands.

## Address a seat

A handle is `agent[@project[:task][/role]][~lane]`, for example
`cody@agent-spaces:T-123/reviewer~repair`. HRC stores and prints it as a
session ref: `agent:cody:project:agent-spaces:task:T-123:role:reviewer/lane:repair`.
Neither form names the node a seat lives on.

- **Task and lane:** an omitted task is `ASP_DEFAULT_TASK`, or `primary`. An
  omitted lane is `main`.
- **Project:** `run`, `start` and `attach` fill in an omitted project from
  `--project-id`, then `ASP_PROJECT`, then the current directory. At a
  terminal, the current directory wins over `ASP_PROJECT`, with a note on
  stderr.
- **Monitor commands never fill in the project.** There, `clod` is a seat with
  no project, so write `clod@hrc-runtime`.
- **Other selectors:** monitor commands read a bare string as a handle. For
  anything else use a prefix: `runtime:`, `host:`, `scope:`, `session:`,
  `msg:` or `seq:`.

## Start and attach

From a real terminal, `hrc run cody@agent-spaces` starts or reuses the
seat and attaches to it. `hrc start cody@agent-spaces` provisions without
attaching the invoking terminal. `hrc attach cody@agent-spaces` attaches to
an existing live seat. A runtime ID passed to `hrc attach` prints the
runtime's attach descriptor.

Presentation is chosen when a runtime is born. `run` and attached `resume`
ask ASP for it, and `start --no-viewer` and `--app-server-viewer` choose
different Codex execution and presentation routes. A live runtime is reused
with the presentation it already has: a conflicting `start` flag exits 0 and
returns the same `runtimeId`. Read `transport` in the output to see what is
running. `run` on a live headless runtime fails with `runtime_unavailable`
("attach is only available for interactive runtimes") and leaves the runtime
intact. To change the presentation and keep the conversation, add
`--force-restart`. It ends the live runtime, even in the middle of a turn, and
starts a new one that resumes the conversation.

For a fresh roster claim, use `start --on-conflict suffix` to choose the
next free slot or `--on-conflict reject` to claim one exact scope. Read the
actual scope from `claim`. Use the same `--idempotency-key` and request when
retrying an uncertain claim. A changed request conflicts. A newer claim that
has recycled the seat supersedes the recorded result.

`start -p 'prompt'` claims or starts the runtime and delivers a separate
turn. `--wait completed` waits on a guarded turn and prints that turn's
answer. For HTTP clients, keyed claim-and-start binds
`runtimeIntent.initialPrompt` into the claim. Without `coldBirth`, the
client follows it with a separately admitted turn. With
`coldBirth: {"promptMode":"append-to-priming"}`, a birth carries the prompt
as part of priming, under the turn-admission lease. Check
`initialPrompt.delivered`, `runId` and `submissionId` to prove delivery.
An already live runtime reports
`initialPrompt.delivered: false`. See
`crates/hrc-native/src/server/broker/start.rs#Claim.start`.

The [operations runbook](/docs/hrc-runtime/operations-runbook#viewer-and-mail-delivery-ownership)
describes the viewer and mail owners.

### Place a viewer tab

Set `--viewer-window <key>` on start to choose the Ghostty window for the
session's tab. The per-user viewer places the tab, so nothing appears while
the viewer is stopped. `console` names the operator's interactive window. If
no window carries that key, the viewer adopts the oldest window without a key
and stamps it. For any other key it creates a window. To choose a specific
window, stamp it before the first placement:

```sh
ghostmux list-windows --json
ghostmux metadata set --window-id <windowId> \
  '{"hrc_role":"headless-sessions-window","hrc_window_key":"console"}'
ghostmux list-windows --meta hrc_window_key=console --json
```

Closing a tab leaves the key intact. Closing the window or restarting Ghostty
loses it, and the next placement adopts or creates a window as above. Repeat
the stamp to choose a specific window again.

## Follow a turn

For a direct HRC turn, the default dispatch joins a running turn or starts
one. `--queue` schedules its own turn behind the active one. `--wait final`
waits on the admitted turn. The admission receipt identifies work to observe.
Verify the result from the terminal turn event.

```sh
hrc turn --attach cody@hrc-runtime --stacked 20s
hrc monitor wait cody@hrc-runtime --until turn-finished --since <hrcSeq> --timeout 30s --json
```

`turn --attach` only observes. It requires exactly one admitted active run
and reports exit 6 if there is no single run. Stacked catch-up begins with the
complete replay boundary or the turn's terminal frame if the run ends while
the observer subscribes.

Use `hrc monitor events <invocationId> --seq 20..80 --ndjson` for
post-mortem evidence, including retired runtimes. These sequences belong to
the broker invocation. Monitor conditions use the HRC lifecycle ledger's
`hrcSeq`.

`hrc monitor wait --help` lists the conditions and exit codes. Five rules are
easy to miss:

- A wait reports success only when it saw the evidence. Silence ends as a
  timeout, a stall or a dead runtime, never as success.
- `--since` with a duration can reach back to an earlier attempt and match its
  old ending. Scripts should pass an exact `hrcSeq`.
- `--stall-after` watches the whole ledger, so other seats' events keep it from
  firing. Use `--timeout` to bound a wait on one seat.
- `show` and `watch` on a handle without a role include that seat's role
  children. A wait needs one runtime, and refuses if several match.
- Task and `scope:*` set selectors take one member per scope and lane — its
  current generation, using the same generation rule as target, scope and
  session selectors. Superseded generations are ignored; a scope with no live
  runtime still contributes its latest generation so death obstruction still
  reports.

## Session continuity

A runtime restart can preserve the conversation even though the process
changes. `hrc restart <scope>` rotates the session and starts with no
continuation. It refuses a busy seat unless explicitly forced. This command
is for an operator shell: inside an HRC runtime the daemon refuses it, and an
agent uses the self-restart below.
`hrc resume <scope>` uses the stored continuation. For an explicit
continuation barrier, use `hrc session drop-continuation <hostSessionId>`.

For self-restart, create a pending HRC seat handoff through
`prae seat handoff create`, arm `prae seat restart --handoff-id <id>`,
then end the turn. The arm binds to that turn's terminal event. The
successor reads and acknowledges the handoff. Use
`prae seat restart --cancel` to disarm it.
