# 5. Placement and federation

Where a scope lives: the declared policy (agent profile `[placement]`), the established binding (local
ledger, then the svc registry) and the runtimes observed on this node; and the node's federation with its
peers. Native since 2026-10-26. Code: CLI `crates/hrc-cli/src/commands.rs` (`target locate|bindings`),
`crates/hrc-cli/src/local/doctor.rs` (renders only); daemon `server/projection/doctor.rs` (doctor rows, `GET
/v1/doctor`), `crates/hrc-native/src/server/placement/federation/`
(`locate.rs` for locate and the bindings scan, `projection.rs` for `--all-nodes`, `routing.rs`,
`peer_listener.rs`, `registry_listener.rs`, `retirement.rs`); config `crates/hrc-common/src/federation.rs`.
Docs:
`docs/architecture-overview.md` ("Between nodes"),
`docs/federation-binding-registry-rebuild.md` (retirement, rebuild, cache refresh).

## Sub-features

- `~/.bun/bin/hrc target locate <scope> [--json] [--fail-on-skew]`: three truths, `declared` (`source` none,
  task-default with `nodeId`, or an exact pin), `authority` (bound|unbound, `source` ledger|registry),
  `observed` (`scope: local-node-only`, `nodeId`, `runtimeCount`, runtimes), plus `ledger`, `registry`
  (`not-consulted` when the local ledger is authoritative) and `designation` (2026-11-02, T-12291). Exit 0
  even with skew; 2 on an unparsable scope (`'not a scope!!'`, 2026-11-02, T-12291); 1 with `--fail-on-skew`
  and skew (source-only, 2026-11-16: `crates/hrc-cli/src/commands.rs#execute`).
- `~/.bun/bin/hrc doctor` rows: `node-identity`, `federation-config`, one `federation-peer:<node>` per peer,
  `placement-skew` (bindings counted, disagreements), `placement-policy` (one warn per cause for live bindings,
  one `+` row counting dormant ones). Peer rows are back on native since a46bdc4f: the owner probes
  `/v1/status?includePeerHealth=true` (`.peerHealth[] {nodeId, state healthy|unreachable, checkedAt, answeredAt,
  latencyMs}`, also in `server status --json`, `[]` on a scratch) and logs one `federation.peer.probe` per peer
  per call. Live on 2026-11-09: node-identity `max3 (declared, federated, 2 peer(s))`, `+ federation-peer:svc`,
  `+ federation-peer:hrcdev`, 5450 bindings, `+ placement-policy (466 dormant …)` (T-12756); 6048 bindings and
  476 dormant on 2026-11-16; 6419 and 482 on 2026-11-23. Since T-14846 (2026-11-29) the Linux node `delta` is a
  third peer: `max3 (declared, federated, 3 peer(s))`, `+ federation-peer:svc|hrcdev|delta`, `peers [svc, hrcdev,
  delta]`, 9760 bindings, 482 dormant (2026-11-30, T-14885). delta runs its own release lineage under systemd
  (feature 6). Since 2026-12-13 (T-16419) the Windows 11 desktop `alphawin` is a fourth peer on the same port, 18490:
  `max3 (declared, federated, 4 peer(s))`, all five nodes `answered` on 2026-12-14. It may be switched off; then expect
  `~ federation-peer:alphawin (unreachable …)`, strict rc 1 and incomplete facets (source-only). With a target
  doctor adds `target-lookup`, `target-health`, `dm-capability`, `runtime`; an unparsable one is
  `x target-resolve`, rc 1. Peer runtimes and a second health view live in `~/.bun/bin/hrc runtime list --all-nodes
  --json` `.nodes[] | {nodeId, state, latencyMs, detail}`: max3, svc and hrcdev `answered` twice on 2026-11-09;
  max3, svc, hrcdev and delta `answered` on 2026-11-30.
  Each node entry also carries that node's full runtime list (85 MB of JSON on 2026-11-16, 193 MB on 2026-11-09,
  ~100 MB on 11-02): always project with `jq`. Peer rows now carry `.attach {transport, node, streams, modes}` on
  live hrcpty runtimes (svc 9, hrcdev 2 on 2026-11-16; svc 5, hrcdev 0, delta 0 on 2026-11-30; max3's local rows never, `crates/hrc-native/src/server/placement/federation/projection.rs#runtimes`; 2026-11-16).
- `~/.bun/bin/hrc session get <scope> --json` carries `.home {state local|foreign|unbound|unknown, nodeId}` (0e06acf9,
  5 s cache): `{state: local, nodeId: max3}` for this task's seat (2026-11-16). Participant attach/unpark on a
  foreign-homed scope refuses 409 `foreign_scope` (source-only: `crates/hrc-native/src/server/broker/participants/mod.rs#unpark`).
- `~/.bun/bin/hrc server status --json` `.node`: nodeId, nodeIdProvenance (declared|derived), mode, configPath,
  configExists, peerCount, peers.
- `~/.bun/bin/hrc target bindings [--json]`: the raw sweep behind doctor's skew/policy rows, keys `federationConfigured`,
  `gateMode`, `localNodeId`, `scan` (2026-11-02, T-12291); each `scan.unreadable[]` entry now has `live`
  (466 unreadable, 0 live on 2026-11-09; 482 on 2026-11-30; 505, 0 live on 2026-12-14), so the human `policy-unreadable:` count exceeds doctor's live warns. Single-flight, 20 s budget, a cut scan answers
  `scan.truncated {budgetMs, notAssessed, inFlightScopeRef}`, a slow one logs `federation.bindings.scan_slow`
  to `rusthrc-owner.log` (source-only, 2026-11-02: `crates/hrc-native/src/server/placement/federation/locate.rs#scan_bindings`; 13388 and 14323 ms at 08:35Z; 8092 and 5790 ms on 2026-11-09; no `scan_` line in the 2026-11-16 log, nor in the current and six rotated logs on 2026-11-23). The slow threshold
  is 5 s (`locate.rs#scan_bindings`), and at ~9760 bindings a healthy, untruncated scan crosses it: `scan_slow
  {scanned 9761, durMs 5296, budgetMs 20000}` on 2026-11-30, 5500 and 6221 ms at 10777 on 2026-12-07, 9931 ms at 11358
  on 2026-12-14 with load 14. A `scan_slow` line is routine; `scan_truncated` (20 s budget, `scan.truncated` set)
  means the host was too busy to finish (Gotchas, T-16537). Since 8e49d031 a store snapshot that fails to
  open yields zero rows, which doctor prints as "no placement bindings on this node", the single-node text
  (source-only, 2026-11-30: `locate.rs`; no read-only way to force it).
- Scope-homed reads are forwarded (T-10418): `/v1/events/tail` for `mable@hrc-runtime:minisvc` answered
  `x-hrc-home-node: svc`, this task's scope no header (2026-11-02, T-12291, `04-http-api`). The native session
  index asks every peer since 408331d9: live `GET /v1/sessions/facets` gave `byNodeId {alphawin 2, delta 1, hrcdev 217,
  max3 16996, svc 430}`, `complete: true` and a `peerStatus` per node; the scratch gave `{max3: 1}`, and
  `page?nodes=bogus` is 400 (2026-12-14, `drive.txt`). Each peer has 1.5 s, and a failed one is skipped for 30 s (db6e2226;
  source-only here, it needs a dead peer: `T-15236/isolated-installed.txt`). Scoped session lists go to the home
  node too (feature 4).
- `~/.bun/bin/hrc admin registrations gc` is gone (4c7c3653, T-11542): `/v1/registrations/gc` is 404 on native,
  `route.not_served` (2026-11-02, T-12291, `04-http-api`); the CLI was `unknown command`, rc 2 (2026-10-26).
- A directory holding `project-agents.toml` or `asp-targets.toml` marks a project (eb15f48c; HRC checks only that the
  file exists). A bare agent name takes its project from the nearest marker: `target locate clod --json` in a non-git
  directory read `agent:clod:project:<dir>:task:primary` with either file and `agent:clod` with neither (2026-12-14,
  `drive-marker.txt`). Markers don't change the "project root unknown" count, which comes from the wrkq registry.
- Not driven: `~/.bun/bin/hrc federation retire <scope> --reason <text>` (native CLI over `POST /v1/federation/retire`;
  since 922b2b85 it also archives the old home's sessions and writes one `session.retired` each) and the offline
  registry rebuild `rusthrc federation rebuild-registry <new.sqlite> <node-state.sqlite>...` (native since f3daa7bc;
  the Bun script is deleted). Both are operator steps on real state. Read-only: `federation retire <scope>` without
  `--reason` refuses "required option '--reason <text>' not specified", rc 2, before any request, and
  `rusthrc federation rebuild-registry --help` prints its usage, rc 0 (2026-11-16).

## How to get to it

Live, read-only: `~/.bun/bin/hrc target locate …`, `~/.bun/bin/hrc doctor`, `~/.bun/bin/hrc server status --json`, `~/.bun/bin/hrc target bindings`. A
native scratch is the control case: no `federation.json` in its state root, so single-node with no TCP
listener: `hv run <name> -- ~/.bun/bin/hrc …`. Its derived nodeId is `max3`, the same string as live; tell them apart by
`.node.nodeIdProvenance` and `.node.configExists`, never by nodeId.

## Driving it

```bash
~/.bun/bin/hrc target locate clod@hrc-runtime:<task>          # declared/authority/ledger/registry/designation/observed
~/.bun/bin/hrc target locate mable@hrc-runtime:minisvc --json | jq -c '{authority, observed: (.observed|{nodeId,runtimeCount})}'
~/.bun/bin/hrc target locate mable@hrc-runtime:minisvc --fail-on-skew >/dev/null; echo "rc=$?"
~/.bun/bin/hrc runtime capture mable@hrc-runtime:minisvc | tail -3   # read-only, runs on svc; one seat.op.forwarded in the owner log
~/.bun/bin/hrc doctor 2>&1 | grep -v '~ placement-policy'; ~/.bun/bin/hrc doctor 2>&1 | grep -c '~ placement-policy'
~/.bun/bin/hrc runtime list --all-nodes --json | jq -c '.nodes[]|{nodeId,state,latencyMs,detail}'   # peer health
~/.bun/bin/hrc target bindings --json | jq -c '{federationConfigured, gateMode, localNodeId, scan: (.scan|{scanned, skewed: (.skewed|length), unreadable: (.unreadable|length), truncated})}'
grep -F 'federation.bindings.scan_' ~/praesidium/var/logs/hrc-runtime/rusthrc-owner.log | tail -2 | cut -c1-300
lsof -nP -a -p "$(~/.bun/bin/hrc server status --json | jq -r .pid)" -iTCP -sTCP:LISTEN   # live: the :18490 peer listener
hv run <name> -- ~/.bun/bin/hrc doctor
hv run <name> -- ~/.bun/bin/hrc server status --json | jq -c .node
```

## Gotchas

- **A cut bindings scan is usually host load, and the scope it names is innocent.** The scan resolves one binding at a
  time in scope order and stops at 20 s; `policy for X was still resolving` is whichever scope was next. At load 50–65
  three scans of three were cut (9358, 7709 and 10204 of 11358 assessed, a different count each time, no single
  resolve over 80 ms); at load 14 the same scan finished in 9.9 s with no skew (2026-12-14, `drive-scan.txt`). A cut
  scan leaves late-alphabet scopes unassessed and the dormant count partial. Check `uptime`, rerun when it is quiet,
  and call it a fault only if it is cut then too (product gap T-16537).
- **A remote-homed scope reads `observed.runtimeCount: 0` here and that is correct.** `mable@…:minisvc` is
  bound to svc; `observed` is this node only. Peers' runtimes are on `~/.bun/bin/hrc runtime list --all-nodes`, not in
  `locate`. Don't read 0 as "not running".
- **A single-node scratch never binds.** Native scratch `t-12291`: node-identity `max3 (derived, single-node, 0
  peer(s))`, federation-config `(absent, single-node mode)`, placement-skew `no placement bindings on this
  node`, `.node.configExists: false` (2026-11-02, T-12291, `01-server-health`); no inet socket on its pid
  while live listens on `:18490` (`00-guard`). Prove binding on live.
- Your own task scope binds on first birth while the profile declares no home: `clod@hrc-runtime:T-12291`
  read declared none, authority max3 `source: ledger`, designation `max3 (default_home_node(sender), epoch 1)`,
  1 runtime observed (2026-11-02, T-12291; on 2026-12-14 the T-16515 seat read `designation: none`). That's not skew.
- **A birth from an unbound sender is designated to the sender's node (c5a809e9, T-13508).** `target locate` names
  the follow: this pass's task seat read `designation: max3 (default_home_node(sender), epoch 1)`, `follows
  agent:foundry:project:hrc-runtime:task:primary via EN-60183` (2026-11-23; via EN-66497 on 2026-11-30). Peers report runtimes over the
  peer-only `POST /v1/federation/observed-runtimes` (`admin metrics routes --since 7d --listener peer`: count 2,
  errors 0 on 2026-11-23; 23, 0 on 2026-11-30), and since 65d0d507 peers batch-read runtimes over peer `POST
  /v1/runtimes/read` (31927 calls, 0 errors in 7 days, 2026-11-30; feature 4). svc, which hosts the registry, logs `designate_birth.observed|unobserved`, and the
  enforcing gate maps `claude-hrcpty`, `codex-hrcpty`, `antigravity-hrcpty`, headless `antigravity` (7eed6488) and `muse-hrcpty` (T-17477) to adapters (T-13961); 0
  `federation.summon_gate.refusal` lines on max3 that day (source-only beyond those reads; 2 in the logs kept on
  2026-12-14, both for unregistered Foundry scratch projects).
- **The 466 unreadable placement policies are registry data, not a native regression**, and since a46bdc4f they
  are all dormant, so doctor shows one `+` row, no warns (2026-11-09). Causes on 2026-11-02: 461 "project root
  unknown" (`~/.local/bin/wrkq projects` lists `strategy` with `root: null`), 2 safoundry root not canonical, 2
  ENOENT on a retired worktree, 1 ambiguous worktree; on 2026-11-09 "project root unknown for 177 project(s), 4
  other". The fix is `~/.local/bin/wrkq set`.
- The peer probe in `runtime list --all-nodes` times out at 1500 ms (`crates/hrc-native/src/server/placement/federation/projection.rs#PEER_OBSERVE_TIMEOUT`; ~2.05 s observed): the first call on 2026-11-02 08:59Z gave svc and
  hrcdev `unreachable`, `"probe timed out"`, `latencyMs` 2052/2051 (still listing their cached runtimes), and the
  next two calls seconds later gave all three `answered` (226/176 ms), while a routed read to svc answered 200 in
  0.47 s (T-12291 `05-placement-federation/drive.txt`). Read one `unreachable` as a probe timeout until a rerun
  agrees.
- `/v1/federation/health` is served only on the peer listener, not the unix socket (source-only, 2026-11-02:
  `crates/hrc-native/src/server/placement/federation/peer_listener.rs#route_request`). `var/logs/hrc-runtime/hrc-server.log` is the Bun log, frozen 2026-10-26T15:37Z.
- A scope this node retired (`federation retire`) reads as retired here (2026-12-21,
  `T-17040/05-placement-federation/drive-retired.txt`): `target locate mable@hrc-runtime:alphawin --json` has
  `ledger.state retired` (home max3), authority `bound` to alphawin from the registry, notes `pin-honored` and
  `scope-retired`, and a `retirement {retiredNodeId, reason, retiredAt}` block; `GET /v1/targets/by-session-ref` for
  it is 404 `unknown_session` (ad3a5b9f, T-16419; was 500), while the live control scope answers 200. A start for a
  retired scope names its new home ("is permanently retired on <node> and now lives on <home>. Summon it there.",
  `gate.rs`, d38feaf2) and exact starts forward there; peers serve forwarded exact starts, roster-start stays
  `peer_upgrade_required` (T-11933). The "now lives on" refusal has not been hit on live (0 lines in the current owner
  log) and needs a second node to drive: source-only. Clear-context and auto-rotate refuse a retired scope (09b63946,
  source-only).
- Peer health now also advertises `exactStart`, `fencedSteer`, `seatImage` and `seatForward`, and the peer listener
  serves 43 routes (source count, 2026-12-26, with `GET /v1/transcript-turns` for one named seat's kept turns; `POST /v1/federation/steer`, `/v1/federation/seat-image`, and since T-17111
  `POST /v1/federation/seat-summon`, `POST /v1/federation/seat-door`, `GET /v1/sessions/revival`,
  `GET /v1/sessions/by-host/:hostSessionId`).
- Since T-17111 a seat starts and restarts on its home from any node. The kernel's `seat.summon` (plain, `fresh`,
  `continuation`) goes whole to the home's `seat-summon` when the seat is bound elsewhere or, unbound, declared
  elsewhere (pin, placement home, or the `:primary` rule: every `:primary` seat lives on max3, `gate.rs PRIMARY_HOME`).
  The seat-restart module doors (`/v1/seats/restart`, its reconcile, `/v1/seats/force-new-session`,
  `POST /v1/sessions/revival` with `recap` or `replace`) authorize the module at the origin and route by an optional `scopeRef` to the home's
  `seat-door`. Logs: `seat.summon.forwarded|received`, `seat.door.forwarded|received|refused`. Isolated proof:
  `~/praesidium/var/wrkq-artifacts/T-17111/e2e/seat_forward_e2e.py` (two private owners, one named max3).
- Since T-17513 every seat operation runs on the seat's home from any node, or has a reason not to. The list is
  `seat_ops.rs`, and the daemon serves a route only if it has a row there. End, clear, drop-continuation, both screen
  captures, literal input and an unfenced steer go to the home's `POST /v1/federation/seat-op`, and its health answer
  lists them as `capabilities.seatOps`. Seat handoffs and `GET /v1/runtimes` relay with an exact `scopeRef`. Logs:
  `seat.op.forwarded|received|refused|outcome_unknown`. Isolated proof, in `just verify`:
  `crates/hrc-native/e2e/two_node_seat_ops.py`. Read-only on live (2026-12-28, `T-17823/05-placement-federation/drive-new.txt`):
  `hrc runtime capture mable@hrc-runtime:minisvc` printed svc's screen and logged `seat.op.forwarded {op: capture,
  homeNodeId: svc}`, and `GET /v1/runtimes?scopeRef=<it>` answered with `x-hrc-home-node: svc`. From another node only a
  Mable operator seat, the seat itself or a local process with no credential may end, clear or drop a seat; a change
  whose answer was lost is `home_outcome_unknown` or `steer_outcome_unknown`: read the seat before repeating it
  (source-only).
- A participant's seat (Vega, Stella) is homed on the node its host runs on since 90fd93c2 (T-17597): registration claims
  it, and a pass at boot and every minute claims any live one that has none. Live `target locate
  agent:stella:project:voxelworld:task:primary-nova-2` read `authority bound, source ledger`, home max3 (2026-12-28).
- A scope that is not an agent's (`server:hrc`) is unbound without asking the registry since 0a9ed31a:
  `GET /v1/sessions/get?scopeRef=server:hrc` was a 404 `unknown_host_session` in 0.3 ms (2026-12-28).
- **hrcdev reads `unreachable` because its VM is off** (Lance, 2026-12-23), so `sessions/facets` says `complete: false`
  and `doctor --strict` exits 1 (2026-12-28). It is not a fault until that node is back. delta still answers, though the
  multi-node deploy recipes skip it (feature 6).
- Peer runtime rows carry `contextReading` (5a55d927, T-16967): `runtime list --all-nodes` on 2026-12-21 had it on 3 of
  20 svc rows and 4 of 38 alphawin rows, while local rows (here and in `runtime list`) never carry it (0 of 3725; read
  it with `runtime inspect`).

## Proven when

`target locate` shows your task scope bound in the ledger to max3 with a live runtime observed, a remote scope
bound to its home node with nothing observed here (its reads answering `x-hrc-home-node`), and
`--fail-on-skew` exits 0 where doctor's `placement-skew` reports no disagreement; `target bindings`
`scan.scanned` agrees with doctor's binding count when neither scan was cut (11851 = 11851 on 2026-12-21; births between the two reads can put them a few apart); doctor shows one `federation-peer:` row per peer; `runtime list
--all-nodes` shows every peer that is on `answered` on a rerun (hrcdev is off since 2026-12-23); the scratch shows derived, single-node, no bindings, no TCP listener.

Driven 2026-12-28 (T-17823 upkeep, live read-only + native scratch, both release-20261227050647312-72593, 90fd93c2):
`~/praesidium/var/wrkq-artifacts/T-17823/05-placement-federation` (`--fail-on-skew` rc 0 on minisvc; bindings 12673 =
doctor's, scans 10.4 and 15.2 s at load 6, uncut but nearing the 20 s budget, T-16537; svc, delta and alphawin
`answered`, hrcdev `unreachable`; the forwarded capture and relayed runtime read; a participant's home; the retired scope;
`contextReading` on 7 of 117 svc and 3 of 105 alphawin rows; scratch single-node, no TCP listener). Not driven:
`federation retire` and `rebuild-registry` writes (operator), the peer listener itself (43 routes by source count; needs a
peer bearer token), a forwarded start, steer, terminate or clear (they change a live seat).
