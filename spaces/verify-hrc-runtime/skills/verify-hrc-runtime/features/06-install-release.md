# 6. Install and release

How a build becomes the installed `hrc` and the running daemon: `just install` builds an immutable release from
`git archive HEAD` away from the checkout, smokes its entrypoints and atomically repoints
`~/.bun/install/hrc-runtime-current` (the CLI); on an owner node `scripts/hrc-owner.sh stage` copies that
release into `~/praesidium/var/hrc-owner/hrc-runtime-releases/` and repoints
`var/hrc-owner/hrc-runtime-current` (the daemon); the daemon runs it only after a restart. Code:
`scripts/atomic-install.ts`, `scripts/hrc-owner.sh` (`stage`, `log-path`, `schema-state`, `log-mark`, `boot-check`),
`scripts/install-dirty-guard.ts`, `scripts/install-policy.ts`, `scripts/lib/install-source-scope.ts`,
`scripts/lib/native-release.ts` (cargo builds of `rusthrc` and `hrc-pty`), `packages/hrc-core/src/release-prune.ts`
(the install prune), `crates/hrc-common/src/release.rs` + `crates/hrc-native/src/server/front/release.rs`
(the daemon's release capture), `crates/hrc-cli/src/server_status.rs`. Docs: `docs/atomic-install.md`,
`~/praesidium/build_deploy_guide.md`, `justfile` (`install`, `deploy-*`, `fleet-status`, `refresh-owner-exe`). The
Windows node: `scripts/windows-release.sh`, `scripts/hrc-owner.ps1`, `docs/fleet-deployment.md`.

## Sub-features

- The installed CLI: `~/.bun/install/hrc-runtime-current` → `hrc-runtime-releases/release-<stamp>-<pid>`;
  `~/.bun/bin/hrc` and `~/.bun/bin/rusthrc` both → `hrc-runtime-current/bin/rusthrc` (the native CLI, f29deeb5;
  2026-11-02, T-12291); `praesidium-release.json` in each release (releaseId, `hrcBuild.sourceCommit`,
  `setVersion`, `aspContracts`, `installedAt`). Each release carries `bin/hrc-pty` and `bin/rusthrc` with their
  `.inputs` digests (install builds them on build1 through `rbuild --mac --pull`, falling back to local cargo,
  since 54c56b7c; ad-hoc signed `Identifier=rusthrc-<hash>`, 2026-11-09). The embedded kernel runs inside the owner rusthrc and shares its
  release and lifetime; the T-12019 separate-kernel install gate retired in T-12141.
- The owner tree (T-11930, 16dde77a): launchd `com.praesidium.hrc-server` runs `praesidium-launch
  ~/praesidium/var/hrc-owner/bin/rusthrc server serve`, the signed fixed exe (2026-11-16; through 2026-11-09 the
  plist named `hrc-owner/hrc-runtime-current/bin/rusthrc`). That exe is the owner release's `bin/rusthrc` re-signed
  with the identity in `var/hrc-owner/codesign.identity` (`Identifier=com.praesidium.rusthrc`, `TeamIdentifier=not
  set`), so `cmp` against the release bin differs by design (`scripts/hrc-owner.sh#prepare_owner_exe`); prove it is current by
  `var/hrc-owner/bin/rusthrc --version`, which names `releaseId <owner current>, sourceCommit <sha>` (the stage
  probe requires that, `scripts/hrc-owner.sh#prepare_owner_exe`). It still reports `release.mode atomic` with the owner release as
  `releasePath`. Since c6bc8c22 (T-14688) the owner tree holds a second fixed exe, `var/hrc-owner/bin/hrc-pty`
  (`Identifier=com.praesidium.hrc-pty`, copied and signed by stage beside `rusthrc`), and new seat supervisors exec
  it: 32 `hrc-pty serve` from that path and none from a release on 2026-11-30, while `hrc-pty attach` clients still
  run their release's `bin/hrc-pty` (the descriptor argv, feature 8). With no signing identity stage leaves the
  release copy in use (source-only: `scripts/hrc-owner.sh`, daemon `supervisor_binary`). `hrc-owner.sh` verbs: `kind` (prints `rusthrc`), `log-path`, `schema-state`, `stage`, `log-mark`,
  `boot-check`, `refresh-plist`, `bootstrap`. `hrc-owner.sh stage` proceeds on a
  `current` or `pending` store and backs the store up first when `pending` (T-13056). `hrc-owner.sh schema-state
  [--exe <rusthrc>]` is a read-only probe through the installed release's own `rusthrc store state` (the
  runner's read-only classification, no lock, never creates) printing `current|pending|ahead|below_baseline|
  not_hrc|absent|unreadable`; `just deploy-*` proceeds only on `current|pending`. A build that predates `store
  state` is read through its `server status` schema, `current` only when nothing is pending. Both `current` manifests were identical
  (release-20261116031606289-34371, 439a7d34, installedAt 03:17:25Z, 2026-11-16; release-20261128232600682-91308,
  66bcf5e0, installedAt 23:27:05Z, read 2026-11-30, contracts `0.1.1-dev.20261128015855`); `aspContracts` lists five since
  30c1ed3e (`agent-scope`, `cli-kit`, `spaces-harness-broker-protocol`, `spaces-harness-broker-client`,
  `spaces-runtime-contracts`). A release is `bin/{rusthrc,hrc-pty}` plus `.inputs`, `node_modules`, the manifest and
  the remaining TS packages (`agent-action-render`, `hrc-core`, `hrc-events`, `hrc-frame-render`, `hrc-sdk`; the
  stage prune runs `packages/hrc-core/dist/release-prune.js`).
- The daemon's view: `~/.bun/bin/hrc server status --json` `.release` (mode atomic, releaseId, releasePath, manifestPath,
  `hrcBuild.sourceCommit`, aspContracts, installedAt, processStartedAt, `runningEqualsInstalled`);
  `binaryPath`/`packagePath` are `current_exe`, so they follow the plist: `…/var/hrc-owner/bin/rusthrc` and
  `…/var/hrc-owner/bin` on 2026-11-16 (the owner link spelling through 2026-11-09); schema
  `0148_session_index_ignores_attach_activity`, `pending: []` (2026-12-21). `runningEqualsInstalled` compares releasePath with `releasePath/../../hrc-runtime-current`, the
  OWNER link, so after `just install` without `hrc-owner.sh stage` it still reads `true` (seen live on 2026-12-07,
  Gotchas; `crates/hrc-native/src/server/front/release.rs#Release.capture`). Install moves `~/.bun` current, stage moves the owner's, only `hrc
  server restart` moves "running": compare `basename "$(readlink ~/.bun/install/hrc-runtime-current)"` with
  `.release.releaseId` yourself.
- The dirty guard: `bun scripts/install-dirty-guard.ts --source-root=$PWD` refuses tracked source
  modifications (docs, `architecture/` and prose extensions don't count).
- Release pruning (T-10024; there is no `~/.bun/bin/hrc admin release` command). **The install prune** (atomic-install.ts
  → release-prune.ts) still runs on `~/.bun/install/hrc-runtime-releases` after its cutover: it deletes every
  release except current and those a live host process holds (cwd, manifest or `bin/*` open, or argv inside;
  T-11830), names them in `heldBy` and prints `held by live processes …`; a holder probe that fails its own
  control refuses `live-holders-unavailable`. On an owner node the daemon's releasePath is in the owner tree,
  so it keeps nothing extra for the daemon (source-only, 2026-11-02: `packages/hrc-core/src/release-prune.ts#pruneReleaseDirs`). 1 directory there
  on 2026-11-02, 2 on 2026-11-09. **Native prunes nothing**: a native scratch left both trees unchanged (2026-11-02, T-12291,
  `00-guard`); the daemon-start prune `server.start.release_prune` is Bun only. `hrc-owner.sh stage` prunes the
  owner tree as its last step (T-12695): it keeps current, the newest 5, the daemon's release and any held by a
  live process, and prints `[stage] release prune: …` or `… skipped: <reason>; nothing deleted`
  (`scripts/hrc-owner.sh#prune_owner_releases`). The tree went from 53 (2026-11-02) to 17 (2026-11-09, 2.8 GB) to 16 (2026-11-16, 2.2 GB):
  the newest 5 plus 11 older ones, each named by ≥1 live process argv (`T-13633/06-install-release/drive.txt`),
  to 5 (719 MB) on 2026-11-30: once supervisors ran from the fixed `bin/hrc-pty`, the 66bcf5e0 stage printed
  `release prune: removed 2 […]; kept 5` with no holders (`~/praesidium/var/scratch/hrc-runtime/primary`, where deploy
  scratch lives since d6cf508e). On 2026-12-07: 6 releases, 875 MB (the sixth was held at the last stage and its
  holder has since exited), and `~/.bun` held 2, the older one pinned by an `hrc-pty serve` of a leftover ACP test
  root (`/tmp/acp-p3-hrc-…`, pid 29259). On 2026-12-14: 5 releases, 753 MB, and 1 in `~/.bun`.
- `hrc-owner.sh stage` on a `pending` store writes a `pre-activate-*.sqlite` backup with `rusthrc store backup`
  (`VACUUM INTO`, read-only, passes `quick_check`) after a free-space check (store + WAL + 2 GiB). Since 91665c6c it
  first moves older local backups to the directory named in `var/hrc-owner/backup-offload` (max3: the NAS,
  `~/nas/artifacts/hrc-backups/max3`, kept 30 days; a failed copy warns and stays local), as does the operator verb
  `hrc-owner.sh offload-backups` (source-only; one local file, 13.2 GB on 2026-12-14, 23.7 GB a week earlier); the daemon then migrates at boot. Backups written by the retired Bun `activate` left `-shm`/`-wal` siblings behind (one 25 GB backup plus both siblings in
  `var/state/hrc/backups/` on 2026-11-09); on 2026-11-30 the only file is the 66bcf5e0 stage's
  `pre-activate-20261128T232707Z-92284.sqlite` (25 GB, migrations 0137/0138), no siblings. The daemon ages backups nightly and reports `.data.backupsRemoved` in
  `retention.report` (feature 7, T-13046).
- The front door (T-11822) is gone: `scripts/front-door.ts` and the `just front-door-*` recipes were deleted
  in e60e97a3 (2026-11-09).
- `launchd-install|uninstall` manage auxiliary jobs only. The native owner plist is node-maintained
  by `hrc-owner.sh`; the former tracked Bun owner template is deleted (T-13126).
- **Needs operator, never driven by this skill:** `just install`, `hrc-owner.sh stage|boot-check|refresh-plist|offload-backups`,
  `just refresh-owner-exe`, `just publish`, `just deploy-chain <sha>` (svc → max3 → alphawin; `order=migration` adds a schema comparison after
  each; alphawin is last because the desktop may be off, 34724486; hrcdev is out while its VM is off, 62634d74, and delta
  until its power controller is reset, d7d2c169), `just deploy-fleet` (max3's build to svc and alphawin), `just
  check-alphawin` (ends `deploy-alphawin` since cd12bf46: it starts a test seat there and opens terminals), `just build-windows|install-alphawin|
  deploy-alphawin`, `just claude-token <host>` (Lance only: one setup-token shared by mini, hrcdev and delta; its
  read-only companion `scripts/claude-auth-expiry.py` answered "20 days left", rc 0, on 2026-12-14), `just deploy-delta` and `just install-systemd-owner`
  (the Linux node, T-14846: there the owner runs the release link under a systemd user unit,
  `systemd/praesidium-hrc.service`, not a signed fixed exe under launchd; `docs/fleet-deployment.md`), `just deploy-*` (stages only when `DEPLOY_RESTART_NEEDED=1` and
  `schema-state` is `current` or `pending`, then restarts and runs `boot-check`, which fails on
  `store.migration_failed` since the restart; T-13056), `just launchd-install|uninstall`,
  `~/.bun/bin/hrc server restart`. Install-then-restart on an owner node is install →
  `hrc-owner.sh stage` → a Mable-primary restart, then `.release.releaseId` = both `current` links at the new
  sourceCommit; write it down as an operator step.
- `just fleet-status` is the read-only fleet check: one row per node with HRC, ASPD and kernel commits and
  `running==installed`. On 2026-12-14 it listed five `healthy` nodes in 9 s, max3 on 2c2a4223 and the other four on
  34724486 (`drive-fleet.txt`). On 2026-12-28 max3, svc, delta and alphawin were `healthy` on 90fd93c2 and hrcdev
  `unreachable`, rc 0. From an agent seat max3's BUN-LAYOUT row shows the seat's own PATH farm, not `canonical`.
- The Windows node alphawin (T-16419, source-only): max3 cross-compiles `bin/{rusthrc,hrc-pty,hrc-keeper}.exe` from a
  Git archive and ships a tarball with no JS packages. `hrc-owner.ps1` stages it and repoints the
  `hrc-runtime-current` junction, and `hrc-keeper.exe`, started by a scheduled task, runs and relaunches the daemon
  from that junction. There is no signed fixed exe. The macOS install ships no keeper.
  Since d6b2297e (T-16989) the Windows release also ships Microsoft's ConPTY, `bin/conpty.dll` and
  `bin/OpenConsole.exe` (NuGet 1.25.261218001, cached on max3 under `var/cache/hrc-runtime/conpty/`), and readback
  checks them. Read over ssh 2026-12-21 (`T-17040/06-install-release/drive-windows.txt`): alphawin's
  `hrc-runtime-current\bin` held `conpty.dll` (117048 B), `OpenConsole.exe`, `hrc-keeper.exe`, `hrc-pty.exe` and
  `rusthrc.exe`, manifest `release-20261221T031933Z-d6b2297e5872-nyAwk61O` at d6b2297e, and its seat supervisors log
  `conpty provider bundled <release>\bin\conpty.dll` (feature 8). `stage` also keeps one inbound firewall rule for the
  peer port, `praesidium-hrc-peer` (8efa1800): it read `Allow` beside the same five files at 90fd93c2 (2026-12-28).
- Only the daemon migrates, at boot under the store lock (T-12840 §3, T-12854); the Bun `hrc-owner.sh activate`
  door and the Bun-to-rusthrc switch were deleted in T-13056. Scratch proof:
  `scripts/hrc-owner-schema-e2e.sh` (keep-manual; `~/praesidium/var/wrkq-artifacts/T-13056`).

## How to get to it

Read-only from any shell: both trees, the plist, `~/.bun/bin/hrc server status --json`,
`~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log` (`hrc-owner.sh log-path`), lsof on the daemon pid, the
dirty guard from the canonical checkout. A native scratch (`hv scratch up`) is the control: it reports
`unmanaged` and must leave both trees unchanged.

## Driving it

```bash
readlink ~/.bun/bin/hrc ~/.bun/bin/rusthrc ~/.bun/install/hrc-runtime-current ~/praesidium/var/hrc-owner/hrc-runtime-current
for m in ~/.bun/install ~/praesidium/var/hrc-owner; do jq -c '{releaseId, src: .hrcBuild.sourceCommit, installedAt}' $m/hrc-runtime-current/praesidium-release.json; done
ls ~/.bun/install/hrc-runtime-releases | wc -l; ls ~/praesidium/var/hrc-owner/hrc-runtime-releases | wc -l; du -sh ~/praesidium/var/hrc-owner/hrc-runtime-releases
plutil -extract ProgramArguments json -o - ~/Library/LaunchAgents/com.praesidium.hrc-server.plist   # var/hrc-owner/bin/rusthrc (fixed exe)
~/praesidium/var/hrc-owner/bin/rusthrc --version; for b in rusthrc hrc-pty; do codesign -dv ~/praesidium/var/hrc-owner/bin/$b 2>&1 | grep -E 'Identifier|TeamIdentifier'; done   # releaseId = owner current; com.praesidium.{rusthrc,hrc-pty}
ps -axo command | grep -E '^[^ ]*hrc-pty (serve|attach)' | awk '{print $1, $2}' | sort | uniq -c   # serve from var/hrc-owner/bin; attach from releases
jq -c '.aspContracts|map(.name)' ~/.bun/install/hrc-runtime-current/praesidium-release.json
bash ~/praesidium/hrc-runtime/scripts/hrc-owner.sh kind; bash ~/praesidium/hrc-runtime/scripts/hrc-owner.sh schema-state 2>/dev/null   # rusthrc, current
~/.bun/bin/hrc server status --json | jq -c '{binaryPath, release: (.release|{mode, releaseId, src: .hrcBuild.sourceCommit, runningEqualsInstalled}), schema: (.schema|{storeVersion, pending, schemaAhead})}'
basename "$(readlink ~/.bun/install/hrc-runtime-current)"         # == .release.releaseId, else install is ahead of running
P=$(~/.bun/bin/hrc server status --json | jq -r .pid); lsof -nP -p $P | awk '{print $NF}' | grep -E 'hrc-owner|hrc-runtime-releases|rusthrc-owner' | sort -u
grep -cF release_prune ~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log   # 0: native never prunes
cd ~/praesidium/hrc-runtime && git rev-parse HEAD origin/main       # installed lags HEAD between installs
cd ~/praesidium/hrc-runtime && bun scripts/install-dirty-guard.ts --source-root=$PWD; echo "rc=$?"
```

## Gotchas

- **Installed lagging HEAD is the usual state.** On 2026-10-26 installed and running were 02661aeb, six commits
  behind HEAD = origin/main. On 2026-11-02 `~/.bun` current, owner current and `.release` all named 9861ae0e
  (T-12291); on 2026-11-09 all three named 846648d8, one docs commit behind HEAD 694e6931 (T-12756); on 2026-11-16 all three named 439a7d34 = HEAD (T-13633); on 2026-11-23 all three named 4b31f208, one reaper-script commit behind HEAD 375b8156 (T-14430); on 2026-11-30 all three named 66bcf5e0, five deploy-recipe/Linux commits behind HEAD 0529111d (T-14885); on 2026-12-07 the CLI was bedf5888 and the daemon ccfebf45, HEAD f1341275 (T-15929); on 2026-12-14 all three named 2c2a4223 = HEAD (T-16515); on 2026-12-28 all three named 90fd93c2 = HEAD (T-17823). Compare the claim's commit with `.release.hrcBuild.sourceCommit` and both `current` links, not
  with HEAD.
- **`runningEqualsInstalled: true` is not "the latest install is running" on an owner node.** It compares
  against the owner link only; an install that was never staged still reads `true`. Live on 2026-12-07: `~/.bun`
  current was release-20261204170326682-98906 (bedf5888), owner link, fixed exe and daemon were
  release-20261204130522602-23121 (ccfebf45), and the field said `true`. `git diff --stat ccfebf45 bedf5888` showed CLI
  help, a fixture and docs only, so no daemon code was waiting.
- **The daemon holds no manifest, and no release file at all under the fixed exe.** lsof on pid 81530 showed only the
  owner release's `bin/rusthrc` and `rusthrc-owner.log` (2026-11-02, T-12291); pid 37077 showed only
  `var/hrc-owner/bin/rusthrc` and the log (2026-11-16), so lsof no longer names the running release: read
  `.release.releasePath` and the exe's `--version`. It holds `var/run/hrc/kernel.sock`; the `hrc-kernel.sock` compatibility symlink is gone since c3a8535a (2026-11-23:
  `kernel.sock`, `kernel.sock.lock` and stale `hrc-kernel.lock`, `hrc-kernel.sock.lock`). "Every atomic daemon holds its own manifest for life" is Bun only.
- **A held owner release outlives its holders until the next stage.** Since c6bc8c22 supervisors no longer pin
  a release; only `hrc-pty attach` clients do (6 on 2026-11-30: 5 on current, 1 on the 11-28 10:47Z release, both inside
  the newest 5). Before it, 16 of 53 staged releases were held by
  live processes on 2026-11-02, mostly `hrc-pty` seat supervisors, some with a link-spelled argv (T-12291, owner-release holder census), so the owner-tree prune relies on the lsof/txt holder probe as well as argv (T-12695). In
  `~/.bun` a held release likewise outlives its holders until the next install.
- **Any Bun daemon started from a release is a pruner for its directory** (Bun only): a scratch Bun `~/.bun/bin/hrc server
  serve` from the installed tree deleted production's running release on 2026-10-26 (04:50Z, EN-36056); in
  the owner tree it would take up to 16 directories (17 on 2026-11-09). `rusthrc` prunes nothing: native scratch `t-12291` reported
  `unmanaged`, and both trees' listings hashed identical before and after with live pid 81530 unchanged
  (2026-11-02, T-12291, `00-guard`). The Bun prune line (`server.start.release_prune`, `.data.pruned`,
  `.data.failed`, `heldBy`) appears only in the frozen Bun log.
- **Three old log files are decoys.** `~/praesidium/var/logs/hrc-server.log` (0 bytes),
  `var/logs/hrc-server.err.log` (frozen 2026-10-14) and `var/logs/hrc-runtime/hrc-server.log` (the Bun owner's,
  frozen 2026-10-26T15:37Z); the live log is `var/logs/hrc-runtime/rusthrc-owner.log`.
- **The dirty guard grades the whole shared tree.** On 2026-10-05 it refused (rc 1) on four hrc-server files
  other sessions had modified; on 2026-10-19 it passed ("no tracked source modifications", rc 0); on
  2026-10-26 it refused on this skill's own uncommitted `hv` (an extensionless script counts as source). A
  pass that finds others' edits proves the refusal, not the clean pass.

- **A sole-mode aspd node is never reinstalled by an HRC deploy** (fce51d29, 426130a6). Where the node's aspd
  `config.json` has `.frontDoor.sole == true`, the deploy refuses to move aspd ("aspd moves go through
  agent-spaces' activation") and proves the aspd pid under `.frontDoor.label` (default `com.praesidium.raspd`)
  (source-only, 2026-11-23: `justfile`; deploys are operator-only here).

- `just verify` is now the crate graph, the shared scope fixtures and the cargo leg when Rust inputs changed
  (`just --show verify`, 2026-12-21, unchanged 2026-12-28; the cargo leg now also runs `two_node_seat_ops.py` and
  `broker_releases.py`; `just architecture-records` is gone, df153edb); post-push verify measures from
  the last green commit (7a0c1dd5). The `.inputs` digest no longer covers `packages/hrc-core/package.json` (source-only).
- A test fixture can leave a supervisor running from the owner link rather than the fixed exe: on 2026-12-21 one
  `hrc-runtime-current/bin/hrc-pty serve --socket /tmp/amp-7045-1/hrcpty.sock --runtime-id
  runtime_admission_matrix_…`, started 2026-12-19, beside 47 on `bin/hrc-pty`. It is not a seat and holds no release
  outside the owner link; don't count it as a supervisor that missed the fixed exe.

## Proven when

`~/.bun` current, owner current, both manifests, the fixed exe's `--version` and `server status` name the same
releaseId and sourceCommit with `runningEqualsInstalled: true` (or `~/.bun` is ahead through an install nobody
staged, and you name both commits and what differs), the plist and `binaryPath` name
`var/hrc-owner/bin/rusthrc`, and lsof on the daemon pid shows that exe;
`~/.bun/install/hrc-runtime-releases` holds current plus whatever the last install prune's `heldBy` named; the
owner tree count is recorded and every release outside the newest 5 is held by a live process or was at the last
stage (stage prunes the rest), the owner `bin/` holds both signed fixed exes and seat
supervisors run `bin/hrc-pty`; a native scratch
reports `unmanaged` and leaves both trees unchanged; the dirty guard passes on a clean tree and names the files
on a dirty one. Install → stage → restart is operator-only and is proven on the operator's run.

Driven 2026-12-28 (T-17823 upkeep, live read-only + native scratch): CLI, owner link, fixed exe and daemon all
release-20261227050647312-72593, 90fd93c2 (= HEAD = origin/main): `~/praesidium/var/wrkq-artifacts/T-17823/{06-install-release,live}` (trees identical before
and after the scratch, 2 and 5 releases, 764 MB, nothing outside the newest 5; both fixed exes signed; 35 supervisors on
the owner's `bin/hrc-pty`; dirty guard rc 0 on a clean tree; `schema-state` `current`, schema 0148; the five aspContracts at
`0.1.1-dev.20261226105526`; fleet-status; alphawin's release over ssh). Not driven: install, stage, restart, backup
offload and every `deploy-*` and `check-alphawin` (needs operator); the dirty guard's refusal (no dirty source today).
