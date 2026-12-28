# Fleet deployment

How HRC nodes are deployed and kept at parity: the three-process node, the
`just deploy-*` recipes and their guards, supervisors, and the hrcdev Tart VM.
Moved from the root `AGENTS.md`. The authoritative build/deploy digest is
`~/praesidium/build_deploy_guide.md`; daemon operation is in
[operations-runbook.md](operations-runbook.md).

Four logical nodes build from their own checkouts. **svc** runs
on `mini` (user `lherron`), **max3** is a separate workstation, **hrcdev** is a
Tart guest VM hosted on max3, and **delta** is an x86_64 Linux workstation.
Use `just deploy-svc`, `deploy-max3`, `deploy-hrcdev`, or `deploy-delta` to
target one node. Alphawin consumes a Windows release built on max3 via
`just deploy-alphawin`. Use `just fleet-status` for a read-only parity table and
`just deploy-fleet` to bring svc to the builds max3 is running,
and alphawin to max3's HRC build.

**hrcdev is off and out of the multi-node recipes** (Lance, 2026-12-23). Its VM
is stopped and its disk image is kept off max3. `deploy-fleet` and
`deploy-chain` skip it, and `fleet-status` shows it as unreachable. When it is
back, run `just deploy-hrcdev` to catch it up, then put it back in both recipes:
first for a store migration, after max3 for a code release. Move
its ASPD to agent-spaces `2d5e8118` or later before anyone pulls `var/agents`
there. An older ASPD ignores `placement-defaults.toml`, and the profiles no
longer repeat what that file sets.

**Delta is on but out of the multi-node recipes** (Lance, 2026-12-24). A power
controller fault keeps dropping its CPU to 400 MHz, and it took most of every
release's time. `deploy-fleet` and `deploy-chain` skip it, so it stays on its
last build and `fleet-status` shows it behind. Once its controller is reset, run
`just deploy-delta @max3 <aspd sha>` to catch it up, then put it back in both
recipes after max3. Give the full commit of the ASPD that `fleet-status` shows
for delta: raspd serves alone there, so the recipe refuses to move it.

**The deploy installs aspd and HRC in dependency order**, each with its own
release target. Darwin uses the LaunchAgents below. Delta uses systemd user units.

| order | process | source | launchd label | proven by |
|---|---|---|---|---|
| 1 | aspd | throwaway detached worktree of `~/praesidium/agent-spaces` at the target → immutable release in `~/praesidium/var/aspd/releases` | `com.praesidium.aspd` | HRC's live probe `.api.aspd.release.sourceCommit` + a launchd-owned pid |
| 2 | rusthrc (`crates/hrc-native`) | this repo → atomic release | `com.praesidium.hrc-server` | `.release.hrcBuild.sourceCommit`, `runningEqualsInstalled`, launchd owns the pid with the plist env |

aspd goes first because HRC refuses every birth without a reachable aspd. aspd's
lifecycle is agent-spaces' own (`scripts/aspd-service.ts`: `supervise`,
`activate`; `just build-asp-release`, `install-asp-release`, `aspd-activate`);
the deploy lane only sequences it.

**A deploy neither needs nor installs the mail injector** (since 2026-11-12).
Mail is delivered by the mail-delivery module under the praesidium kernel; the
TypeScript `hrc-mail-injector` was retired by ACP on 2026-11-12, and a deploy that
reinstalled it would deliver every message twice. The deploy recipes no longer
take an injector argument: usage is `<ref> <aspd> <restart>`, and a call that
still passes one is refused before anything runs. No recipe installs the
injector: `install-mail-injector-launchd` is deleted and `launchd-install`
takes no version.

**Unsupervised is the failure mode to watch.** On 2026-09-22 svc's aspd had died
days earlier as a detached `aspd-start` process: a stale socket and pid file
remained, HRC reported `aspd_unavailable`, the node could not birth, and the old
`fleet-status` still read healthy. `fleet-status` now prints `ASPD` from HRC's
live probe (`DOWN` when unreachable). The `INJECTOR` column is gone: ACP stopped
the mail injector on every node on 2026-11-12 and read `absent` on each.

**Targets are parameters, and `@max3` is the interesting default.**
`deploy-svc`, `deploy-hrcdev`, and `deploy-delta` default every target to
`@max3`, the builds max3 is *running right now*. HRC
`.release.hrcBuild.sourceCommit` and aspd
`.api.aspd.release.sourceCommit` — read on the driver and handed to the node as
literals. `deploy-max3` defaults to `origin/main` (both repos). Any ref works:
`just deploy-svc origin/main origin/main`. `deploy-fleet` resolves `@max3` **once** and passes the literals to every
node. Letting each node resolve it would race a concurrent max3 install. It
runs max3 first, which re-proves max3's running target and publishes it, and
then svc and alphawin. To move the fleet forward, bring max3 to latest first
(`deploy-max3`), then run `deploy-fleet`.

`just deploy-chain <full HRC SHA> [<satellite ASP SHA>|current] [code|migration]` waits for the
SHA's green post-push verify, then deploys svc, max3, and alphawin
with force restarts. Alphawin is last because it is a desktop that may be off;
the chain then ends in `alphawin-failed` or `alphawin-aspd-unresolved` with the
other nodes already deployed. The default `current` resolves each satellite's ASP target just before
its deploy. The driver prints its per-run log directory under `$SCRATCH` or
`~/praesidium/var/scratch/hrc-runtime/primary/`. For a store migration, pass
`migration` to deploy the nodes in the same order and compare
each node's schema before advancing. Delta's comparison uses the staged
systemd release at `hrc-runtime-current/bin/rusthrc`.

**Only max3 publishes.** `deploy-max3`, and the max3 leg of `deploy-fleet`,
publish the selected release to the fleet registry after the restart readback
(`just _publish-selected-release`). The svc, hrcdev, and Delta legs are `no-publish`.
The recipe refuses canonical publication from any node other than max3.

Deployment preflight status reads retry up to five times, three seconds apart,
when the CLI fails or reports degraded/malformed status. Only a successful
healthy snapshot is used; node identity, installed/running coherence and target
identity checks still apply. The existing post-restart and ASP convergence loops
keep their longer bounds and tolerate an individual failed status read.

**Restart mode and authority.** The ssh phase only installs. The restart runs
in the invoking seat as `hrc server restart --node <node> --reason …`, through
the daemon's lifecycle endpoint (T-09861). An ssh shell has no runtime identity
to authorize it. Running the recipe grants nothing: an unauthorized caller gets
the install and then a non-zero exit carrying the daemon's refusal. Busy
runtimes do not block a deploy, because brokers reattach across an HRC restart. `restart=wait` (default) drains in-flight runs first;
`restart=force` restarts through them and is the only mode that completes from a
live agent turn on the node being deployed. The deployment restart uses a bounded
120-second healthy/new-process proof (`--proof-timeout-ms 120000`), separate from
the wait-mode drain timeout. Max3's observed 33-second broker warmup exceeded
the CLI's default 30-second proof window on 2026-11-03. A failed proof still
aborts deployment; the subsequent readback also verifies broker reattachment.
Readback searches the plist's current owner log and, if needed, its rotated
`.gz` siblings for a warmup event from the current boot. Missing evidence remains
a deployment failure and reports the log paths searched, including for a deploy
that reuses an already-current daemon.

**Cold-start check after a deploy.** "Cold start a :minisvc / :hrcdev clod" means
prove a fresh birth on that node answers mail. First make the seat cold: `hrc
target locate clod@hrc-runtime:<seat> --json` and read
`.peerResolution.location.observed.runtimes`. A `ready` runtime would be reused,
so if it has no active run, end it with `hrc runtime terminate
clod@hrc-runtime:<seat>`, which works from any node. Then send the probe through `wrkc say`, the only path that cold-births
a federated scope:

```bash
wrkc say --to clod@hrc-runtime:minisvc - <<'BODY'
Cold-start probe after fleet deploy <sha>. Reply to this envelope with: the node you are running on (`hrc server status --json | jq -r .node.nodeId`), that daemon's sourceCommit, and your cwd. Nothing else to do.
BODY
```

It passes only when the reply arrives and names the expected node and the
deployed sourceCommit. A queued envelope proves nothing.

Parity is measured in **sourceCommit, never setVersion** — every node's `just
install` / `build-asp-release` mints its own timestamped version or release ID
from the same commit. ASP *package* parity inside HRC follows from bun.lock at the
hrc target commit; the aspd *service* is a separate target.

### Alphawin on Windows 11

Alphawin consumes x86_64 MSVC builds from max3. Its HRC checkout is only
a working directory for seats; nothing builds there.
Run these recipes from max3. `deploy-fleet` and `deploy-chain` include it, and
leave its aspd alone: agent-spaces deploys that. After a reboot Windows signs
in by itself, and the keepers start aspd, HRC and the kernel. Its Claude uses a
claude.ai login, not the shared token, so that seats keep Remote Control, Claude
in Chrome and the connectors (Lance, 2026-12-13). That login needs a new sign-in
about every 30 days. Software installed over ssh reaches seats only after the
next sign-in or reboot, because keepers inherit the desktop's environment.

* `just build-windows <ref>` fetches origin/main, requires containment,
  and builds a Git archive with cargo-xwin and the vendored libghostty-vt.
  The last line names the tarball in scratch. Its manifest records the
  HRC build and the ASP contract versions from that revision's bun.lock.
* `just install-alphawin <ref>` builds and stages the first release only.
  It checks SHA-256 after scp, then checks the executable's build info
  against the manifest and requested commit. The SSH alias must log into
  the intended user's profile. Use pwsh 7.5 or newer. The initial install
  adds `%USERPROFILE%\\praesidium\\bin` to the user Path. In a fresh shell
  `hrc.cmd` follows the same junction as the scheduled task.
* Next install ASP from agent-spaces. It needs HRC's keeper. Configure
  `var\\config\\hrc\\owner.env` with the node's wrkq address, token file,
  ASP roots and absolute `HRC_ASPD_SOCKET` pointing at
  `%USERPROFILE%\\praesidium\\var\\aspd\\run\\aspd.sock`. Expand paths before
  writing the file. Keep the default var/run/hrc and var/state/hrc roots.
  Add `ASP_HOME` (an empty `var\\spaces-repo`), `ASP_AGENTS_ROOT`, and an
  empty `WRKQ_PRINCIPAL_REF=`, because the desktop's user environment names
  `agent:alphawin`. Configure federation before enrolling.
* Clone `var\\agents` and `hrc-runtime` with `core.autocrlf=input` and
  `core.symlinks=false`. An ssh session is elevated and can create
  symlinks that desktop processes can't copy. Its files belong to
  Administrators, so finish with `icacls <dir> /setowner "alpha\\lherr" /T`.
* The wrkq client has no Windows self-update. mable@wrkq runs
  `just install-windows-client` in wrkq after each release that changes
  the RPC schema. HRC runs that client from Path.
* `stage` keeps one inbound firewall rule, `praesidium-hrc-peer`: TCP 18490 on
  the Tailscale interface. Tailscale's own rule covers Private networks only,
  and its adapter can read as Public for a moment at boot. `stage` also removes
  the rules that Windows' "allow access" prompt makes for a release's
  `rusthrc.exe`, because a Block among them cuts this node off from its peers.
  If it can't, it warns and the deploy continues.
* With the interactive user signed
  in, run the following from the profile in pwsh.

```powershell
$current = "$env:USERPROFILE\\praesidium\\var\\hrc-owner\\hrc-runtime-current"
& "$current\\hrc-owner.ps1" register
& "$current\\hrc-owner.ps1" status
```

The `hrc` task runs `ensure`. Explorer starts the door-only keeper, which
launches rusthrc directly with a 45-second grace period. See the
[keeper controls](../crates/hrc-keeper/README.md) for durable stops and
unregistration. The keeper itself can stay on an older release.

`just deploy-alphawin <ref> <aspd> <restart>` defaults to `@max3 @max3 wait`.
Both running and selected HRC commits must be ancestors of the target.
As on a sole Delta, ASP must already be serving the target. Use `current`
to pin the live ASP commit. The driver checks agent-spaces'
`just aspd-status-windows alphawin` and HRC's own probe before staging
and after readback. A Mable primary handles any required ASP change with
`just aspd-deploy-windows alphawin <full-sha>` in agent-spaces.

Under `var\\hrc-owner`, stage selects an immutable
`hrc-runtime-releases\\release-*` by moving the `hrc-runtime-current`
junction. It keeps the selected release, newest five and releases with
live executables, including PTYs and other services' keepers. As on Delta,
a pending schema requires a checked backup before selection. The invoking
seat requests the restart through the lifecycle door. Boot-check reads
the owner log after the pre-restart byte mark and checks the store.
Readback requires the selected commit, keeper child PID and creation time,
and this boot's complete broker warmup. A refused restart leaves the
selection staged. Rerun the recipe from an authorized seat.

The deploy ends with `just check-alphawin`, which you can also run by itself
from a seat on max3. It starts one test seat, `clod@hrc-runtime:T-17454`, on
alphawin and waits for its first turn, then checks that no terminal window
opened on the desktop. It also opens and reconnects terminals from alphawin on
the calling seat, with no key pressed. A fault fails the deploy, which is
already live by then; the `[check-alphawin]` line says what broke. The test
seat never starts while someone is playing: Voxelworld touched in the last five
minutes, or another program that isn't a browser using the GPU. The check then
says `HALF CHECKED`: run it again later. Lance allowed that one seat, for this
check only (2026-12-25).

### Delta on Linux

Delta is a consumer node. Its ASP and HRC releases build on x86_64 Linux from
pinned source commits. Install the normal Rust and Bun toolchain, `just`,
`zsh`, `tmux`, `lsof`, and Zig 0.17. The Linux HRC install builds
libghostty-vt from the commit in `crates/hrc-pty/GHOSTTY_COMMIT` using
`~/praesidium/scriptable-ghostty`. The Darwin release keeps its vendored archive.

The ASP systemd unit is `praesidium-raspd.service`: raspd serves alone, and the
HRC unit starts after it. Stage the HRC unit from the canonical checkout with
`just install-systemd-owner` and stage the first installed release with
`bash scripts/hrc-owner.sh stage --initial --expect-commit <sha>`. Linux runs
the immutable release directly through `hrc-runtime-current`. The unit reads
additional node-local settings from `~/praesidium/var/config/hrc/owner.env`
and uses the canonical HRC state and runtime roots. Mable configures
federation and enables the user units and lingering for the live activation.
The kernel binary, modules and unit are installed by the praesidium-kernel
recipes.

The lifecycle door authorizes HRC stop and restart as on Darwin. On Linux,
systemd restarts the owner after a completed restart and leaves it down after
a completed stop. Each hrc-pty supervisor or dedicated tmux server starts in
a separate user scope so the seat can survive owner replacement. Prove both
hosting paths across a granted restart in isolated state before enrolling the
node. After enrollment, a fresh Delta-pinned seat must answer room mail using
the shared registry, and the user services must return after reboot.

`just deploy-delta` promotes an already healthy Delta node and proves the
systemd-owned process, running source commits, and broker reattachment.
`just fleet-status` shows Delta in the normal parity table.

Guards, all checked before anything moves (the agent-spaces checkout never moves —
aspd builds in a throwaway worktree at the exact target, so another agent's branch
there neither blocks nor is disturbed by a deploy; its target is still
containment-checked):

- **Containment** — the target must be contained by freshly fetched `origin/main`.
- **Direction** — the checkout must be at or behind the target. `--ff-only`
  cannot move backwards, so a checkout ahead of it would no-op and still report
  green. Going backwards is an operator decision.
- **Identity** — after the step, the running process must report the target
  commit/version. A restart onto a **stale** release looks exactly as healthy as a
  correct one; only the identity tells them apart.

Each step skips when its process already runs the target under its label, but its
identity assertion still runs.

`ssh <host> <cmd>` gets a non-interactive, non-login shell that reads only
`~/.zshenv`, and svc's does not add `~/.bun/bin` or Homebrew — `hrc` and `just`
are missing there. The recipes prepend the canonical locations rather than
requiring the dotfiles to agree.

**One bun, one place (T-08855).** Every node runs the official bun build in
`~/.bun/bin/{bun,bunx}` (bunx a symlink to bun), with no Homebrew or npm-global
copy anywhere on PATH. A block at the end of each node's `~/.zprofile` moves
`~/.bun/bin` to the front of the login PATH (`/etc/zprofile`'s path_helper
reorders what `.zshenv` set), because `zsh -lc` seats resolve bun that way. Any
praesidium LaunchAgent that execs bun directly pins `~/.bun/bin/bunx` by
absolute path. On 2026-09-23 max3's plist pinned an
npm-global bunx that was later uninstalled, and it would have died on its next
restart. `fleet-status` prints `BUN-LAYOUT`, which reads `canonical` or names the
stray copy or plist. Bump bun fleet-wide in one pass (same version and revision
on every node, `bun --revision`), never with a node-local `bun upgrade`.

**Supervisors.** Darwin nodes run as console user `lherron` under
**gui LaunchAgents** in `gui/<uid>`. `hrc server stop|restart` is a thin
client of the daemon's lifecycle endpoint: the daemon decides authority from
the credential it minted, and the CLI never signals or kickstarts a running
daemon (T-09861). Changing plist env = edit `EnvironmentVariables`
**and reload the job** (`launchctl bootout gui/<uid>/<label>`, then `bootstrap
gui/<uid> <plist>`) — `restart`/`kickstart` do NOT re-read the plist.

hrcdev's `com.praesidium.hrc-server` job is **not** unsupervised: the claim that it ran with no
plist, orphaned to PID 1, was wrong and is what let T-07957 pass as a green deploy
over a detached daemon carrying none of the plist's environment. Until T-07958 it
also declared a second, root `/Library/LaunchDaemons` job for the same label; that
is retired (`.retired-T07958`). Its gui LaunchAgent carries
`VERDACCIO_REGISTRY=http://127.0.0.1:4873/`, but that value never reaches an
agent shell. Publish containment is enforced at the publish boundary instead,
keyed on node identity: `scripts/lib/publish-containment.ts` lists `hrcdev` in
`CONTAINED_NODE_IDS` and refuses any non-loopback publish from it, with no
override flag (T-07959). `deploy-hrcdev` names the loopback registry explicitly
for its `just install`. If a node ever
declares two jobs for one label again, pick one — `hrc server restart` refuses
to self-daemonize past an unloaded LaunchAgent (T-07957), so the deploy lane
stays red until it is resolved.

Env is read from `process.env` only: it lives in the node's plist
`EnvironmentVariables` and applies on the next supervisor (re)load. Never infer
launchd management from a plist's presence — a self-daemonized process orphans to
PID 1 identically. Check `launchctl print gui/<uid>/<label>` and whether the
running argv matches the plist's `ProgramArguments`.


## HRC owner: Bun or rusthrc

The `hrc` and `rusthrc` commands both select the installed native CLI.
`fleet-status` reports a separate `CLI` column: `rusthrc` requires PATH to
resolve to the current installed binary; `bun`, `foreign`, or `missing` is drift.
Deploy readback refuses drift before checking daemon health.

A node's HRC owner is native rusthrc (T-11893). On Darwin it runs under the
label `com.praesidium.hrc-server`;
`scripts/hrc-owner.sh kind` checks the installed plist and the `OWNER` column
of `just fleet-status` reads the running binary. The one-time Bun-to-rusthrc
switch (`just switch-owner-rusthrc`) was deleted in T-13056. A
rusthrc owner execs `~/praesidium/var/hrc-owner/bin/rusthrc`, a fixed, real
copy of a staged installed release, signed by the node identity when one is
configured so that macOS TCC grants survive releases (T-12224;
`crates/hrc-native/README.md`). A plist not yet moved there by
`just refresh-owner-exe <node>` still execs the release link
`~/praesidium/var/hrc-owner/hrc-runtime-current/bin/rusthrc`.

With the node signing identity configured, staging also places a signed
`com.praesidium.hrc-pty` at `~/praesidium/var/hrc-owner/bin/hrc-pty` for
the macOS Local Network grant. New seat supervisors use this path, or the
daemon's release copy when the fixed binary is absent. Running supervisors
keep their executable until the seat restarts.

- **Deploy.** On a rusthrc owner, `just install` alone changes nothing that
  runs, so the lane stages the new release (`hrc-owner.sh stage`, which also
  prunes old staged releases; see `docs/state-retention.md`) before the
  restart. A node whose plist is not a rusthrc owner refuses the deploy.
- **Schema** (T-12840 §3-4, T-13056). The daemon migrates its own store at
  boot, under the store lock and before it binds; no other process writes the
  store. The lane reads `hrc-owner.sh schema-state` first, with the installed
  release's own `rusthrc store state` (read-only, no store lock, never creates):
  `current` and `pending` proceed, anything else (`ahead`, `below_baseline`,
  `not_hrc`, `absent`, `unreadable`) refuses before any backup or stage. On
  `pending`, stage first takes an online backup with `rusthrc store backup`
  (`VACUUM INTO`, read-only, `quick_check`) to
  `backups/pre-activate-<stamp>-<pid>.sqlite` while the old daemon still serves,
  refusing when the volume lacks the store and WAL plus 2 GiB. It deletes no
  older backup; the daemon's nightly retention ages them at 7 days. The invoking Mable seat then restarts the node, and
  `hrc-owner.sh boot-check` reads the boots after the restart from the owner log:
  any `store.migration_failed` fails the deploy naming the failing id and the
  number of failed boots (launchd's retries), and otherwise the store must read
  `current` for the running exe. A failed migration leaves the store at its
  previous set; recover by deploying the previous release. Nothing pending takes
  no backup. The keep-manual scratch e2e is `scripts/hrc-owner-schema-e2e.sh`.
- **Turn attention.** The classifier runs as the `turn-attention` module in
  each node's Praesidium kernel. Its source and activation belong to
  praesidium-kernel; HRC owner deployment does not install a classifier.
- **Readback** (`_node-readback`) also requires
  this boot's `broker.warmup.complete` with `attached == total` in the log the
  plist names.
- `launchd-install` manages only auxiliary jobs; the native owner plist is node-maintained
  by `hrc-owner.sh`, with no checkout template.

## hrcdev — the Tart VM (max3)

**"hrcdev" in this repo always means the Tart macOS guest VM hosted on max3.** It
is a full logical node: roster id `hrcdev`, its own checkout at
`~/praesidium/hrc-runtime`, its own atomic releases, its own daemon, and its own
deploy recipe (`just deploy-hrcdev`).

The old **`hrc-dev` lane** (a `git archive` export at
`~/praesidium/var/install/hrc-dev/tree` run by LaunchAgent `com.praesidium.hrc-dev`)
was retired 2026-10-02 (T-10025 follow-up, Lance). Nothing should run HRC from it;
"hrcdev" only ever means the VM.

Tart macOS guest, `ssh hrcdev` (or `ssh lherron@192.168.50.45`). ssh timing out
while `tart list` says **running** means the vmnet bridge lost its uplink —
`ifconfig bridge100` shows `member: vmenet0` with no `member: en7`. It is not
tailscale and not guest sleep. Fix without restarting the guest: `sudo ifconfig
bridge100 addm en7` (macOS uses `addm`/`deletem`). LaunchAgent
`com.praesidium.hrcdev-vm-watchdog` (300s) auto-repairs; log
`var/logs/hrcdev-vm-watchdog.log`.

**Guest provisioning is not a copy of max3** — the guest was built credential-native
(T-07279/T-07281), so host-only conveniences are absent and host-only workarounds
linger. Two traps that cost real time:

- **Never deliver a Claude token through a shim, shell profile or node-wide variable.**
  hrcdev once had a `~/.local/bin/claude` zsh shim that exported
  `CLAUDE_CODE_OAUTH_TOKEN`. ASP launch artifacts put it in `argv[0]`, so every
  harness session got an inference-only token and `claude auth login` could not
  bring `/remote-control` back. Tokens now come only from the file described in
  [Claude credentials](#claude-credentials).
- **Do not pin interpreter minor versions in agent-home hooks.** max3 has
  `~/.local/bin/python3.12`; the guest has only `python3` (3.14). A
  `#!/usr/bin/env python3.12` shebang in the shared `defaults` hooks made every
  PostToolUse hook exit 127 on the guest. Shebangs in `var/agents/spaces/**/hooks`
  are fleet-wide — keep them at `python3`.

### Claude credentials

max3 uses a normal `claude auth login`. mini, hrcdev and Delta share one one-year
`claude setup-token` (Lance rulings 2026-12-06 and 2026-12-09), because a login ends 30 days
after its browser sign-in and refreshing it does not extend that.

A node uses a token when `~/.config/praesidium/claude-oauth-token` exists. The
broker reads it at each managed Claude launch and sets `CLAUDE_CODE_OAUTH_TOKEN`
for that launch only. Without the file the launch uses the node's login. An empty
or unreadable file fails the launch with an error naming the path. The directory
is mode 0700 and the file 0600, one line. Any process running as that user can
read it. Never put the value in mail, a task, argv, a plan or a log.

Seats on a token have no Remote Control, Claude in Chrome or claude.ai connectors;
they start normally and ignore `--remote-control`. `claude` run by hand or by a
script outside HRC still uses the node's login.

- **Add or rotate:** on max3, Lance runs `claude setup-token`, copies the token it
  prints, and runs `just claude-token <mini|hrcdev|delta>` in this checkout for each
  node. That writes the file from the clipboard without showing it. Alternatively,
  write one node and copy it node to node with
  `ssh hrcdev 'cat ~/.config/praesidium/claude-oauth-token' | ssh <node> ...`,
  keeping the file's modification time, which the check reads as the mint date.
  Restart that node's Claude seats, since a running seat keeps the
  credential it started with. Then revoke the old token from his Claude account. Revoking the shared token
  cuts off all three nodes at once.
- **Switch back to a login:** delete the file, run `claude auth login` in the
  node's own session if the stored login has lapsed, and restart its Claude seats.
- **Check:** Lance watches expiry himself (2026-12-09). `scripts/claude-auth-expiry.py`
  reports a node's login end, or the token's, taking the token file's modification
  time as its mint date. Run it in the node's own session: over ssh the macOS
  keychain is locked, so a good login reads as logged out there. The daily
  `mable/claude-auth-expiry-<node>` schedules exist but are disabled.
- **Is a seat on the token?** Claude removes the variable from `process.env`, so
  `env` inside the session won't show it. Count it in the launch environment
  without printing it: `ps -Eww -p <claude pid> | grep -c CLAUDE_CODE_OAUTH_TOKEN=`.

There is no Bun owner to roll back to: the Bun daemon and CLI packages were
deleted in T-13157. A saved Bun rollback plist names an entrypoint that no
release contains; recover by deploying a previous rusthrc release.
