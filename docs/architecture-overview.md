# HRC runtime architecture

HRC owns execution identity, runtime and broker attachment, and the durable
history of sessions and turns. Agent-spaces owns agent declaration,
provisioning and execution preparation. ACP owns the external gateway to
Discord and iOS. wrkq owns tasks, conversations and collaboration obligations.

## Execution boundary

Agent-spaces selects the execution release through aspd. HRC commits the
preparation and hosting intent before it starts a broker. A broker stays bound
to its prepared ASP release, so a new aspd release can prepare new work while
existing workers continue. HRC projects committed broker envelopes into its
ledger and session state. A broker's admission receipt does not prove a turn
completed.

The native owner, `rusthrc`, serves the Unix-socket HTTP API and enforces
placement and runtime authority. Its CLI release and daemon release are
selected independently. A daemon change reaches the running process through
owner deployment and authorized activation. Read the running source commit
as described in the [fleet deployment guide](fleet-deployment.md).

## Observation and ownership

Praesidium owns the unified read document, seat attachment discovery and
agent command declarations. HRC serves the owner operations and the durable
ledger behind that document. The document can be rebuilt from its owners
without transferring their write authority. Addressed mail is presented by
the Praesidium kernel's mail-delivery module. See the
[kernel inspection contract](operations-runbook.md#kernel-inspection-contract).

External participants retain host process authority when they register an
address with HRC. HRC manages the continuity and can observe or disconnect a
participant without claiming its process. See
[Join a seat from an external host](operations-runbook.md#join-a-seat-from-an-external-host).

## Between nodes

Each HRC node answers its configured peers on a separate, token-authenticated
listener, `peer_listener.rs`. A request for a seat runs on the seat's home
node, whichever node was asked.

The seat operations table is the list of what a node may do to a seat on
another one. It is `seat_ops.rs`, and like the other files named here it is in
`crates/hrc-native/src/server/placement/federation`. The daemon serves a route
only if the table has a row for it, and the row says one of these:

- **Travels:** the request runs on the seat's home. `sender.rs` sends it once
  and never retries. Ending a seat, clearing it, typing into it and reading its
  screen share the route `POST /v1/federation/seat-op`, in `seat_op.rs`.
- **Relayed:** `routing.rs` passes a read or a metadata write, keyed by scope,
  to the home and returns its answer.
- **Local:** it runs only on the seat's own node. The row gives the reason.
- **Not a seat operation:** it is about a node, the fleet or many seats.

To add a route, add its row. To let a new operation travel, add an `Op` to the
row and a case to `two_node_seat_ops.py`, which fails without one.

The caller of an operation is identified on the node where it was asked,
because only the daemon that issued a lifecycle credential can verify it. The
home then decides. From another node, only a Mable operator seat, the seat
itself, or a local process without a credential may end a seat, clear it or
drop its continuation.

These rules hold across all of it:

- There is no protocol version. A node learns what a peer serves from
  `capabilities` in its `GET /v1/federation/health` answer.
  `peer_upgrade_required` means that the peer does not serve the request,
  usually because it runs an older release.
- A peer answers for its own node and never forwards a request again. A read
  of all nodes asks each one.
- When a change was sent and its answer was lost, the error is
  `home_outcome_unknown`, or `steer_outcome_unknown` for a steer. Read the seat
  before you repeat the request.
- Finding a seat on a peer gives no right to act on it. Recheck its exact
  scope, lane and host before sending or writing.
- An unreadable binding registry never means that a scope has no home. The
  request refuses, and the caller retries.
- A new scope's home comes from the agent's exact `[placement.pins]`, then its
  `[placement.homes]`, then `var/agents/placement-defaults.toml`, which gives
  machine-named seats such as `alphawin` a home for every agent and project.
  ASPD merges the last two. A `--node` that names another node is refused. With
  none of these, `--node` decides, then the profile's `provisioning.node`. Every
  `:primary` seat starts on max3 whatever these say. Each node reads its own
  `var/agents` checkout, and deploys do not pull it.
- A scope does not move between nodes. [Retirement](federation-binding-registry-rebuild.md#retire-a-scope)
  is the only way to release one.

The request and answer types are in `packages/hrc-core/src`.

## Crate boundaries

`scripts/check-rust-crate-edges.py` holds the native boundaries, and `just verify`
runs it. The [development workflow](development-workflow.md)
explains how the Bun package checks enforce cross-repo dependency rules.
