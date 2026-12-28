# HRC runtime feature map

One file per feature. Each has the same sections: Sub-features, How to get to it, Driving it, Gotchas and
Proven when. The last lines of each file name the drive that last proved it and where its evidence is.

| # | Feature | File | Drive on |
| --- | --- | --- | --- |
| 1 | Server health (`server status`, `doctor` (rows built at `/v1/doctor`, peer rows), `info`, `server subscribers`, `server tmux status`, release block, the harness guard (Bun only; `rusthrc server serve` has none)) | [01-server-health.md](01-server-health.md) | live read-only; scratch |
| 2 | Runtime lifecycle (`start`, `show`, `ls`, `runtime list/inspect/status/capture/terminate`, `session list/resolve/get/meta get`, `session annotation list`, `peek`, `seat screen`, `send`, `summon`, `POST /v1/seats/summon`, `resume`, `restart`, `handoff create/list/get/acknowledge`, `seat work get/set`) | [02-runtime-lifecycle.md](02-runtime-lifecycle.md) | scratch |
| 3 | Turns and monitor (`turn`, `turn --attach`, `monitor show/watch/wait/events/transcript/stats/search/session-report`) | [03-turns-monitor.md](03-turns-monitor.md) | scratch; live read-only |
| 4 | HTTP API on the daemon socket (`/v1/health`, `/v1/events/tail` paging, selectors and refusals, `/v1/events/head`, `/v1/events/page`, `/v1/streams/open` refusals, retired routes, seat images, kept-turn and recovered-prompt doors, `/v1/broker-releases`) | [04-http-api.md](04-http-api.md) | scratch |
| 5 | Placement and federation (`target locate`, `target bindings`, doctor's node/federation/placement rows) | [05-placement-federation.md](05-placement-federation.md) | live read-only; scratch |
| 6 | Install and release (atomic release, manifest, `runningEqualsInstalled`, the owner tree and staging, release pruning and held releases, the dirty guard) | [06-install-release.md](06-install-release.md) | live read-only; install needs operator |
| 7 | Maintenance (`admin runs`, `admin metrics`, `admin status`, `runtime diagnostics`, `runtime sweep/prune/prune-window` dry-runs, `capture status`, `broker-verify candidates`, `worktrees audit`, `admin participants release` refusals, `admin load-turns`, `admin recover-prompts`, native nightly retention) | [07-maintenance.md](07-maintenance.md) | scratch; live read-only |
| 8 | Attach (`~/.bun/bin/hrc attach` in a real TTY through ghostmux to an `hrc-pty` seat, detach, the attach descriptor, `hrc-pty attach --seat`) | [08-attach.md](08-attach.md) | scratch |

Since 2026-10-26 the installed CLI and the live daemon are native (`rusthrc`); `hv scratch up` starts the
native daemon from a release copy, and every file grades that. "Bun only" marks behavior of the Bun daemon
and CLI deleted in T-13157: history, not drivable.

Not mapped here: the viewer (it ships from ACP now) and mail delivery (the praesidium kernel's
mail-delivery module). `~/.bun/bin/hrc federation retire`, `~/.bun/bin/hrc server restart|stop` and `just install|publish|deploy-*`
are named in their features but are operator steps, never driven by this skill.
Also not mapped, from the live surface on 2026-10-05 (T-10350), rechecked 2026-10-26 (T-11864), 2026-11-02
(T-12291, native CLI), 2026-11-09 (T-12756), 2026-11-16 (T-13633), 2026-11-23 (T-14430), 2026-11-30 (T-14885; no change either
time) and 2026-12-07 (T-15929; one new verb, `admin participants release`, mapped in
feature 7) and 2026-12-14 (T-16515; no change; per-verb flags had moved on 12-07, e.g. `runtime terminate --force`) and
2026-12-21 (T-17040: `admin events` gone, T-16819; new `admin recover-prompts`, T-16741, mapped in feature 7 beside
`admin load-turns`; `runtime sweep|prune` help now says each deletes nothing) and 2026-12-28 (T-17823; no change); `index/` in those tasks' artifacts; gone
since T-12756: `hrc index status|rebuild`, `hrc admin runtime`, `hrc capture release|recover`, `hrc runtime send`, all
`unknown command`; new: `seat screen`, `runtime prune-window`, now mapped in features 2 and 7):

- Continuity writes `session rotate`, `session meta set|clear`, `session retitle` (deprecated alias of meta),
  `session annotation put|delete|act` (feature 2 drives `list` only),
  `session drop-continuation`, and run plumbing `runtime interrupt`: feature 2 names them;
  terminate and resume prove the continuation path, and nothing in this skill yet needs them driven.
- `admin surface bind`: low-level surface plumbing that ACP and the viewer drive; prove it from
  those consumers. (`admin bridge …` and `admin registrations gc` are gone since 4c7c3653, T-11542: `unknown
  command`, and their routes answer 404; 2026-10-26, T-11864.)
- `~/.bun/bin/hrc restartme`: restarts the calling seat, so it is never driven from a scratch here. The seat-handoff
  and seat-work routes behind it (`/v1/seat-handoffs…`, GET/PUT `/v1/sessions/work`, schema 0130) are driven
  through `hrc handoff …` and `hrc seat work …` in feature 2 (listed in top-level `--help` on 2026-11-09; absent from T-12291's capture).
- `hrc-pty` itself (each release's `bin/hrc-pty`): the native seat supervisor. Features 2 and 8 drive it through
  `hrc`; its own `ops` socket verbs (status, shutdown) are not driven (never send `shutdown`).
- `hrc-owner.sh stage|boot-check|refresh-plist`, `just refresh-owner-exe`: owner
  operator steps (feature 6), never driven.

## Keeping the map honest

- Change a feature, change its file in the same commit. A file with no drive behind it is a draft: say so at
  its end.
- When a drive turns up something the file doesn't say, add it to Gotchas with the date and the evidence
  path. When a Gotcha stops being true, delete it, or say which commit ended it.
- Re-drive a feature after any change to its code. Put the evidence under your task's `artifact_dir` in
  [SKILL.md](../SKILL.md)'s layout and update the file's last lines.
- `docs/` (cli-reference, atomic-install, isolated-daemon-smoke-recipe) and `architecture/INVARIANTS.md`
  say what was specified. These files say what the installed build does and how to watch it do it.
