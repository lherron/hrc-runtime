---
id: hrc-runtime/operations-runbook
title: HRC runtime operations runbook
kind: runbook
authority: descriptive
status: active
visibility: internal
provenance: authored
---

# HRC runtime operations runbook

Current operations for the native `rusthrc` daemon and `hrc` CLI. max3, svc
(mini), and hrcdev use the native owner under the launchd label
`com.praesidium.hrc-server`.

## Runtime locations and owner readback

Default roots on max3:

- Socket: `~/praesidium/var/run/hrc/hrc.sock`
- State DB: `~/praesidium/var/state/hrc/state.sqlite`
- Installed supervisor: `~/Library/LaunchAgents/com.praesidium.hrc-server.plist`
- Owner executable: `~/praesidium/var/hrc-owner/bin/rusthrc` (fixed signed copy,
  T-12224; a plist not yet refreshed by `just refresh-owner-exe` execs
  `~/praesidium/var/hrc-owner/hrc-runtime-current/bin/rusthrc`)

Read the installed plist and live status:

```bash
bash scripts/hrc-owner.sh kind
bash scripts/hrc-owner.sh log-path
hrc server status --json
```

`kind` must report `rusthrc`. Status must name the owner executable in
`binaryPath`; inspect `.release.hrcBuild.sourceCommit`,
`.release.runningEqualsInstalled`, `.node.nodeId`, `.api.socketPath`, and
`.api.listenSocketPath`. On the direct native owner the two API socket paths
agree. These are nested fields; a missing field is not a successful check.

The owner log currently differs by node: max3 uses
`~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log`; svc and hrcdev use
`~/praesidium/var/logs/rusthrc-owner.log`. `hrc-owner.sh log-path` reads the
node's installed plist. On max3, launchd sends both stdout and stderr to
`rusthrc-owner.log`. The structured log uses JSON lines with `ts`, `level`,
`component`, `event`, and `data`.

`hrc-server.log` and `hrc-server.err.log` are historical Bun owner logs.
Fitkit checks the newest line of each nonempty log in the project directory,
including files a retired service left behind. If a retired log triggers
`log-format`, check the loaded job's stream paths and confirm no process has
the file open. Have the service owner archive the original outside the
scanned directory and verify the checksum and Fitkit readback. This was the
remediation for `hrc-server.err.log` in T-15035.

For routine seat/runtime inspection use the kernel projection, avoiding a
whole-table daemon scan:

```bash
python3 -I crates/hrc-native/e2e/kq.py status
python3 -I crates/hrc-native/e2e/kq.py seats
python3 -I crates/hrc-native/e2e/kq.py busy
```

2026-11-02 amendment (praesidium-kernel r1.9 / T-12360): `kq.py` reads
`praesidium:praesidium`, not rusthrc's ops-only socket. `status` prints at most
32 bindings with bounded cursor and resync summaries; `status --full` opts into
raw ingest details, which can include large entry maps. Check `caught_up` and
the summary's cursor sequence where available. Seat active/inactive and runtime
busy/ready are different facts. The Praesidium kernel owns this projection;
a rusthrc restart no longer rebuilds an embedded document. Follow service
restart authority.

## Kernel inspection contract

2026-11-02 amendment (praesidium-kernel r1.9, T-12360): read seats,
runtimes and annotations from the `praesidium:praesidium` document through
`prae seat`, `prae runtime` and `prae ext list`. The document's types are
`seat`, `runtime` and `seat.ext`. HRC owns storage and admission; the separate
Praesidium kernel owns the rebuildable read projection and seat attachment.
Use `prae describe <type>` and generated `--help` for supported reads.

Rusthrc's `~/praesidium/var/run/hrc/kernel.sock` is an operator ops mount
only: it exposes no document, ingest, observation types or attach capability.
Its five operations are `seat.summon`, `seat.send`,
`seat.annotation.put`, `seat.annotation.act` and `seat.annotation.delete`.
Restarting a seat is the `seat-restart` module's (`prae op call restart.cold`
and friends, T-14486); `hrc restart` from an operator shell still works.
The legacy `kq.py` observation commands do not read this socket anymore.
Operator annotation writes retain `updatedBy: system:hrc-kernel`; agent writes
through `prae` retain their runtime principal. Restarting rusthrc does not
rebuild a rusthrc read projection; shared service restarts still require the
authorized operator.

`hrc runtime list`, `/v1/status`, `/v1/runtimes` and `runtimes/inspect` are
whole-table daemon reads under the store mutex. Use the Praesidium document
for routine seat and runtime observation to avoid delaying mail and turns.

## Restart doctrine

### Force New Session

The local `seat-restart.force` module forwards authorized requests to HRC.
With `new_context`, omitted provision, an empty object, and the legacy
two-null model and effort object all select the current declaration for a
fresh conversation. An explicit `claude-hrcpty` or `codex-hrcpty` override
requires a model. ASP resolves its provider and admits the pair before HRC
claims or rotates. The committed successor keeps the intended selection when
startup fails.

Read the original key with `reconcile` to recover its receipt. To launch a
committed successor, use `launch_successor` with a new key, its exact host and
generation, and omit the opening prompt. Omitted provision, the empty object,
and the legacy two-null object reopen the saved intent. Send an explicit pair
to correct the selection on that same successor. The three Default body
spellings also share one replay identity within each acting mode.

A moved head refuses with `stale_context`. A conflicting continuation or
incompatible or unverified live selection yields
`successor_provision_conflict`. A committed initial Force includes the
failure in its launch receipt. If another compatible birth won, that initial
Force reports `first_turn_birth_lost` when it carried opening text, with
`firstTurn.delivered` set to false.

### Install and deploy

Build, install, publish, and activation are separate states. Follow
[atomic-install.md](https://github.com/lherron/hrc-runtime/blob/main/docs/atomic-install.md) for local release selection and its
pre-cutover entrypoint checks. The historical standalone-kernel bootstrap
gate retired in T-12141. Since T-12360 (`ed3f866b`), rusthrc carries only an
ops-only HRC provider; the seat/runtime projection belongs to the Praesidium
kernel, so installing or restarting rusthrc does not rebuild it. Installed
releases predating that cutover retain the embedded document; check the running
source commit before applying this source contract to a live node. A failed
candidate must leave `current` unchanged. A local install does not activate
the daemon.

For fleet changes follow [fleet-deployment.md](https://github.com/lherron/hrc-runtime/blob/main/docs/fleet-deployment.md):
`just deploy-max3` advances and publishes max3 first. `just deploy-svc`
and `just deploy-hrcdev` consume `@max3` without publication.
`just deploy-fleet` resolves targets from what max3 is running. Use `just fleet-status` for the
HRC, aspd, and kernel readbacks. Parity means matching source commits, not
per-node set versions.

**Restart authority.** Four Mable seats may restart shared services on any node,
from any project: `mable@<project>:primary`, `:alphawin`, `:minisvc`
and `:hrcdev` (Lance, 2026-12-25 and 2026-12-30). HRC gives all four the same authority: stop
or restart HRC on any node, and end, clear or drop the continuation of any seat
on any node.
Every other seat is refused, including Mable's task seats. Lance retains
operator authority. Other agents request the exact action through `wrkc` to
Mable's appropriate seat. A recipe or task brief grants no lifecycle authority.
The daemon checks its minted lifecycle credential; a credential-less shell
cannot substitute for the authorized seat. `--reason` is required.

For an authorized activation after installation:

```bash
hrc server restart --force --reason 'activate the selected HRC release'
hrc server status --json
```

A schema bump needs no separate door: the daemon migrates its store at boot
(T-12840 §3). Deploy the release with the ordinary `just deploy-<node>`; the
lane backs the store up when the installed release has migrations pending and
reads the boot back (`docs/fleet-deployment.md`, Schema). A boot that fails its
migration logs `store.migration_failed` with the failing id and exits before
binding, leaving the store at its previous set; deploy the previous release to
recover. Do not roll back to a binary that lacks an applied migration.

Use `--node <id>` for a peer. Default stop/restart gates refuse in-flight work;
`--wait` drains up to `--wait-timeout-ms` (default 300000), while `--force`
skips that gate. Tmux runs are excluded from the restart gate. Brokers reattach
across restart, so busy runtimes are not a reason to wait for a quiet window;
a wait that includes the invoking turn cannot drain. Mable restarts at most
once per validation cycle and continues validation afterward.

After restart require `.release.runningEqualsInstalled == true` and the
expected source commit and owner `binaryPath`. Read `broker.warmup.complete`
in the actual owner log: `data.attached` must equal `data.total`, with no
failure categories. A healthy socket alone does not prove the intended build
is running. An immediately missing pid can be pid-file lag; reread status.

Restart/kickstart does not reload launchd plist environment or argv. A plist
change requires an authorized bootout/bootstrap. Do not use direct launchctl
commands to bypass the lifecycle authority rule.

## Persona allowlist: legacy Bun only

The retained Bun `server serve --allow-persona ...` option is not a native
execution boundary. The native summon implementation explicitly has no local
persona allowlist (`crates/hrc-native/src/server/placement/federation/summon.rs`).
Do not infer enforcement from generated CLI help or configure a native
supervisor expecting that Bun option to protect it. A requirement for that
boundary needs an owner decision before deployment.

## Dependency sync (ASP → HRC)

HRC consumes published ASP tuples through Verdaccio at `http://mini:4873/`.
Editing `../agent-spaces` has no effect on an installed HRC release until the
producer is published and the consumer lock advances.

1. Publish the coherent ASP producer set through agent-spaces' supported
   workflow, with its owner.
2. In HRC run `just pull-deps`. It advances `bun.lock` coherently and creates a
   lock-only commit. Read `git log -1 -- bun.lock` and run
   `bun scripts/check-lock-coherence.ts`; a no-op pull does not prove freshness.
3. Push the lock commit, then use the authorized install/deploy flow above.
   Read back native HRC's `.release.aspContracts` and the independent aspd service release
   at `.api.aspd.release`. Package consumption and aspd activation are separate.

`just check-deps` is read-only. Never use `bun update`, `bun add`, hand-edited
manifests, or individual package publication to advance a synced set. The dev
workspace's source links are for editing; release bytes come from the lock.
ACP advances its own producer pins; an HRC install does not release ACP.
See [development-workflow.md](https://github.com/lherron/hrc-runtime/blob/main/docs/development-workflow.md) for the cross-repo flow.

## Validation and isolation

`just verify` is the landing gate: crate-edge checks, the shared fixtures,
and the cargo leg when Rust inputs changed. It runs no Bun suites and does not
provision a Bun daemon. Run `just verify-bun` by hand only for Bun/TypeScript
changes; that recipe provisions its own ephemeral daemon and fixture homes.
For TS project references, build before typecheck. Repo-owned `.githooks`
apply path-scoped validation; do not substitute stale `.git/hooks` templates.

A docs-only change needs its applicable structural checks and landing hooks,
not an install or restart. A runtime change additionally needs validation of
the installed native surface with real configuration. Select the relevant driver
under `crates/hrc-native/e2e/` (its README maps the scripts) or
`crates/hrc-cli/e2e/`.
Record the source commit, installed/running identity, commands, and artifacts.

An isolated daemon is appropriate for probes that write or need controlled
state. Busy peers do not make a shared restart unsafe. Use a scratch copy of
the installed release with fresh runtime/state roots and a clean supervisor
shell; never start another daemon directly from an atomic installed release.
Never copy the live multi-GB store to seed a probe. Keep non-production daemons
viewer-free. Clean up every runtime, process, socket, and scratch root you
create and disclose any remaining debris. The
[isolated daemon smoke recipe](https://github.com/lherron/hrc-runtime/blob/main/docs/isolated-daemon-smoke-recipe.md)
has the launchers, attach notes and teardown.

The native foreground path retains the harness guard against
`CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, and `CODEX_SANDBOX` inheritance
(`crates/hrc-cli/src/server_start.rs`). Start an isolated native daemon in a
clean external terminal, never by bypassing the guard in the agent turn.
If running `just verify-bun` or `just e2e`, inspect the ephemeral daemon log on
startup failure; do not force-boot the production daemon under harness environment.

## Retention and long-running turns

The native zombie sweeper defaults to 1800 seconds of event silence
(`crates/hrc-native/src/server/broker/sweeps.rs`); process liveness alone does
not protect a headless run. Account for this during long tool calls.

[state-retention.md](https://github.com/lherron/hrc-runtime/blob/main/docs/state-retention.md) owns the retention policy and
exemptions. Runtime-owned ledger history is kept for a 14-day window and then
deleted, with its terminal runtime but not its kept turns, only behind the lake's verified
`prune-mark.json` (`hrc runtime prune-window`; Lance rulings 2026-11-09).
Completed runtime buffers expire after one day. Sessions and retirement fences
are permanent history. Before any other bulk prune require a full backup; if it
cannot fit, defer the prune. Rolling nightly increments (C-10736) and the
mark-gated prune are exempt. Restoring `state.sqlite` from any backup includes
deleting `prune-mark.json` beside it in the same step.
Never take a torn filesystem copy of a live WAL database. Full VACUUM remains
an offline coordinated operation.

## Recovering user messages the broker never reported

When a harness's session file holds a user message that HRC does not,
`hrc admin recover-prompts --file <jsonl>` adds it to history on the node that
ran the seat. Without `--yes` it previews. Each line names the session-file row
(`rowUuid`, `sessionId`, `kind`, `submittedAt`, `deliveredAt`, `text`,
`imageCount`, `sourceFile`); HRC finds the runtime and turn from the session id
and time. The message becomes a `turn.user_prompt` event with
`evidenceOrigin: "retained"` and a `recovered` object, and transcript search
finds it in its turn. It starts nothing, and a second run adds nothing.

Read the preview first, because a recovered message cannot be edited or removed.
`already_recorded` means the same words are already in that turn, at
`recordedSeq`. `runtime_not_found` means this node no longer holds the runtime,
or never ran the session. The lake owns messages whose runtime is pruned.

## Turns older than the window

HRC keeps the prompt and final reply of almost every turn for good, and deletes
the events behind them after the window. `hrc monitor search` then prints
"transcript in the lake" with the node and invocation id instead of a transcript
command. Read that transcript through hrc-analytics; its `docs/` describe the
lake and how to query it by node and invocation.

`hrc admin load-turns --file <jsonl>` loads turns that were pruned before HRC
kept them, from the file hrc-analytics publishes for that node. Read the preview
first: a loaded turn cannot be edited or removed. `row_id_taken` means another
turn has that id, and `invocation_present` means HRC still has the events and its
own index is the authority. Neither is written. Don't load during the nightly
prune (04:00 to 04:25 node-local).

## A seat's replies stop arriving

Prompts are recorded but no replies or tool events follow, and the seat itself
keeps working: HRC isn't receiving that broker's events. Compare the last `seq`
in the seat's `bipc/<id>/events.ndjson` with `last_projected_seq` in
`broker_invocations`.

HRC checks this every 5 seconds and attaches again when the broker has an event
it was not sent. It logs `broker.stream.lost`, then `broker.stream.reclaimed`.
An HRC restart does the same for every seat. Recovered events carry the time of
recovery. A participant that runs its own broker, such as a desktop app session,
is logged once and not repaired.

Never connect to a seat's `b.sock` to look around: brokers from before
agent-spaces 3c1d1253 send their events to the newest connection.

## Viewer and mail delivery ownership

`hrc-viewer` ships and is supervised from **agent-control-plane**, not HRC.
Its source is `agent-control-plane/packages/hrc-viewer`, its plist is
`agent-control-plane/launchd/com.praesidium.hrc-viewer.plist`, and its
`install-hrc-viewer-launchd` recipe belongs to that checkout. Ask the ACP
service owner for activation or removal. HRC's `just install` does not install
the viewer. Viewer logs are in
`~/praesidium/var/logs/agent-control-plane/hrc-viewer.log`.

There is exactly one viewer per GUI user, bound to that user's production
HRC. Non-production daemons never receive a viewer. HRC publishes durable
presentation facts; the sidecar alone actuates Ghostty and must not mutate
runtime lifecycle.
The completed extraction's approved rev 3 design is preserved on T-07595
(sidecar build and production validation), attachment ATT-00414; its phase
plans and historical TS call sites are not current operating instructions.
Retrieve it with `wrkq attach get ATT-00414 -o <path>`.

Mail is delivered by the mail-delivery module under the praesidium kernel,
which belongs to the praesidium-kernel project. ACP's TypeScript
`hrc-mail-injector` was retired on 2026-11-12: its service is stopped on every
node and its packages are deleted, and HRC has no recipe that starts it. Old
`hrcmail_*` tables in HRC's state DB are pre-split leftovers, not current mail
state.

## ASP preparation and runtime events

The ASP preparation integration spec and its rollout acceptance records are
preserved on T-08542 as attachment ATT-00428
(`prae task attachment get ATT-00428 --output-file <path>`); its Codex opt-in
rollout instructions are not current routing policy. The active producer
chooses execution preparation. Read back `.api.aspd.release` independently
of HRC's package tuple. Frozen workers/preparations retain their release
binding across aspd activation; retain any release they still reference.

Harness runtimes execute through the broker in the selected ASP preparation
release. Native HRC owns execution/lifecycle and consumes broker events. Use
`hrc monitor` and the durable `turn.message` / `turn.completed` events for
turn evidence; an accepted start response does not prove completion.

### Join a seat from an external host

A host that runs its own harness and broker, such as a desktop app, can hold an
HRC seat as a participant. The host owns its process. HRC owns the address, the
session and the delivery of input. All of these are `POST` routes on the local
socket, and the parser in
`crates/hrc-native/src/server/broker/participants/mod.rs` lists every field.

1. **`/v1/participants/register`** reserves the address. Send
   `registrationMode: "direct"`, the scope as `requestedSessionRef`, and a
   `hostIncarnationId` that names this run of the host. Repeating the same
   request is safe.
   Registering makes this node the scope's home, whatever the agent profile
   says, so that other nodes can reach the seat. Only `:primary` is bound to
   max3. If the binding registry does not answer, a new address gets 503
   `session_home_unknown` with `retryable: true`. An address this node already
   holds joins anyway, and HRC claims its home within a minute of the registry's
   return.
2. **`/v1/participants/attach`** hands over the broker. Send the
   `registrationId`, `attemptId` and `attachEpoch` that registration returned,
   the broker `descriptor`, and its `socketPath` if registration did not have it.

HTTP 200 with `status: "pending"` means try again later. HTTP 409 with
`status: "rejected"` means this request can never work. `reason` says why in
both cases. `foreign_scope` (409) means that the scope lives on another node:
send the same request to the node in `error.detail.homeNodeId`.

**The conversation.** `continuation` is `continue` (the default) or `fresh`. The
descriptor must carry exactly the continuation HRC returned, or none when HRC
returned none. A host that cannot resume it sends `resumeUnsupported: true` and
a `reason` instead of a descriptor. HRC then keeps the conversation, and input
for the seat waits.

**Replacing a host.** To take over from an attached host, register the new
incarnation with `expectedPredecessor` (its `hostIncarnationId`, `runtimeId` and
`generation`). HRC first tries the old broker. If it answers, the request fails
with `host_binding_conflict`. If HRC cannot tell, it stays pending with
`host_retirement_unproven`. Once an attempt has a descriptor, a different one
also needs a new registration.

**Losing a host.** The address stays reserved when the host disconnects, exits
or is evicted, and HRC starts nothing of its own there. Eviction ends the HRC
runtime and leaves the host's process alone, but that attempt can never attach
again. Only one of the five Mable operator seats can free the address, with
`/v1/participants/release`.

**Being asked to come back.** When input arrives for a held address with no
host serving it, HRC refuses it and appends `participant.host_requested` to the
event stream, at most once in 30 seconds for each address. Its payload has
`scopeRef`, `laneRef`, `reservationId`, `door` and `requestedAt`. It is a hint
and promises nothing. `parked` only changes what is displayed. It clears when a
new attempt starts or the host calls `/v1/participants/unpark`.

### Exhausted participant establishment

Runtime inspect returns HTTP 409 `participant_establishment_exhausted` when the
latest participant attempt for that runtime has exhausted its establishment
budget and no runtime row exists. Existing runtime rows retain their normal
inspect view, including terminal and partial rows; consumers such as the mail
injector use that view for lifecycle reconciliation. Its refusal detail
names `runtimeId`, `attemptId`, `invocationId`, `attemptCount`, and `lastError`.
An unrelated missing runtime still returns 404 `unknown_runtime`. Exhaustion is
an establishment outcome; it does not retire the participant or release its
reservation. Non-started ensure errors include the broker receipt state, failure,
and indeterminate reason; consult the participant's durable ensure ledger for
the original startup error. Foundry waits back off from 250 ms to 5 s and stop
on this 409. Regression driver: `crates/hrc-native/e2e/participant_waiter.mjs`
against a scratch native owner and an installed Foundry `app/` directory.
