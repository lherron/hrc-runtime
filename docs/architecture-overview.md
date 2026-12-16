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
completed. See the [prepared execution invariant](../architecture/records/invariants/hrc-runtime.aspd-prepared-execution-release.yaml).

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
participant without claiming its process. See the
[host participant contract](../architecture/contracts/host-participant-lifecycle.md).

## Between nodes

Each HRC node answers its configured peers on a separate, token-authenticated
listener. `ROUTE_KEYS` in
`crates/hrc-native/src/server/placement/federation/peer_listener.rs` is the
full list of what a peer can ask. These rules hold across all of it:

- There is no protocol version. A node learns what a peer serves from
  `capabilities` in its `GET /v1/federation/health` answer.
  `peer_upgrade_required` means that the peer does not serve the request,
  usually because it runs an older release.
- A peer answers a read for its own node and never forwards it. A read of all
  nodes asks each one.
- Finding a seat on a peer gives no right to act on it. Recheck its exact
  scope, lane and host before sending or writing.
- An unreadable binding registry never means that a scope has no home. The
  request refuses, and the caller retries.
- A scope does not move between nodes. [Ordered retirement](federation-registry-retirement.md)
  is the only way to release one.

The records hold the detail: [session reads and fenced steers](../architecture/records/invariants/hrc-runtime.federated-session-read.yaml),
[input and interrupt](../architecture/contracts/federated-input-interrupt.yaml),
[member continuity](../architecture/contracts/member-continuity-read.yaml) and
[seat streams](../architecture/contracts/seat-streams.yaml). The request and
answer types are in `packages/hrc-core/src`.

## Crate boundaries

The [crate dependency invariant](../architecture/records/invariants/hrc-runtime.rust-crate-edges.yaml)
records the native boundaries. The [development workflow](development-workflow.md)
explains how the Bun package checks enforce cross-repo dependency rules.
