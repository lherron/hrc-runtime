/**
 * Shared HTTP wire request/response DTOs served by the HRC daemon (crates/hrc-native) and consumed by hrc-sdk.
 * Canonical source for R-3 deduplication (T-00990).
 */
import type {
  HrcBrokerInvocationEventRecord,
  HrcStatusResponse,
  HrcStatusSummaryResponse,
} from './contracts.js'
import type { BirthDesignationRecord } from './federation-contracts.js'

export type HealthResponse = {
  ok: true
}

export type StatusResponse = HrcStatusResponse
export type StatusSummaryResponse = HrcStatusSummaryResponse

export type HrcSubscriberAdmissionRoute = 'events' | 'broker-events'

export type HrcSubscriberReceiptMode = 'none' | 'consumer-ack-v1'

export type HrcSubscriberReceiptState =
  | 'not-requested'
  | 'awaiting-first-ack'
  | 'caught-up'
  | 'behind'

export type HrcSubscriberAdmissionEntry = {
  subscriberId: string
  /**
   * Injector delivery-consumer name (T-08608). Present only for admissions
   * declared through `POST /v1/server/subscribers`; stream admissions opened
   * anonymously by the NDJSON routes carry no name.
   */
  name?: string | undefined
  route: HrcSubscriberAdmissionRoute
  selector: Record<string, unknown>
  remoteInfo?: string | undefined
  openedAt: string
  lastEnqueuedSeq: number | null
  lastStreamAcceptedSeq: number | null
  enqueuedCount: number
  streamAcceptedCount: number
  pendingCount: number
  desiredSize: number | null
  pendingSince: string | null
  lastStreamAcceptedAt: string | null
  keepaliveOnlySince: string | null
  receiptMode: HrcSubscriberReceiptMode
  receiptState: HrcSubscriberReceiptState
  lastConsumerAcknowledgedSeq: number | null
  lastConsumerAcknowledgedAt: string | null
  consumerReceiptBehindSince: string | null
  consumerReceiptAckCount: number
  closedAt: string | null
}

/**
 * `POST /v1/server/subscribers` — declares a named delivery consumer for the
 * commit-ordinal follow route. Idempotent: re-declaring an open name returns
 * the existing admission.
 */
export type SubscriberDeclareRequest = {
  name: string
  route?: HrcSubscriberAdmissionRoute | undefined
  receiptMode?: HrcSubscriberReceiptMode | undefined
}

export type SubscriberDeclareResponse = {
  subscriberId: string
  name: string
  route: HrcSubscriberAdmissionRoute
  receiptMode: HrcSubscriberReceiptMode
  receiptToken?: string | undefined
}

export type HrcSubscriberAdmissionSnapshot = {
  active: HrcSubscriberAdmissionEntry[]
  recentlyClosed: HrcSubscriberAdmissionEntry[]
}

export type HrcSubscriberReceiptAckRequest = {
  subscriberId: string
  receiptToken: string
  seq: number
}

export type HrcSubscriberReceiptAckResponse = {
  ok: true
  subscriberId: string
  seq: number
  disposition: 'advanced' | 'duplicate' | 'stale'
  lastConsumerAcknowledgedSeq: number
  lastStreamAcceptedSeq: number
}

// -- Surface binding ----------------------------------------------------------

export type BindSurfaceRequest = {
  surfaceKind: string
  surfaceId: string
  /** Controlling terminal identity captured by an interactive Ghostty attach. */
  clientTty?: string | undefined
  runtimeId: string
  hostSessionId: string
  generation: number
  windowId?: string | undefined
  paneId?: string | undefined
}

export type UnbindSurfaceRequest = {
  surfaceKind: string
  surfaceId: string
  reason?: string | undefined
}

/** T-08566 — retained-evidence recovery outcome classes (SPEC §3.4.4). */
export type RetainedEvidenceOutcomeClass =
  | 'complete'
  | 'incomplete'
  | 'retryable'
  | 'unbound'
  | 'disposed'

export type RetainedEvidenceTrigger = 'terminal' | 'startup' | 'report' | 'gap' | 'operator'

/** Retained-evidence recovery options shared by automatic recovery. */
export type CaptureRecoverRequest = {
  runtimeId: string
  /** Required unless `dryRun`; recovery is a mutating operation. */
  yes?: boolean | undefined
  /** Report eligibility, capability and current outcome without spawning a reader. */
  dryRun?: boolean | undefined
}

export type CaptureRecoverResponse = {
  runtimeId: string
  invocationId?: string | undefined
  trigger: RetainedEvidenceTrigger
  dryRun?: boolean | undefined
  /** Whether a reader process was spawned by this call. */
  spawned: boolean
  outcome: string
  class?: RetainedEvidenceOutcomeClass | undefined
  complete: boolean
  /** Whether the ledger directory stays held after this call (SPEC §4.2). */
  held: boolean
  /** Automatic attempts counted against the retry budget. */
  attempts: number
  /** Whether this outcome was recorded in the audit table. */
  recorded: boolean
  projectedThroughSeq: number
  currentSeq?: number | undefined
  eligibility?: { eligible: boolean; reason?: string | undefined } | undefined
  capability?: { declared: boolean; releaseId?: string | undefined } | undefined
  detail: Record<string, unknown>
}

/**
 * Injector seat probe (T-08606). The socket form of the kicker's pre-dispatch
 * read: one call returns the live seat probe together with the frozen
 * invocation facts the injector persists as its write-ahead lower bound
 * (invocationId + currentBrokerSeq) and the frozen admission-class truth used
 * for door selection. Null marks "no fact" explicitly so the shape survives
 * JSON serialization (never `undefined` on the wire).
 */
export type InjectorAdmissionClass = 'steer' | 'queue' | 'exclusive' | 'preempt'

export type InjectorSeatProbeState =
  | { state: 'idle' }
  | { state: 'turn-active'; turnId: string; policy: 'open' | 'guarded' }
  | { state: 'turn-observed'; turnId: string }
  | { state: 'starting' | 'stopping' | 'terminal' }

export type InjectorSeatProbe = {
  invocationId: string
  seat: InjectorSeatProbeState
  brokerHeldDepth: number
}

/** `GET /v1/runtimes/{runtimeId}/seat` — wraps `HarnessBrokerController.seatProbe`. */
export type RuntimeSeatResponse = {
  runtimeId: string
  /** The runtime's active invocation, when one is bound. */
  invocationId: string | null
  /** The runtime row's generation (the seat's incarnation binding). */
  generation: number
  /**
   * Frozen admission classes from `broker_invocations.capabilitiesJson`
   * (`admission.classes`, frozen at invocation start). Null when the
   * invocation row is absent or carries no class list — "did not say" is not
   * a refusal and must not be read as one.
   */
  admissionClasses: InjectorAdmissionClass[] | null
  /** `brokerInvocationEvents.maxBrokerSeq(invocationId)`; null without an invocation. */
  currentBrokerSeq: number | null
  /** The live probe result; null when the probe failed (see `probeError`). */
  probe: InjectorSeatProbe | null
  /** The probe failure, when `probe` is null. */
  probeError: { code: string; message: string } | null
}

/**
 * `POST /v1/submissions/withdraw` — wraps `HarnessBrokerController.withdraw`.
 * Exactly one of `submissionId` / `envelopeId` names the held submission.
 */
export type WithdrawSubmissionRequest = {
  runtimeId: string
  submissionId?: string | undefined
  envelopeId?: string | undefined
  reason: string
}

export type WithdrawSubmissionResponse = {
  runtimeId: string
  outcome: 'withdrawn' | 'not_held' | 'unknown'
  /** Present only when `outcome` is `not_held`. */
  state?: 'accepted' | 'terminal' | undefined
}

/**
 * Injector placement + federation surface (T-08609). The socket form of the
 * kicker's wake-enumeration reads: per-tick live seats, locally homed active
 * placement bindings (cold-start catch-up), and unborn designations naming
 * this node (birth retry).
 */

/** `GET /v1/runtimes/live-refs` — one row per live runtime seat. */
export type LiveSeatRef = {
  scopeRef: string
  laneRef: string
  runtimeId: string
  hostSessionId: string
}

export type ListLiveSeatRefsResponse = {
  refs: LiveSeatRef[]
}

/**
 * `GET /v1/placement/bindings?home=self&state=active` — the locally homed
 * active bindings cold-start catch-up enumerates. Deliberately NOT the
 * `/v1/federation/bindings` skew-audit shape: this is the placement ledger's
 * own rows, not a cross-source audit.
 */
export type PlacementBindingView = {
  scopeRef: string
  homeNodeId: string
  state: string
}

export type ListPlacementBindingsResponse = {
  localNodeId: string
  bindings: PlacementBindingView[]
}

/**
 * `GET /v1/federation/designations?unborn=true` — wraps
 * `registry.listUnbornDesignations(nodeId)`. Full records pass through: the
 * injector maps them to session refs exactly as the in-process sweep does.
 */
export type ListUnbornDesignationsResponse = {
  localNodeId: string
  designations: BirthDesignationRecord[]
}

/**
 * Injector evidence surface (T-08607). The socket form of the kicker's
 * event-drive reads: recovery replans start with "what do I still need"
 * (head), landing/reconcile consult the five committed-evidence queries, and
 * the node-wide commit stream is followed by ordinal (no per-subscription
 * cursor).
 *
 * The retained fence rides every row read: `evidenceOrigin` is always on the
 * wire (`live` for committed rows, `retained` for offline-projected rows),
 * and retained rows are refused unless the caller passes
 * `includeRetained: true`. The high-water in `EventsHeadResponse` is
 * positional and unfenced — it names a commit position, not evidence.
 */

/** `GET /v1/events/head` — highest commit position in both event tables. */
export type EventsHeadResponse = {
  /** `MAX(hrc_seq)` over hrc_events. */
  hrcSeq: number
  /**
   * `MAX(id)` over broker_invocation_events. `id` is
   * `INTEGER PRIMARY KEY AUTOINCREMENT` — the commit ordinal (V5 decision:
   * keep it; AUTOINCREMENT ids are never reused, so retention pruning the old
   * end cannot alias a follow cursor).
   */
  brokerCommit: number
}

export type BrokerEventsQueryOp =
  | {
      op: 'unique-submission-after'
      runtimeId: string
      envelopeId: string
      /** Omit to search every invocation of the runtime. */
      invocationId?: string | undefined
      /** Only together with invocationId. */
      afterSeq?: number | undefined
      /** RFC 3339; admissions requested strictly after it. */
      afterTime?: string | undefined
    }
  | {
      op: 'disposition'
      runtimeId: string
      /** Accepts the HRC receipt ID returned by an admission-only steer. */
      submissionId: string
    }

export type BrokerEventsQueryResult =
  | { op: 'unique-submission-after'; submissionId: string; matches: 1 }
  /** More than one admission carried the envelope; null means none did. */
  | { op: 'unique-submission-ambiguous'; matches: number }
  | {
      op: 'disposition'
      type: string
      turnId?: string | undefined
      reason?: string | undefined
      /** HRC observation when there is no matching broker terminal evidence. */
      authoredBy?: 'hrc' | undefined
    }

/**
 * `GET /v1/broker-events/query` — one of the two committed-evidence
 * queries. `result` is null when the ledger holds no matching row; the
 * retained fence applies inside the query (a retained-only match reads as
 * absent without `includeRetained: true`).
 */
export type BrokerEventsQueryResponse = {
  result: BrokerEventsQueryResult | null
}

/**
 * One committed broker event on the follow wire: the full record plus the
 * commit ordinal and an always-explicit evidence origin.
 */
export type BrokerEventWireRecord = Omit<
  HrcBrokerInvocationEventRecord,
  'id' | 'evidenceOrigin'
> & {
  commitOrdinal: number
  evidenceOrigin: 'live' | 'retained'
}

/** `POST /v1/broker-events/follow` — bounded commit-ordered page. */
export type BrokerEventsFollowRequest = {
  /**
   * Commit ordinal to resume from, newer-or-equal: rows with
   * `commitOrdinal >= afterCommit` stream back, so a retried follow
   * re-observes the boundary row instead of skipping it.
   */
  afterCommit: number
  limit?: number | undefined
  includeRetained?: boolean | undefined
}

export type BrokerEventsFollowResponse = {
  events: BrokerEventWireRecord[]
  /**
   * Resume cursor: the highest commit ordinal returned, or `afterCommit` when
   * the page is empty (never rewinds).
   */
  nextCommit: number
}
