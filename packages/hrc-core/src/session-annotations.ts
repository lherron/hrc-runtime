/**
 * Seat annotations (seat-annotations r1.1 §3–4): namespaced, kinded opaque JSON
 * objects on a seat (continuity) or one of its generations. rusthrc owns
 * storage and admission; these are its wire shapes.
 */
import type { SessionMetadataTarget } from './session-metadata.js'

export type SessionAnnotationSubject = 'seat' | 'generation'

/** One annotation's key. `generation` is required for subject `generation`. */
export type SessionAnnotationKey = SessionMetadataTarget & {
  subject: SessionAnnotationSubject
  generation?: number | undefined
  ns: string
  kind: string
  id: string
}

/**
 * Optional fences, checked in the write transaction. `updatedAt: null` means
 * the annotation must not exist yet.
 */
export type SessionAnnotationExpect = {
  generation?: number | undefined
  attentionAt?: string | undefined
  updatedAt?: string | null | undefined
}

export type SessionAnnotation = {
  scopeRef: string
  laneRef: string
  subject: SessionAnnotationSubject
  /** `''` for subject `seat`. */
  hostSessionId: string
  generation: number | null
  ns: string
  kind: string
  id: string
  body: Record<string, unknown>
  /** The `expect` that admitted the last put, or null. */
  fence: SessionAnnotationExpect | null
  createdAt: string
  updatedAt: string
  updatedBy: string
}

export type ListSessionAnnotationsRequest = SessionMetadataTarget & {
  subject?: SessionAnnotationSubject | undefined
  generation?: number | undefined
  ns?: string | undefined
  kind?: string | undefined
}
export type ListSessionAnnotationsResponse = { annotations: SessionAnnotation[] }

export type ReadSessionAnnotationPresenceRequest = {
  ns: string
  /** Defaults to main. */
  laneRef?: string | undefined
  /** Scopes examined per page. Defaults to 1000, the maximum. */
  limit?: number | undefined
  /** Valid only with the ns, laneRef and includeMembership that produced it. */
  cursor?: string | undefined
  /** Include compact entry-node membership for every scope examined. */
  includeMembership?: boolean | undefined
}

export type ReadSessionAnnotationPresenceResponse = {
  items: { scopeRef: string; laneRef: string; nodeId: string }[]
  issues: { scopeRef: string; code: string; nodeId?: string | undefined }[]
  /** Coverage of this page. The full walk needs complete coverage on every page. */
  complete: boolean
  /** Follow even when this page contains no positive items. */
  nextCursor?: string | undefined
  /** Included on request, independently of annotation home coverage. */
  membership?:
    | {
        scopeRef: string
        nonArchivedHostSessionId?: string | undefined
        hasArchivedLane: boolean
      }[]
    | undefined
}

export type PutSessionAnnotationRequest = SessionAnnotationKey & {
  body: Record<string, unknown>
  expect?: SessionAnnotationExpect | undefined
}
export type PutSessionAnnotationResponse = { annotation: SessionAnnotation; created: boolean }

export type DeleteSessionAnnotationRequest = SessionAnnotationKey & {
  expect?: SessionAnnotationExpect | undefined
}
export type DeleteSessionAnnotationResponse = { deleted: boolean }

export type ActOnSessionAnnotationRequest = SessionAnnotationKey & {
  action: string
  attributes?: Record<string, unknown> | undefined
}
export type ActOnSessionAnnotationResponse = { hrcSeq: number }

/** Writer attribution: sent as `x-hrc-principal-ref`, recorded as `updatedBy`. */
export type SessionAnnotationWriteOptions = { principalRef?: string | undefined }

/** Refusal codes the annotation routes answer with (`error.code`). */
export type SessionAnnotationRefusalCode =
  | 'annotation_invalid'
  | 'unknown_generation'
  | 'unknown_host_session'
  | 'annotation_quota'
  | 'stale_generation'
  | 'stale_attention'
  | 'stale_annotation'
  | 'unknown_annotation'

/**
 * The seat's live attention (seat-annotations r1.1 §3): the value
 * `hrc.seat.attention` carries, by the rule the stale_attention fence reads.
 */
export type SessionAttention = {
  /** `jev` for a lit classification, `tool` for an open awaiting-input question. */
  source: 'jev' | 'tool'
  state: string
  kind: string
  /** The display event's timestamp; the `attentionAt` fence value. */
  at: string
  /** Present for `jev` (null when the classifier sent none). */
  excerpt?: string | null | undefined
  /** `jev` only: the turn's whole final message, at most 16 KB of UTF-8 with the tail kept
   * behind "…". Absent when the classifying subscriber predates it; show `excerpt` then. */
  text?: string | undefined
}

/** `GET /v1/sessions/attention` (local only): the continuity's active generation. */
export type SessionAttentionResponse = {
  scopeRef: string
  laneRef: string
  hostSessionId: string
  generation: number
  /** A runtime of this generation is live; without one, attention is null. */
  runtimeLive: boolean
  attention: SessionAttention | null
}
