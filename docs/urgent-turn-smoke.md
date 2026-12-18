# Broker admission door smoke

Validate the four explicit HRC submission classes against an installed release.
Admission class is selected by the endpoint or CLI flag, never by a policy field.

## Preconditions

1. Install the commit under test; `mable@hrc-runtime:primary` activates it.
2. Warm one real `claude-code-hrcpty` seat and one real `codex-app-server` seat.
3. Record each runtime and invocation id, then read that invocation's ledger;
   do not grade from a capture or an agent self-report.

The current owner and CLI are native Rust. Admission and turn disposition live
in `crates/hrc-native/src/server/turns/turns/`; CLI validation and transport live
in `crates/hrc-cli/src/turn/`. Follow
the [operations runbook](operations-runbook.md) for owner readback and restart
authority. Keep ledger reads scoped to the recorded invocation/runtime ids.

## CLI matrix

Steer = send now; queue = send after (T-08533). A steer joins the running turn,
or starts one when none is running. Steer is the default door of `hrc turn`.

| Command | Door | Expected disposition |
|---|---|---|
| `hrc turn <target> 'idle steer'` | steer | `executed{turnId}`: the steer starts its own turn |
| `hrc turn <target> 'mid-turn note'` while busy | steer | `absorbed{turnId}` into an open active turn; held while a guarded turn runs, then lands |
| `hrc turn <target> --wait final 'note'` | steer + wait | waits for `executed` or `absorbed{turnId}` and THAT turn's terminal |
| `hrc turn <target> --queue 'idle enqueue'` | enqueue | `executed{turnId}` and its own terminal |
| `hrc turn <target> --queue 'boundary enqueue'` while busy | enqueue | `queue.enqueued`, then `executed{turnId}` at the boundary |
| `hrc turn <target> --queue --wait final 'guarded work'` | enqueue + guarded | waits for this submission's `executed{turnId}` and that turn's terminal |
| `hrc turn <target> --preempt 'operator takeover'` | preempt | interrupted active terminal, then the preempting submission's own turn |

A steer is always sent as `submission.steer` and reports `effectiveDoor: steer`;
the broker lands it in every seat state (T-13701). Only an invoke into a seat
without the `exclusive` class is downgraded, reporting `requestedDoor: invoke`,
`effectiveDoor: enqueue` and `downgradeReason: invoke_exclusive_not_supported`.
Authority and other admission failures still return typed refusals.

`--steer` is accepted as a no-op alias of the default. `--ttl <duration>` is
accepted only with `--queue` or `--preempt`, and `--reply-to` only with
`--queue`. A target with no session row yet is born through the semantic
handoff, whose launch turn carries the body. A non-operator preempt must return
`authority-denied` and produce no `interrupt.*` record.

## Ledger proof

For a blocking enqueue, the invocation-scoped ledger must contain this ordered
subsequence with one stable submission id and one identified turn id:

```text
admission.requested(queue)
admission.admitted
queue.enqueued
submission.executed{turnId}
turn.completed{turnId}
```

Rejected, expired, and cancelled submissions end at their typed disposition and
do not wait for a message or reply row. The canonical final text comes from the
identified turn projection.

For a kicker presentation, send an addressed `prae room say` to an idle or busy
seat. The kernel's mail-delivery module steers every live seat (Lance,
2026-11-17). The ledger must show `admission.requested(steer)` with
`origin.envelopeId` followed by `submission.absorbed` (busy) or
`submission.executed` (idle, the steer started the turn). Two cases use another
door:

- A seat with no runtime is born through `invoke` when the mail asks for a turn
  (reply-required or notify). The landing is `submission.executed` in the new
  invocation. `claude-code-hrcpty` carries the body in the launch and records no
  `admission.requested`; `codex-app-server` records `admission.requested(queue)`
  without `origin.envelopeId`. An fyi to an existing session with no runtime is
  enqueued instead.
- Fresh-context mail from a hosted module, such as a scheduled run, is enqueued
  even to a live seat, because HRC first rotates the seat to a new context.

A steer refused with `authority-denied` fails the envelope as undeliverable;
any other steer refusal is logged as `wrkq.kicker.steer_refused_unexpected` and
steered again on the next wake. A single envelope rides its own submission; a
backlog digest carries several in one submission whose `origin.envelopeId` is
the first. The wrkq receipt is written on the landing and not on the admission,
and a `preempt` admission appears only for an authorized hold.

Run the timing-dependent set—busy enqueue, guarded wait, and preempt—twice on
the same source commit. Across every scenario require zero
`capture.warning` records.
