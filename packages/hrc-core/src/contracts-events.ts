import type { SessionIdentity } from './session-metadata.js'
export type HrcProvider = 'anthropic' | 'openai' | 'meta'
/**
 * Producer-owned label recorded with a durable continuation. This is distinct
 * from {@link HrcProvider}, which is HRC's closed runtime-selection domain:
 * the harness-broker protocol permits providers to add continuation labels
 * without asking HRC to select that provider for a new runtime. Resume gates
 * must narrow this opaque label for the driver they own.
 */
export type HrcContinuationProvider = string
export type HrcHarness =
  | 'agent-sdk'
  | 'claude-code'
  | 'codex-cli'
  | 'pi'
  | 'pi-cli'
  | 'pi-sdk'
  | 'muse-cli'
export type HrcEventSource = 'agent-spaces' | 'hook' | 'hrc' | 'otel' | 'tmux' | 'broker'
export type HrcExecutionMode = 'headless' | 'interactive' | 'nonInteractive'
export type HrcIoMode = 'inherit' | 'pipes' | 'pty'

export type HrcTurnResponseFormat =
  | { kind: 'text' }
  | { kind: 'json_schema'; schema: Record<string, unknown> }

export type HrcContinuationRef = {
  provider: HrcContinuationProvider
  /**
   * Continuation kind, when the provider distinguishes resume key shapes.
   * For Codex this is `'session'` when `key` is a resume-compatible session
   * UUID (vs a rollout-file path or thread key). Claude rows historically
   * omit it and stay compatible. Persisted through HRC continuation storage so
   * the interactive tmux recreate gate can safely emit `codex resume <uuid>`.
   */
  kind?: string | undefined
  key?: string | undefined
}

export type HrcEventEnvelope = {
  seq: number
  streamSeq: number
  ts: string
  hostSessionId: string
  scopeRef: string
  laneRef: string
  generation: number
  runId?: string | undefined
  runtimeId?: string | undefined
  source: HrcEventSource
  eventKind: string
  eventJson: unknown
}

export type HrcEventCategory =
  | 'session'
  | 'runtime'
  | 'launch'
  | 'turn'
  | 'input'
  | 'inflight'
  | 'surface'
  | 'bridge'
  | 'context'
  | 'app_session'
  /** The store itself, not any seat: `store.migrated` attribution rows (T-08118). */
  | 'store'
  /** The daemon itself, not any seat: `server.*` lifecycle provenance rows (T-08137). */
  | 'server'

/** `'hrcpty'`: a seat hosted by its hrc-pty supervisor, no tmux (T-12046). */
export type HrcLifecycleTransport = 'sdk' | 'tmux' | 'headless' | 'hrcpty'

/**
 * The opt-in view of how to show each prompt (`inputPresentation=v1`). It needs
 * an exact scope, lane, host session and generation. The event itself never
 * changes. An older node omits the field: do not treat its rows as presented.
 * After `partial` coverage or an `input_presentation_incomplete` gap, rebuild
 * from a confirmed view.
 */
export type HrcInputPresentationVersion = 'v1'

export type HrcInputPresentationCoverage = {
  version: HrcInputPresentationVersion
  coverage: 'complete' | 'partial'
}

export type HrcInputPresentationContext = {
  originActor?: string | undefined
  originKind?: string | undefined
  dispatchKeyClass?: 'hex64' | 'mobile-input' | 'other' | undefined
}

export type HrcInputPresentationSource = {
  hrcSeq: number
  runId: string
  payload: unknown
}

export type HrcInputPresentationProof = {
  eventKind: 'turn.started' | 'submission.executed' | 'submission.absorbed'
  seq: number
}

type InputPresentationIdentity = {
  invocationId: string
  runId: string
}

/**
 * `admission`: the input as HRC admitted it. `executed` and `absorbed`: the
 * prompt moved to the turn that carried it, with the original row in `source`.
 * `startup`: the prompt a Claude launch started with. `startup_echo`: the
 * harness's own copy of that prompt.
 */
export type HrcInputPresentation = InputPresentationIdentity &
  (
    | ({ kind: 'admission'; inputId: string } & HrcInputPresentationContext)
    | { kind: 'startup_echo' }
    | {
        kind: 'startup'
        text: string
        submissionId: string
        turnId: string
        carrierRunId: string
        proof: HrcInputPresentationProof
      }
    | ({
        kind: 'executed' | 'absorbed'
        inputId: string
        turnId: string
        carrierRunId: string
        source: HrcInputPresentationSource
        proof: HrcInputPresentationProof
      } & HrcInputPresentationContext)
  )

export type HrcLifecycleEvent = {
  identity?: SessionIdentity | undefined
  hrcSeq: number
  streamSeq: number
  /** Claimed origin label for observational rows imported from another HRC ledger. */
  sourceRef?: string | undefined
  /** Sequence in the source ledger. Present iff sourceRef is present. */
  originSeq?: number | undefined
  ts: string
  hostSessionId: string
  scopeRef: string
  laneRef: string
  generation: number
  runtimeId?: string | undefined
  runId?: string | undefined
  launchId?: string | undefined
  appId?: string | undefined
  appSessionKey?: string | undefined
  category: HrcEventCategory
  eventKind: string
  transport?: HrcLifecycleTransport | undefined
  errorCode?: string | undefined
  replayed: boolean
  /**
   * Durable evidence origin (T-08566). `'retained'` marks a row projected from a
   * dead worker's retained ledger; such rows are observable history and never
   * actuate current-run completion, delivery, activity or timeout. Omitted for
   * live and ordinary rows. Distinct from `replayed` (transport replay state).
   */
  evidenceOrigin?: 'retained' | undefined
  /**
   * Whether this event counts as seat activity (T-18579). Always present from
   * current HRC servers; absent from older releases.
   */
  countsAsActivity?: boolean | undefined
  /**
   * Whether this event counts as a turn event (T-18579). Always present from
   * current HRC servers; absent from older releases.
   */
  countsAsTurn?: boolean | undefined
  payload: unknown
  inputPresentation?: HrcInputPresentation | undefined
}

/**
 * Control/data records emitted by the bounded lifecycle-event observation
 * route. Controls deliberately stay outside {@link HrcLifecycleEvent}: they
 * describe delivery, not lifecycle facts.
 */
export type HrcBoundedEventStreamRecord =
  | {
      type: 'ready'
      ledgerIncarnationId: string
      acceptedAfterHrcSeq: number
      replayHeadHrcSeq: number
      inputPresentation?: HrcInputPresentationCoverage | undefined
    }
  | {
      type: 'event'
      ledgerIncarnationId: string
      event: HrcLifecycleEvent
    }
  | {
      type: 'gap'
      ledgerIncarnationId: string
      reason: 'replay_window' | 'live_queue' | 'event_oversize' | 'input_presentation_incomplete'
      afterHrcSeq: number
      beforeHrcSeq: number
      dropped: number | null
    }
  | {
      type: 'ledger_replaced'
      expectedLedgerIncarnationId: string
      currentLedgerIncarnationId: string
    }
  /**
   * T-10418: terminal control from a scope-home relay whose peer stream ended
   * without its own terminal. Like `ready`, it never advances a cursor; resume
   * from the last fully received event or gap against the same home ledger.
   */
  | {
      type: 'home_unreachable'
      homeNodeId: string
      retryable: true
      reason: 'disconnected' | 'idle_timeout' | 'malformed' | 'oversize'
    }

export type HrcEventTail = {
  /** Oldest first, although the page is selected newest first. */
  events: HrcLifecycleEvent[]
  ledgerIncarnationId: string
  /** The whole ledger's head, not this page's edge. */
  headHrcSeq: number
  /** Older rows that match the filters exist before this page. */
  truncated: boolean
  inputPresentation?: HrcInputPresentationCoverage | undefined
}

/**
 * `GET /v1/events/page`: an ascending
 * covering page of the lifecycle ledger, read in one read transaction.
 *
 * `rows` holds every existing row in `(afterSeq, scannedThrough]`, ascending,
 * at most `limit` of them, with payloads exactly as stored (a spilled tool
 * result is its stub). `scannedThrough` is the last row's seq for a full page
 * and `head` for a short one. `head` is the highest seq ever allocated
 * (`sqlite_sequence`), never `max(hrc_seq)`, so a deleted tail is not a
 * regression.
 */
export type HrcEventPage = {
  ledgerIncarnationId: string
  head: number
  rows: HrcLifecycleEvent[]
  scannedThrough: number
}
