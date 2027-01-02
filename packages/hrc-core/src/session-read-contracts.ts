import type { SessionIdentity } from './session-metadata.js'
export type SessionEffectiveStatus = 'active' | 'detached' | 'inactive' | 'stale'
export type SessionExecutionMode = 'headless' | 'interactive' | 'nonInteractive'

export type SessionTitleSource = 'generated' | 'manual'

export type SessionTitleRecord = {
  hostSessionId: string
  title: string
  source: SessionTitleSource
  model?: string | undefined
  createdAt: string
  updatedAt: string
}

export type SetSessionTitleRequest = {
  title: string
  source: SessionTitleSource
  model?: string | undefined
  /** Required to replace an existing manual title. */
  force?: boolean | undefined
}

export type DeleteSessionTitleResponse = {
  hostSessionId: string
  deleted: boolean
}

export type SessionPageFilters = {
  /**
   * Words that must all appear in the seat's name, `agent@project:task/role~lane`
   * (no lane when it is main), in any order and case.
   * A word that starts with `agent:` is matched against the whole scopeRef.
   */
  q?: string | undefined
  agentId?: string | undefined
  projectId?: string | undefined
  laneRef?: string | undefined
  effectiveStatus?: SessionEffectiveStatus | undefined
  executionMode?: SessionExecutionMode | undefined
  /** `all`, `local`, or a comma-separated exact nodeId set. */
  nodes?: string | undefined
}

export type SessionPageRequest = SessionPageFilters & {
  limit?: number | undefined
  /** Opaque; callers must preserve it byte-for-byte and restart after filter changes. */
  cursor?: string | undefined
}

export type SessionFacetsRequest = SessionPageFilters

/** What the seat's home node serves for it. Absent on inactive rows and older nodes. */
export type SessionCapabilities = {
  /** Accepts a fenced, keyed steer from any node (T-16601). */
  fencedSteer?: true | undefined
}

export type SessionPageItem = {
  capabilities?: SessionCapabilities | undefined
  /** Always present on native local reads; older peers may omit both. */
  disposition?: 'parked' | null | undefined
  dispositionAt?: string | null | undefined
  identity?: SessionIdentity | undefined
  nodeId: string
  hostSessionId: string
  title?: string | undefined
  scopeRef: string
  laneRef: string
  generation: number
  agentId: string
  projectId?: string | undefined
  createdAt: string
  effectiveStatus: SessionEffectiveStatus
  executionMode: SessionExecutionMode
  lastActivityAt: string
}

export type SessionPeerStatus = {
  state: 'healthy' | 'invalid-response' | 'refused' | 'unreachable'
  checkedAt: string
  detail?: string | undefined
}

export type SessionPageResponse = {
  items: SessionPageItem[]
  nextCursor?: string | undefined
  /** Per-node lifecycle-event high-water, captured before that node's page rows. */
  eventHighWater: Record<string, number>
  complete: boolean
  peerStatus: Record<string, SessionPeerStatus>
}

export type SessionFacetsResponse = {
  total: number
  byEffectiveStatus: Record<string, number>
  byExecutionMode: Record<string, number>
  byAgentId: Record<string, number>
  byNodeId: Record<string, number>
  complete: boolean
  peerStatus: Record<string, SessionPeerStatus>
}

export type ReadMemberContinuitiesRequest = {
  /** Exact canonical project slug and complete task token, including a named subtask. */
  tasks?: { projectId: string; taskId: string }[] | undefined
  /** A base scope and its immediate roles, or the exact role-qualified scope. */
  roleChildrenOf?: { scopeRef: string; laneRef?: string | undefined }[] | undefined
  workstreamIds?: string[] | undefined
  /** `all` (default), `local`, or a comma-separated set of configured node IDs. */
  nodes?: string | undefined
  /** From 1 to 200. Defaults to 50. */
  limit?: number | undefined
  /** Use byte-for-byte with the same normalized selectors and node set. */
  cursor?: string | undefined
}

export type MemberContinuityItem = {
  scopeRef: string
  laneRef: string
  sessionRef: string
  nodeId: string
  identity: SessionIdentity
  hostSessionId: string
  generation: number
  work:
    | { kind: 'none' }
    | { kind: 'task'; taskId: string }
    | { kind: 'workstream'; workstreamId: string }
  workEtag: number
}

export type MemberContinuityPeerStatus = {
  checkedAt: string
  detail?: string | undefined
} & (
  | { state: SessionPeerStatus['state'] | 'unsupported'; coverageIssues?: never }
  | {
      state: 'incomplete'
      coverageIssues: ('legacy_lane_unsupported' | 'session_home_unresolved')[]
    }
)

export type ReadMemberContinuitiesResponse = {
  items: MemberContinuityItem[]
  nextCursor?: string | undefined
  /** Page coverage. Trustworthy absence requires exhaustion of a complete traversal. */
  complete: boolean
  peerStatus: Record<string, MemberContinuityPeerStatus>
}
