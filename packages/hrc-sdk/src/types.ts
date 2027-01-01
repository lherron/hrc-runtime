import type { HrcInputPresentationVersion } from 'hrc-core'
import type {
  HrcEventCategory,
  HrcMessageFilter,
  HrcRuntimeSnapshot,
  HrcSessionRecord,
  OperatorAttachDescriptor,
} from 'hrc-core'
import type {
  CaptureStateView,
  InvocationCaptureReleaseRequest,
  InvocationCaptureReleaseResponse,
} from 'spaces-harness-broker-protocol'

export type BrokerCaptureStatusResponse = {
  runtimeId: string
  capture?: CaptureStateView | undefined
}

export type BrokerCaptureReleaseRequest = Omit<InvocationCaptureReleaseRequest, 'invocationId'> & {
  runtimeId: string
  operatorPrincipal: string
}

export type BrokerCaptureReleaseResponse = InvocationCaptureReleaseResponse

export type TranscriptTerminalStatus = 'completed' | 'failed' | 'interrupted'

export type TranscriptSearchHit = {
  turnRowid: number
  invocationId: string
  runtimeId: string
  agent?: string | undefined
  project?: string | undefined
  task?: string | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  generation?: number | undefined
  scopeGenerationCount: number
  seqFrom: number
  seqTo: number
  startedAt: string
  completedAt: string
  terminalStatus: TranscriptTerminalStatus
  messageCount: number
  truncated: boolean
  userText: string
  finalText: string
  midText: string
  /** HRC kept this turn but no longer holds its events; the transcript is in the lake. */
  eventsGone?: true | undefined
  /** With `eventsGone`: the node that held this invocation, for the lake lookup. */
  nodeId?: string | undefined
  score: number
  snippet: string
}

export type TranscriptIndexStats = {
  turnsIndexed: number
  lastEventId: number
  ledgerMaxEventId: number
  lagEvents: number
  invocationsReindexed: number
}

export type TranscriptSearchRequest = {
  query: string
  agent?: string | undefined
  project?: string | undefined
  task?: string | undefined
  scopeRef?: string | undefined
  runtimeId?: string | undefined
  invocationId?: string | undefined
  since?: string | undefined
  until?: string | undefined
  limit?: number | undefined
  candidateLimit?: number | undefined
}

export type TranscriptSearchResponse = {
  mode: 'discovery' | 'within_runtime'
  hits: TranscriptSearchHit[]
  index: TranscriptIndexStats
}

export type SessionRevivalFence = {
  hostSessionId: string
  expectedGeneration: number
}

export type SessionRevivalRequestSelector = SessionRevivalFence & { requestId: string }

export type SessionRevivalIdentity = {
  scopeRef: string
  laneRef: string
  sessionRef: string
  hostSessionId: string
  generation: number
  nodeId: string
  runtimeId?: string
}

export type SessionRevivalEligibility = {
  state: 'reaped' | 'stale' | 'unavailable'
  canContinue: boolean
  canRecap: boolean
  currentSession?: SessionRevivalIdentity
  transcriptRuntimeId?: string
  reason?: string
  continueReason?: string
  recapReason?: string
}

export type SessionRevivalRequest = SessionRevivalRequestSelector &
  (
    | { mode: 'continue'; retryStart?: true }
    | { mode: 'recap'; retryStart: true }
    | {
        mode: 'recap'
        retryStart?: never
        transcriptRuntimeId: string
        firstTurn: string
        onBehalfOf: string | Record<string, unknown>
      }
  )

export type SessionRevivalReceipt = {
  requestId: string
  mode: SessionRevivalRequest['mode']
  outcome: 'started' | 'start_retry' | 'unknown' | 'refused'
  session?: SessionRevivalIdentity
  currentSession?: SessionRevivalIdentity
  firstTurn?:
    | { delivered: true; via?: string; runId?: string; submissionId?: string; runtimeId?: string }
    | { delivered: false; reason: string }
  code?: string
  message?: string
}

// Re-export shared wire DTOs from hrc-core (R-3 deduplication)
export type {
  AttachRuntimeRequest,
  AttachRuntimeResponse,
  BindSurfaceRequest,
  BrokerInspectRequest,
  BrokerForensicsResponse,
  BrokerInspectResponse,
  CaptureResponse,
  ClearContextRequest,
  ClearContextResponse,
  RestartSessionRequest,
  RestartSessionResponse,
  DispatchTurnRequest,
  DispatchTurnResponse,
  ExecutionFormatSelector,
  EnqueueSubmissionRequest,
  GetInputResponse,
  GetFirstTurnDiagnosticsResponse,
  HrcFirstTurnDiagnosticsTrip,
  HrcFirstTurnMissingBundle,
  ListFirstTurnDiagnosticsResponse,
  HrcPresentationRuntimeRow,
  HrcPresentationTmuxTarget,
  HrcRuntimePresentationRecord,
  ListPresentationRuntimesResponse,
  HrcActiveRunContributionRequest,
  HrcActiveRunContributionResponse,
  DropContinuationRequest,
  DropContinuationResponse,
  EnsureRuntimeRequest,
  EnsureRuntimeResponse,
  HealthResponse,
  HrcSubscriberAdmissionSnapshot,
  HrcSubscriberReceiptAckRequest,
  HrcSubscriberReceiptAckResponse,
  HrcTurnAdmissionCloseRequest,
  HrcTurnAdmissionState,
  HrcSteerResponse,
  HrcSubmissionResponse,
  PreemptAdmissionResponse,
  InjectorAdmissionClass,
  InjectorSeatProbe,
  InjectorSeatProbeState,
  RuntimeSeatResponse,
  WithdrawSubmissionRequest,
  WithdrawSubmissionResponse,
  WatchInputEvent,
  LiveSeatRef,
  ListLiveSeatRefsResponse,
  PlacementBindingView,
  ListPlacementBindingsResponse,
  ListUnbornDesignationsResponse,
  BrokerEventWireRecord,
  BrokerEventsFollowRequest,
  BrokerEventsFollowResponse,
  BrokerEventsQueryOp,
  BrokerEventsQueryResponse,
  BrokerEventsQueryResult,
  EventsHeadResponse,
  SubscriberDeclareRequest,
  SubscriberDeclareResponse,
  PrepareAttachedRunRequest,
  PrepareAttachedRunResponse,
  ResolveSessionRequest,
  ResolveSessionResponse,
  ReconcileActiveRunsRequest,
  ReconcileActiveRunsResponse,
  RecoverUnstartedRunRequest,
  RecoverUnstartedRunResponse,
  ResumeAttachedRunRequest,
  ResumeAttachedRunResponse,
  ResumeContinuationRequest,
  ResumeContinuationResponse,
  RestartStyle,
  StartRuntimeRequest,
  StartRuntimeResponse,
  SummonSeatRequest,
  SummonSeatResponse,
  InspectRuntimeRequest,
  InspectRuntimeResponse,
  KillBrokerTmuxLeasesResponse,
  LaunchCommandScopedRunBinding,
  LaunchCommandScopedRunRequest,
  LaunchCommandScopedRunResponse,
  OpenBrokerSessionRequest,
  OpenBrokerSessionResponse,
  InvokeSubmissionRequest,
  PreemptSubmissionRequest,
  PruneRuntimesRequest,
  PruneRuntimesResponse,
  RuntimeActionResponse,
  StatusResponse,
  StatusSummaryResponse,
  SteerSubmissionRequest,
  SweepZombieRunsRequest,
  SweepZombieRunsResponse,
  SweepRuntimesRequest,
  SweepRuntimesResponse,
  TerminateRuntimeRequest,
  TerminateRuntimeResponse,
  UnbindSurfaceRequest,
} from 'hrc-core'

// -- SDK-only types (not part of the daemon wire) ----------------------------

export type SessionFilter = {
  scopeRef?: string | undefined
  laneRef?: string | undefined
  /**
   * T-07575 — opt an unscoped read out of the bounded default projection and
   * take the whole store. A read that passes `scopeRef` is already unbounded
   * for that scope, so this is only meaningful without one. Resolution paths
   * (selector resolution, resume) pass it; display paths must not.
   */
  all?: boolean | undefined
  /** Highest generation per seat among the selected rows. Narrows scoped reads too. */
  latestGeneration?: boolean | undefined
  /** ISO-8601 lower bound on `updatedAt`; overrides the default window. */
  updatedSince?: string | undefined
  /** Persisted `sessions.status`. Narrows the result; never widens it. */
  status?: 'active' | 'archived' | undefined
  /** Maximum rows to return. Narrows the result; never widens it. */
  limit?: number | undefined
}

/**
 * T-07575 — a session read plus how much the server's bounded default
 * projection withheld. Both counts are absent when the server predates the
 * headers.
 */
export type SessionProjectionResult = {
  sessions: HrcSessionRecord[]
  total?: number | undefined
  withheld?: number | undefined
}

/**
 * Event category filter (T-12422): one category or a list. Sent as a comma list;
 * the server keeps rows whose category is in the set.
 */
export type HrcEventCategoryFilter = HrcEventCategory | readonly HrcEventCategory[]
/**
 * Event kind filter (T-12422): one exact kind or a list. When both `category`
 * and `eventKind` are given, a row passes if it matches either.
 */
export type HrcEventKindFilter = string | readonly string[]

export type WatchOptions = {
  fromSeq?: number | undefined
  follow?: boolean | undefined
  hostSessionId?: string | undefined
  generation?: number | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  runtimeId?: string | undefined
  runId?: string | undefined
  category?: HrcEventCategoryFilter | undefined
  eventKind?: HrcEventKindFilter | undefined
  sourceRef?: string | undefined
  signal?: AbortSignal | undefined
}

export type HrcEventTailOptions = {
  inputPresentation?: HrcInputPresentationVersion | undefined
  limit: number
  /**
   * Exclusive-before history cursor (T-07719). Omit for the newest page; pass
   * the oldest `hrcSeq` already loaded to fetch the bounded page before it.
   * Requires {@link HrcEventTailOptions.ledgerIncarnationId}.
   */
  beforeHrcSeq?: number | undefined
  /**
   * Ledger incarnation the reverse cursor was minted against, taken from the
   * first page's response. A replaced ledger fails with `cursor_invalid`.
   */
  ledgerIncarnationId?: string | undefined
  hostSessionId?: string | undefined
  generation?: number | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  runtimeId?: string | undefined
  runId?: string | undefined
  category?: HrcEventCategoryFilter | undefined
  eventKind?: HrcEventKindFilter | undefined
  sourceRef?: string | undefined
}

export type WatchBoundedEventsOptions = {
  inputPresentation?: HrcInputPresentationVersion | undefined
  ledgerIncarnationId: string
  afterSeq: number
  hostSessionId?: string | undefined
  generation?: number | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  runtimeId?: string | undefined
  runId?: string | undefined
  category?: HrcEventCategoryFilter | undefined
  eventKind?: HrcEventKindFilter | undefined
  sourceRef?: string | undefined
  signal?: AbortSignal | undefined
}

export type InvocationEventEnvelope = {
  invocationId: string
  seq: number
  time: string
  type: string
  payload: unknown
  turnId?: string | undefined
  inputId?: string | undefined
  itemId?: string | undefined
  correlation?: unknown
  driver?: unknown
  harnessGeneration?: number | undefined
  turnAttempt?: number | undefined
}

/** Exact durable input stream. Input ids never stand in for broker submission ids. */
export type WatchInputOptions = {
  inputId: string
  /** Inclusive lifecycle HRC sequence; this is never a broker cursor. */
  fromSeq?: number | undefined
  follow?: boolean | undefined
  signal?: AbortSignal | undefined
}

export type WatchBrokerEventsOptions = {
  invocationId: string
  runId?: string | undefined
  runtimeId: string
  generation: number
  afterSeq?: number | undefined
  follow?: boolean | undefined
  signal?: AbortSignal | undefined
}

export type BrokerForensicsOptions = {
  /** Exact persisted runtimeId or invocationId. Scope resolution stays in the CLI. */
  targetId?: string | undefined
  /** Exact imported-ledger attribution label. Does not require host authority rows. */
  sourceRef?: string | undefined
}

/**
 * Filter options for `HrcClient.listLatestEventBySession()`.
 *
 * Mirrors the daemon's indexed event query (crates/hrc-store). `fromSeq` / `follow` are
 * intentionally absent: this endpoint returns a single row per
 * (hostSessionId, generation) and is not a stream.
 */
export type LatestEventBySessionFilter = {
  sourceRef?: string | undefined
  hostSessionId?: string | undefined
  generation?: number | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  runtimeId?: string | undefined
  runId?: string | undefined
  category?: HrcEventCategoryFilter | undefined
  eventKind?: HrcEventKindFilter | undefined
}

export type SendInFlightInputRequest = {
  runtimeId: string
  runId: string
  prompt: string
  inputType?: string | undefined
}

export type SendInFlightInputResponse = {
  accepted: boolean
  runtimeId: string
  runId: string
  pendingTurns?: number | undefined
}

/** GET /v1/attach: the operator attach descriptor, tmux, hrcpty or hrc-stream. */
export type AttachDescriptor = OperatorAttachDescriptor

export type SurfaceListFilter = {
  runtimeId: string
}

export type RuntimeListFilter = {
  hostSessionId?: string | undefined
  transport?: 'tmux' | 'headless' | 'sdk' | undefined
  status?: string[] | undefined
  stale?: boolean | undefined
  olderThan?: string | undefined
  /** Every scope with this prefix, on this node only. */
  scope?: string | undefined
  /** One seat, by its exact scope. Its home node answers (T-17513). */
  scopeRef?: string | undefined
  agent?: string | undefined
  task?: string | undefined
  json?: boolean | undefined
  /** Include terminal/history rows. The server defaults to live runtimes. */
  all?: boolean | undefined
  /**
   * T-12417: rows omit `runtimeStateJson`, which the server then never reads.
   * Gate on status `capabilities.runtimeListOmitState`; older daemons ignore it.
   */
  omitState?: boolean | undefined
  /** Request one bounded page instead of transparently draining all pages. */
  limit?: number | undefined
  /** Opaque cursor returned by listRuntimesPage. */
  cursor?: string | undefined
}

export type RuntimeListPage = {
  runtimes: HrcRuntimeSnapshot[]
  nextCursor?: string | undefined
}

export type RunListFilter = {
  runId?: string | undefined
  hostSessionId?: string | undefined
  generation?: number | undefined
  runtimeId?: string | undefined
  scopeRef?: string | undefined
  laneRef?: string | undefined
  status?: string[] | undefined
  limit?: number | undefined
}

export type AdoptRuntimeRequest = {
  runtimeId: string
}

// -- hrcchat SDK types -------------------------------------------------------

// Re-export hrcchat wire DTOs from hrc-core
export type {
  EnsureTargetRequest,
  EnsureTargetResponse,
  ListTargetsRequest,
  GetTargetRequest,
  DeliverLiteralBySelectorRequest,
  DeliverLiteralBySelectorResponse,
  CaptureBySelectorRequest,
  CaptureBySelectorResponse,
  ListMessagesRequest,
  ListMessagesResponse,
  WatchMessagesRequest,
  WaitMessageRequest,
  WaitMessageResponse,
  SemanticDmRequest,
  SemanticTurnHandoffRequest,
  SemanticTurnHandoffResponse,
  HrcTargetView,
  HrcCollectiveHistoryObservation,
  HrcCollectiveMessageRecord,
  HrcMessageHistoryStatus,
  HrcMessageRecord,
  HrcMessageFilter,
} from 'hrc-core'

export type TargetListFilter = {
  projectId?: string | undefined
  lane?: string | undefined
  discover?: boolean | undefined
  includeDormant?: boolean | undefined
}

export type WatchMessagesOptions = {
  filter?: HrcMessageFilter | undefined
  follow?: boolean | undefined
  timeoutMs?: number | undefined
  signal?: AbortSignal | undefined
}

export type SessionEffectiveStatus = import('hrc-core').SessionEffectiveStatus
export type SessionExecutionMode = import('hrc-core').SessionExecutionMode
export type SessionTitleSource = import('hrc-core').SessionTitleSource
export type SessionTitleRecord = import('hrc-core').SessionTitleRecord
export type SessionPageFilters = import('hrc-core').SessionPageFilters
export type SessionPageRequest = import('hrc-core').SessionPageRequest
export type SessionFacetsRequest = import('hrc-core').SessionFacetsRequest
export type SessionCapabilities = import('hrc-core').SessionCapabilities
export type SessionPageItem = import('hrc-core').SessionPageItem
export type SessionPeerStatus = import('hrc-core').SessionPeerStatus
export type SessionPageResponse = import('hrc-core').SessionPageResponse
export type SessionFacetsResponse = import('hrc-core').SessionFacetsResponse
export type MemberContinuityItem = import('hrc-core').MemberContinuityItem
export type MemberContinuityPeerStatus = import('hrc-core').MemberContinuityPeerStatus
export type ReadMemberContinuitiesRequest = import('hrc-core').ReadMemberContinuitiesRequest
export type ReadMemberContinuitiesResponse = import('hrc-core').ReadMemberContinuitiesResponse
