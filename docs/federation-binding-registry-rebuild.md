# Scope retirement, registry rebuild and cache refresh

The shared binding registry contains active `ScopeRef -> homeNodeId` rows only.
It is reconstructible from the union of active node-local `placement_ledger`
rows. A node-local `retired` row is a permanent fence on that node; it is not a
shared tombstone and must never be imported as an active registry binding.

The current native owner implements the registry in
`crates/hrc-native/src/server/placement/federation/registry_listener.rs`.
The offline native command `rusthrc federation rebuild-registry` shares the
owner's registry initializer and reads node stores through read-only schema
admission. It reconstructs active bindings only; it does not recover
`binding_retirement_audit` or birth designations. Preserve those separately from registry backups when recovery
requires their history or routing hints. An audit row is not an active binding
or a retirement fence.

This is a recovery procedure, not a relocation mechanism. Federation v1.3 has
no movement operation. If two node backups contain active rows for the same
scope with different homes, the rebuild refuses the conflict. An operator must
investigate it; selecting a winner would conceal split authority.

## Rebuild

1. Stop all registry writers and federation establishment on every node.
2. Take WAL-aware SQLite backups of every node store, including a node that is
   switched off: a scope homed on a store you leave out is missing from the
   rebuilt registry. The retired hrcdev is left out on purpose. Never copy a live
   `state.sqlite` without its WAL.
3. Build a new registry at a fresh path:

   ```bash
   rusthrc federation rebuild-registry \
     /tmp/binding-registry.rebuilt.sqlite \
     /tmp/svc-state.sqlite \
     /tmp/max3-state.sqlite \
     /tmp/alphawin-state.sqlite
   ```

4. Compare the emitted counts with the source inventory and inspect the staged
   rows:

   ```bash
   sqlite3 /tmp/binding-registry.rebuilt.sqlite \
     "SELECT scope_ref,home_node_id,created_at,updated_at FROM binding_registry ORDER BY scope_ref;"
   ```

5. Back up the current registry with `sqlite3 .backup`. With writers still
   stopped, atomically replace it with the verified staged database, restart
   the registry host, and read every active binding back through the registry
   API before re-enabling establishment.

The rebuild never overwrites its output path. Each source must be a current HRC
store accepted by this build; a refused ledger is named in the error. It never
migrates or writes a source. If a backup needs forward migrations, preserve the
original and explicitly migrate a separate working copy with `rusthrc store
migrate <copy>` before rebuilding. A conflict exits 1 with its scope; an existing
target or missing ledger exits 2. Success prints one JSON line with the target,
source ledger/row counts, inserted bindings and same-home duplicates. Retired
local rows remain in the node stores and continue to prevent that old home from
re-establishing the scope after the shared row is deleted.

## Retire a scope

A scope does not move between nodes. To let another node have it, retire it on
its present home:

```bash
hrc federation retire <scope> --reason <text>
```

Run it on the home node. It refuses anywhere else, and while any runtime of
that exact scope is live. It marks the scope `retired` in the node's own
ledger, archives its sessions with a `session.retired` event each, turns off
reuse of its conversation, and then releases the shared registry row.

Read `outcome` in the answer:

| `outcome` | Meaning | Do |
| --- | --- | --- |
| `retired`, `idempotent` | Done | Refresh the caches, below |
| `registry-unavailable` | The node has let go, but the registry still names it. Nobody can use the scope | Run the same command again |
| `conflict` | The registry already names another home | Nothing. Repeating it cannot change this |
| `live-runtime-present` | A runtime of the scope is live | End it, then run the command again |
| `refused` | This node is not the home | Run it on the home |

Retirement is permanent on that node. Once the registry row is gone, another
node can start the scope in the ordinary way. It starts fresh, without the old
sessions, generation or conversation. The registry keeps the last home in
`binding_retirement_audit` as a routing hint, which grants nothing.

## Refresh stale binding caches after retirement

Retirement fences the old home before deleting the shared row. Another node can
still hold the old home in one of two in-memory caches. Neither grants
authority: the retired home refuses the request.

- Seat operations and session `home` fields use a cache that expires after
  5 seconds (`session_home.rs`).
- Routed reads (sessions, runs, events, runtimes, handoffs) and fenced steers
  remember a foreign home until the daemon restarts or that node becomes the
  scope's home (`memo` in `federation/mod.rs`).

After an ordered retirement:

1. Confirm that the retirement `outcome` is `retired` or `idempotent`.
2. If a node still sends reads or fenced steers to the old home, have its daemon
   restarted ([restart doctrine](operations-runbook.md#restart-doctrine)). That
   is the only way to clear a remembered home. Neither cache is in SQLite.
3. Re-run `hrc target locate <scope> --json` from each node. The old home must
   report its durable local retirement fence and no summon authority; the
   registry must report unbound until a fresh establishment occurs elsewhere.
   This reads the registry directly, so it does not show what a node remembers.
4. Replay only deliveries that visibly failed because of the stale hint, using
   their owning subsystem's retry surface. Never rewrite their destination or
   suppress a dead letter.
5. If a fresh establishment is intended, issue a new ordinary establishment on
   the chosen node. It creates new continuity; it does not inherit the retired
   home's session, binding metadata, or history.
