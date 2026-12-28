export const HrcErrorCode = {
  MALFORMED_REQUEST: 'malformed_request',
  UNKNOWN_FIELD: 'unknown_field',
  /** T-08207: a selector arrived at a door whose format is permanently format1. */
  EXECUTION_FORMAT_UNSUPPORTED_DOOR: 'execution_format_unsupported_door',
  /** External-participant registration request failed its wire-contract validation. */
  MALFORMED_REGISTRATION: 'malformed',
  INVALID_SELECTOR: 'invalid_selector',
  INVALID_FENCE: 'invalid_fence',
  /** A lifecycle-event cursor names a ledger incarnation that is no longer authoritative. */
  CURSOR_INVALID: 'cursor_invalid',
  UNKNOWN_SESSION: 'unknown_session',
  UNKNOWN_HOST_SESSION: 'unknown_host_session',
  UNKNOWN_RUNTIME: 'unknown_runtime',
  /** T-08207: exact input reads use their own durable identity namespace. */
  UNKNOWN_INPUT: 'unknown_input',
  /** External-participant grant request named no operator-ratified registration class. */
  UNKNOWN_REGISTRATION_CLASS: 'unknown_class',
  UNKNOWN_SURFACE: 'unknown_surface', // Phase 4 forward declaration — surfaces are resolved in phase 4
  UNKNOWN_BRIDGE: 'unknown_bridge', // Phase 5 forward declaration — bridges are resolved in phase 5
  /** @deprecated Use STALE_CONTEXT instead. Alias retained for backward compatibility with existing server/SDK references. */
  CONFLICT: 'stale_context',
  STALE_CONTEXT: 'stale_context',
  RUNTIME_BUSY: 'runtime_busy',
  PROVISION_TOOLS_MISMATCH: 'provision_tools_mismatch',
  /** T-10850: the broker seat could not be observed, so idle cannot be established. */
  SEAT_UNOBSERVABLE: 'seat_unobservable',
  RUN_MISMATCH: 'run_mismatch',
  MISSING_RUNTIME_INTENT: 'missing_runtime_intent',
  PROVIDER_MISMATCH: 'provider_mismatch',
  INFLIGHT_UNSUPPORTED: 'inflight_unsupported',
  /** Legacy urgent-delivery outcomes retained for stored-record decoding. */
  /** The live broker process cannot execute the steer policy (old process, or an unsteerable driver). */
  URGENT_DELIVERY_UNSUPPORTED: 'urgent_delivery_unsupported',
  /** The active turn ended between the busy check and the steer; the sender retries deliberately. */
  URGENT_DELIVERY_RACE_LOST: 'urgent_delivery_race_lost',
  /** The steer RPC timed out or was interrupted; whether the harness applied it is genuinely unknown. */
  URGENT_DELIVERY_AMBIGUOUS: 'urgent_delivery_ambiguous',
  /** The destination peer cannot accept urgent delivery, so the origin refuses before send. */
  URGENT_DELIVERY_UNROUTABLE: 'urgent_delivery_unroutable',
  BROKER_DESCRIPTOR_ABSENT: 'broker_descriptor_absent',
  ASK_CLIENT_UNSUPPORTED: 'ask_client_unsupported',
  /** The daemon has durably closed new turn admission for a drained restart. */
  SERVER_DRAINING: 'server_draining',
  /**
   * T-09861: a server stop/restart request the daemon did not authorize. The
   * refusal changed no state: no drain, no admission close, no signal.
   */
  SERVER_LIFECYCLE_REFUSED: 'server_lifecycle_refused',
  /** T-09861: an authorized stop/restart refused because work is in flight (no --wait/--drain/--force). */
  SERVER_LIFECYCLE_IN_FLIGHT: 'server_lifecycle_in_flight',
  /**
   * T-09872: `hrc restartme` refused (no/invalid lifecycle credential, or no
   * turn-active turn to bind). `detail.refusal` names which. Nothing was armed.
   */
  SELF_RESTART_REFUSED: 'self_restart_refused',
  RUNTIME_UNAVAILABLE: 'runtime_unavailable',
  RUN_ZOMBIE_TIMEOUT: 'run_zombie_timeout',
  RUNTIME_TERMINATED_WITH_ACTIVE_RUN: 'runtime_terminated_with_active_run',
  RUNTIME_DEAD_WITH_ACTIVE_RUN: 'runtime_dead_with_active_run',
  RUNTIME_READY_WITH_ACTIVE_RUN: 'runtime_ready_with_active_run',
  RUNTIME_PROCESS_EXITED_WITH_ACTIVE_RUN: 'runtime_process_exited_with_active_run',
  RUNTIME_UNAVAILABLE_WITH_ACTIVE_RUN: 'runtime_unavailable_with_active_run',
  RUNTIME_BUSY_TIMEOUT_WITH_ACTIVE_RUN: 'runtime_busy_timeout_with_active_run',
  RUN_ABANDONED_BY_RUNTIME: 'run_abandoned_by_runtime',
  /** An accepted broker submission was withdrawn before any turn started. */
  RUN_ACCEPTED_NEVER_STARTED: 'accepted_run_never_started',
  INTERNAL_ERROR: 'internal_error',
  UNKNOWN_APP_SESSION: 'unknown_app_session',
  APP_SESSION_REMOVED: 'app_session_removed',
  SESSION_KIND_MISMATCH: 'session_kind_mismatch',
  UNSUPPORTED_CAPABILITY: 'unsupported_capability',
  /**
   * T-08564: an ASP declaration observation reported an invalid source that
   * prevents an effective declaration (targets, selected target, priming).
   */
  DECLARATION_INVALID: 'declaration_invalid',
  MISSING_SESSION_SPEC: 'missing_session_spec',
  /** A `--reply-to` anchor lives in a different conversation scope than the target. */
  REPLY_TO_SCOPE_MISMATCH: 'reply_to_scope_mismatch',
  /** `hrc resume` found no recorded continuation candidate to resume. */
  NO_RESUMABLE_CONTINUATION: 'no_resumable_continuation',
  /** `hrc resume` selected a prior whose runtime is still live — attach/terminate first. */
  RESUME_RUNTIME_LIVE: 'resume_runtime_live',
  RUNTIME_RETAINED_EVIDENCE_PROJECTED: 'runtime_retained_evidence_projected',
  /**
   * T-08553: a request declined the operator viewer (`presentation.operator:
   * 'none'`) for a scope whose live runtime already presents one (a `tmux-tui`
   * viewer or an interactive tmux surface). The live runtime is left untouched.
   */
  PRESENTATION_CONFLICT: 'presentation_conflict',
  /** T-08553: `presentation.operator: 'none'` on a route that has no separate viewer to decline. */
  PRESENTATION_OPERATOR_UNSUPPORTED: 'presentation_operator_unsupported',
  /**
   * Suffix-roster start (T-07118): every slot for the base scope is occupied by
   * a live session. Never destructive — the caller shows "too many open
   * sessions" rather than hijacking a live `:primary`.
   */
  SESSION_ROSTER_EXHAUSTED: 'session_roster_exhausted',
  /**
   * Suffix-roster retry (T-07118): the recorded claim's successor is no longer
   * the slot's active session (the original start died pre-runtime-row and a
   * newer press recycled the slot). The logical press failed; a fresh press
   * needs a fresh idempotency key. Never starts the archived predecessor.
   */
  ROSTER_CLAIM_SUPERSEDED: 'roster_claim_superseded',
  /**
   * Exact-scope start (T-07302): the one scope the caller named is occupied by
   * a live session or an in-flight start. `conflictPolicy: 'reject'` has no
   * reuse option and no next slot to walk, so this is the whole answer — and it
   * is returned with NO mutation of the occupying conversation.
   */
  SESSION_SCOPE_OCCUPIED: 'session_scope_occupied',
  SESSION_SCOPE_CONFIRMATION_REQUIRED: 'session_scope_confirmation_required',
  /**
   * T-17867: a claim-and-start request with `localOnly: true` resolved to a
   * home on another node. Refused before forwarding or claiming anything.
   */
  SCOPE_NOT_LOCAL: 'scope_not_local',
  /**
   * A durable idempotency key was replayed with a semantically different
   * request body (T-07118). Returned BEFORE any start path runs, so a
   * conflicting replay can never mutate the claimed session's persisted intent.
   */
  IDEMPOTENCY_KEY_CONFLICT: 'idempotency_key_conflict',
  /** Every live or established slot in an external-participant class is occupied. */
  REGISTRATION_INSTANCES_EXHAUSTED: 'instances_exhausted',
  /**
   * A prompt was dispatched to a runtime generation and the harness never
   * produced `turn.started` before the generation's durable deadline (T-07235).
   * Recorded once, durably, by the armed-row evaluation pass; every waiter
   * (`hrc start --wait`, the ACP pending-run path) reads that one fact rather
   * than timing out privately.
   */
  FIRST_TURN_MISSING: 'first_turn_missing',
  /**
   * T-07398 Wave 2b — the provisioning-directive vocabulary, re-validated at the
   * server dispatch boundary and at the summon gate. The sender validates the
   * same block, but a server that trusted that would leave the deny-list open to
   * any caller that hand-writes a request body.
   */
  /** `intent.provision` is not a flat table of top-level scalars (nested harness table, or a non-scalar value). */
  INVALID_PROVISION_SHAPE: 'invalid_provision_shape',
  /** A directive named a key that may only ever be set in the agent profile (`yolo`, `sandbox`). */
  DENIED_PROVISION_KEY: 'denied_provision_key',
  /** A directive's value is structurally well-formed but cannot be honoured (e.g. the deleted `node = "local"` sentinel). */
  INVALID_PROVISION_VALUE: 'invalid_provision_value',
  /**
   * A `node=` directive disagreed with a `[placement]` declaration (pin, or a
   * home — including a declared base's reserved family member). The directive
   * tier is strictly below the authority tier: it fills gaps, never moves a
   * declared scope.
   */
  PLACEMENT_DIRECTIVE_CONFLICT: 'placement_directive_conflict',
  /** A `node=` directive named a node this daemon's federation registry does not know. */
  UNKNOWN_NODE: 'unknown_node',
  /**
   * T-07944 — a cold-birth accepted run's owed prompt could not be submitted.
   *
   * A promptless cold boot accepts the run, then waits for the compiler priming
   * turn before submitting the caller's prompt. These two codes name what
   * happened in that window, so the waiting mail drive fails on a positive fact
   * instead of on 30 minutes of apparent silence:
   *   - LOST: the daemon restarted and the invocation that owed the prompt is
   *     gone, so the submit can never happen.
   *   - FAILED: the continuation itself errored (priming wait or submit).
   */
  COLD_INPUT_CONTINUATION_LOST: 'cold_input_continuation_lost',
  COLD_INPUT_CONTINUATION_FAILED: 'cold_input_continuation_failed',
  /**
   * T-10418 scope-home read routing. UNREACHABLE: the scope's foreign home is
   * absent from federation.json or did not answer before headers. PENDING: an
   * unbound scope whose local placement is retired (retirement gap). UNKNOWN:
   * the registry could not say where the scope lives. MALFORMED: the home's
   * page exceeded the relay byte ceiling. All are retryable; none is found:false.
   */
  SESSION_HOME_UNREACHABLE: 'session_home_unreachable',
  SESSION_HOME_PENDING: 'session_home_pending',
  SESSION_HOME_UNKNOWN: 'session_home_unknown',
  SESSION_HOME_MALFORMED: 'session_home_malformed',
  /** The seat's home node runs an HRC that does not serve this forwarded request (T-16601). */
  PEER_UPGRADE_REQUIRED: 'peer_upgrade_required',
  /**
   * T-16601 — a fenced steer reached the point where the seat's home may have
   * received it, and no valid answer came back. The text may have landed.
   * Repeat the same request under the same idempotencyKey to learn the outcome.
   * A steer without fences can answer it too (T-17513). Read the seat before
   * repeating that one.
   */
  STEER_OUTCOME_UNKNOWN: 'steer_outcome_unknown',
  /**
   * T-17513: an end, a clear, a dropped continuation or a literal input was sent
   * to the seat's home, and no valid answer came back. It may have been done.
   * Read the seat before repeating it.
   */
  HOME_OUTCOME_UNKNOWN: 'home_outcome_unknown',
} as const

export type HrcErrorCode = (typeof HrcErrorCode)[keyof typeof HrcErrorCode]

export type HrcHttpStatus = 400 | 403 | 404 | 409 | 422 | 500 | 502 | 503

export type HrcHttpError = {
  error: {
    code: HrcErrorCode
    message: string
    detail: Record<string, unknown>
  }
}

const HRC_ERROR_STATUS_BY_CODE: Record<HrcErrorCode, HrcHttpStatus> = {
  [HrcErrorCode.MALFORMED_REQUEST]: 400,
  [HrcErrorCode.UNKNOWN_FIELD]: 422,
  [HrcErrorCode.EXECUTION_FORMAT_UNSUPPORTED_DOOR]: 422,
  [HrcErrorCode.MALFORMED_REGISTRATION]: 400,
  [HrcErrorCode.INVALID_SELECTOR]: 400,
  [HrcErrorCode.INVALID_FENCE]: 400,
  [HrcErrorCode.CURSOR_INVALID]: 409,
  [HrcErrorCode.UNKNOWN_SESSION]: 404,
  [HrcErrorCode.UNKNOWN_HOST_SESSION]: 404,
  [HrcErrorCode.UNKNOWN_RUNTIME]: 404,
  [HrcErrorCode.UNKNOWN_INPUT]: 404,
  [HrcErrorCode.UNKNOWN_REGISTRATION_CLASS]: 404,
  [HrcErrorCode.UNKNOWN_SURFACE]: 404,
  [HrcErrorCode.UNKNOWN_BRIDGE]: 404,
  [HrcErrorCode.STALE_CONTEXT]: 409,
  [HrcErrorCode.RUNTIME_BUSY]: 409,
  [HrcErrorCode.PROVISION_TOOLS_MISMATCH]: 409,
  [HrcErrorCode.SEAT_UNOBSERVABLE]: 409,
  [HrcErrorCode.RUN_MISMATCH]: 409,
  [HrcErrorCode.MISSING_RUNTIME_INTENT]: 422,
  [HrcErrorCode.PROVIDER_MISMATCH]: 422,
  [HrcErrorCode.INFLIGHT_UNSUPPORTED]: 422,
  [HrcErrorCode.URGENT_DELIVERY_UNSUPPORTED]: 422,
  [HrcErrorCode.URGENT_DELIVERY_RACE_LOST]: 409,
  [HrcErrorCode.URGENT_DELIVERY_AMBIGUOUS]: 503,
  [HrcErrorCode.URGENT_DELIVERY_UNROUTABLE]: 409,
  [HrcErrorCode.BROKER_DESCRIPTOR_ABSENT]: 422,
  [HrcErrorCode.ASK_CLIENT_UNSUPPORTED]: 422,
  [HrcErrorCode.SERVER_DRAINING]: 503,
  [HrcErrorCode.SERVER_LIFECYCLE_REFUSED]: 403,
  [HrcErrorCode.SERVER_LIFECYCLE_IN_FLIGHT]: 409,
  [HrcErrorCode.SELF_RESTART_REFUSED]: 403,
  [HrcErrorCode.RUNTIME_UNAVAILABLE]: 503,
  [HrcErrorCode.RUN_ZOMBIE_TIMEOUT]: 500,
  [HrcErrorCode.RUNTIME_TERMINATED_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUNTIME_DEAD_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUNTIME_READY_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUNTIME_PROCESS_EXITED_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUNTIME_UNAVAILABLE_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUNTIME_BUSY_TIMEOUT_WITH_ACTIVE_RUN]: 500,
  [HrcErrorCode.RUN_ABANDONED_BY_RUNTIME]: 500,
  [HrcErrorCode.RUN_ACCEPTED_NEVER_STARTED]: 500,
  [HrcErrorCode.INTERNAL_ERROR]: 500,
  [HrcErrorCode.UNKNOWN_APP_SESSION]: 404,
  [HrcErrorCode.APP_SESSION_REMOVED]: 409,
  [HrcErrorCode.SESSION_KIND_MISMATCH]: 422,
  [HrcErrorCode.UNSUPPORTED_CAPABILITY]: 422,
  [HrcErrorCode.DECLARATION_INVALID]: 422,
  [HrcErrorCode.MISSING_SESSION_SPEC]: 422,
  [HrcErrorCode.REPLY_TO_SCOPE_MISMATCH]: 409,
  [HrcErrorCode.NO_RESUMABLE_CONTINUATION]: 422,
  [HrcErrorCode.RESUME_RUNTIME_LIVE]: 409,
  [HrcErrorCode.RUNTIME_RETAINED_EVIDENCE_PROJECTED]: 409,
  [HrcErrorCode.PRESENTATION_CONFLICT]: 409,
  [HrcErrorCode.PRESENTATION_OPERATOR_UNSUPPORTED]: 422,
  [HrcErrorCode.SESSION_ROSTER_EXHAUSTED]: 409,
  [HrcErrorCode.ROSTER_CLAIM_SUPERSEDED]: 409,
  [HrcErrorCode.SESSION_SCOPE_OCCUPIED]: 409,
  [HrcErrorCode.SESSION_SCOPE_CONFIRMATION_REQUIRED]: 409,
  [HrcErrorCode.SCOPE_NOT_LOCAL]: 422,
  [HrcErrorCode.IDEMPOTENCY_KEY_CONFLICT]: 409,
  [HrcErrorCode.REGISTRATION_INSTANCES_EXHAUSTED]: 409,
  // The provisioned runtime accepted the prompt and never produced a turn: the
  // upstream harness, not the caller's request, is what failed.
  [HrcErrorCode.FIRST_TURN_MISSING]: 503,
  // Directive refusals are caller-fixable request facts, never server faults.
  // Shape is malformed input (400); the rest are well-formed but unprocessable
  // (422), except a placement disagreement, which is a genuine conflict with
  // declared authority (409) and reads as one to every existing client.
  [HrcErrorCode.INVALID_PROVISION_SHAPE]: 400,
  [HrcErrorCode.DENIED_PROVISION_KEY]: 422,
  [HrcErrorCode.INVALID_PROVISION_VALUE]: 422,
  [HrcErrorCode.PLACEMENT_DIRECTIVE_CONFLICT]: 409,
  [HrcErrorCode.UNKNOWN_NODE]: 422,
  // The runtime accepted the turn and the prompt was never delivered to it:
  // an upstream lifecycle loss, not a caller-fixable request fact.
  [HrcErrorCode.COLD_INPUT_CONTINUATION_LOST]: 503,
  [HrcErrorCode.COLD_INPUT_CONTINUATION_FAILED]: 503,
  [HrcErrorCode.SESSION_HOME_UNREACHABLE]: 503,
  [HrcErrorCode.SESSION_HOME_PENDING]: 503,
  [HrcErrorCode.SESSION_HOME_UNKNOWN]: 503,
  [HrcErrorCode.SESSION_HOME_MALFORMED]: 502,
  [HrcErrorCode.PEER_UPGRADE_REQUIRED]: 409,
  [HrcErrorCode.STEER_OUTCOME_UNKNOWN]: 503,
  [HrcErrorCode.HOME_OUTCOME_UNKNOWN]: 503,
}

export function httpStatusForErrorCode(code: HrcErrorCode): HrcHttpStatus {
  return HRC_ERROR_STATUS_BY_CODE[code]
}

export function createHrcError(
  code: HrcErrorCode,
  message: string,
  detail: Record<string, unknown> = {}
): HrcHttpError {
  return {
    error: {
      code,
      message,
      detail,
    },
  }
}

export class HrcDomainError extends Error {
  readonly code: HrcErrorCode
  readonly status: HrcHttpStatus
  readonly detail: Record<string, unknown>
  /**
   * The literal HTTP status of the response this error was decoded from, when
   * it came off the wire. `status` is derived from the code and is undefined
   * for codes this build does not know; read this for the exact outcome.
   */
  readonly httpStatus: number | undefined

  constructor(
    code: HrcErrorCode,
    message: string,
    detail: Record<string, unknown> = {},
    httpStatus?: number
  ) {
    super(message)
    this.name = 'HrcDomainError'
    this.code = code
    this.status = httpStatusForErrorCode(code)
    this.detail = detail
    this.httpStatus = httpStatus
  }

  toResponse(): HrcHttpError {
    return createHrcError(this.code, this.message, this.detail)
  }
}

export class HrcBadRequestError extends HrcDomainError {
  constructor(
    code: Extract<
      HrcErrorCode,
      'malformed_request' | 'malformed' | 'invalid_selector' | 'invalid_fence'
    >,
    message: string,
    detail: Record<string, unknown> = {}
  ) {
    super(code, message, detail)
    this.name = 'HrcBadRequestError'
  }
}

export class HrcNotFoundError extends HrcDomainError {
  constructor(
    code: Extract<
      HrcErrorCode,
      | 'unknown_session'
      | 'unknown_host_session'
      | 'unknown_runtime'
      | 'unknown_input'
      | 'unknown_class'
      | 'unknown_surface'
      | 'unknown_bridge'
      | 'unknown_app_session'
    >,
    message: string,
    detail: Record<string, unknown> = {}
  ) {
    super(code, message, detail)
    this.name = 'HrcNotFoundError'
  }
}

export class HrcConflictError extends HrcDomainError {
  constructor(
    code: Extract<
      HrcErrorCode,
      | 'stale_context'
      | 'runtime_busy'
      | 'provision_tools_mismatch'
      | 'seat_unobservable'
      | 'run_mismatch'
      | 'app_session_removed'
      | 'reply_to_scope_mismatch'
      | 'resume_runtime_live'
      | 'presentation_conflict'
      | 'session_roster_exhausted'
      | 'roster_claim_superseded'
      | 'session_scope_occupied'
      | 'idempotency_key_conflict'
      | 'instances_exhausted'
      | 'cursor_invalid'
    >,
    message: string,
    detail: Record<string, unknown> = {}
  ) {
    super(code, message, detail)
    this.name = 'HrcConflictError'
  }
}

export class HrcUnprocessableEntityError extends HrcDomainError {
  constructor(
    code: Extract<
      HrcErrorCode,
      | 'unknown_field'
      | 'execution_format_unsupported_door'
      | 'missing_runtime_intent'
      | 'provider_mismatch'
      | 'inflight_unsupported'
      | 'urgent_delivery_unsupported'
      | 'broker_descriptor_absent'
      | 'ask_client_unsupported'
      | 'session_kind_mismatch'
      | 'unsupported_capability'
      | 'declaration_invalid'
      | 'missing_session_spec'
      | 'no_resumable_continuation'
      | 'presentation_operator_unsupported'
      | 'scope_not_local'
    >,
    message: string,
    detail: Record<string, unknown> = {}
  ) {
    super(code, message, detail)
    this.name = 'HrcUnprocessableEntityError'
  }
}

export class HrcRuntimeUnavailableError extends HrcDomainError {
  constructor(message: string, detail: Record<string, unknown> = {}) {
    super(HrcErrorCode.RUNTIME_UNAVAILABLE, message, detail)
    this.name = 'HrcRuntimeUnavailableError'
  }
}

export class HrcInternalError extends HrcDomainError {
  constructor(message: string, detail: Record<string, unknown> = {}) {
    super(HrcErrorCode.INTERNAL_ERROR, message, detail)
    this.name = 'HrcInternalError'
  }
}
