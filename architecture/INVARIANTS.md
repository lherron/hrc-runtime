# HRC invariants

Rules that still bind and that code, types, tests and the guides do not show. One line each, 25 lines at most.
How to work in this repository is in [AGENTS.md](../AGENTS.md).

- `hrc.sock` has no authentication but its 0600 mode. A lifecycle credential is proof because HRC issued it. `x-hrc-principal-ref`, `origin` and `onBehalfOf` are only what a caller says about itself.
- The retire, seat-restart, force-new-session, recap-revival and replace-revival doors each serve one kernel module, which owns the policy. HRC checks safety and acts, and has no idle-seat sweep of its own.
- The seat operations table, `seat_ops.rs`, defines what every peer may do to a seat, and a new row gives it to all of them. Peer routes are served only by the peer listener, and federation listeners bind only to tailnet addresses. A peer may read one named seat's kept turns; transcript search and loading turns stay local. A forwarded request never travels a second hop.
- Retirement fences the old home's ledger before it releases the binding, and no door seats that scope there again.
- When the registry, a ledger or wrkq cannot be read, a birth is refused and a read says it is incomplete. Never fall back to this node, and never report empty.
- Never start an HRC runtime on an address a participant holds. Never signal, stop or send lifecycle calls to a participant's process: HRC only drops its own connection.
- Claiming an existing scope drops its old conversation, so a new owner never sees the last one's. One request key makes one seat.
- Keystrokes from a read-only or screen stream never reach the terminal.
- A seat gets the path of the wrkqd token file, never the token. Token and credential files are 0600, and status never shows a token.
- Only positive evidence proves a seat or broker dead, such as its recorded process being gone. A timeout or silence never does, and HRC kills only a process it has identified.
- A submission without an answer may have landed. Never resend it under a new key, and free its key only on proof that it was not written.
- Launch only from the stored preparation, with the worker inside the release it names. Never recompile or fall back to another release.
- Acknowledge broker events only up to the committed projection cursor, because the broker may delete what is acknowledged. Evidence from a dead broker or a replaced attempt is history: it never changes runtime status, the active run or the continuation.
- Only the mark-gated prune and its orphan sweep delete runtimes, runs, invocations or ledger events, and only what the lake's mark proves it holds. Held evidence stays until someone releases it with a reason.
- Never change a ledger row's time, lower a sequence or re-mint the ledger incarnation, because the prune mark relies on all three. `/v1/events/page` returns every row up to `scannedThrough`, because the Praesidium kernel never reads back.
- A transcript turn whose broker events are gone, or that was recovered or loaded, is HRC's only copy. Never rebuild, overwrite or delete it. Only the prune may, for a turn of 65,536 characters or more.
- Sessions, messages, collective history, mail rows and seat annotations are never deleted by age. The one exception is the stop-refusal counters of terminated runtimes, after 14 days.
- Clearing, dropping or ending a conversation keeps its continuation key and only turns off automatic reuse.
- Never edit or reorder a shipped migration: add a step. Name the columns in SQL on `runs` and `broker_invocation_events`, because their order differs between nodes.
- HRC picks no default harness, model, provider or effort: agent-spaces does, and HRC passes on only what the caller named or what a resumed conversation ran with. HRC never drives Ghostty windows: hrc-viewer does.
