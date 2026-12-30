import { newRequestId } from './requestId'
import { Badge, Button, Empty, IconButton, Input, Textarea } from '@clowder/ui'
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type ReactNode,
} from 'react'
import {
  Archive,
  ArchiveRestore,
  ArrowDown,
  ArrowUp,
  Bot,
  Check,
  ChevronDown,
  ChevronUp,
  CircleStop,
  Cpu,
  FileText,
  Folder,
  FolderOpen,
  GitCompare,
  MessageSquare,
  MessagesSquare,
  Monitor,
  Network,
  Pencil,
  Pin,
  Plus,
  ShieldAlert,
  Wrench,
} from 'lucide-react'
import { usePendingReminders, type Remind } from './BrowserReminders'
import { groups, useSessionActivity, verifyInteraction, type Pending, type CapabilityCheck } from './useSessionActivity'
import { usePatchInbox, type PatchTrial } from './DevelopmentPatch'
import { TaskOverview, type TaskTrial } from './TaskOverview'
import { useChatRecovery } from './useChatRecovery'
import { DelegationTree, readPendingChild } from './DelegationTree'
import { DelegationDispatch } from './DelegationDispatch'
import { SessionDiff } from './SessionDiff'
import { MEMORY_LABEL } from './botApi'
import { AgentReply } from './AgentReply'
import { ExcerptConfirmation, type ExcerptSelection, type RenderExcerpt } from './Excerpt'
import { useFileDraftGuard, type DraftGuard } from './FileDraft'
import { SessionFiles } from './SessionFiles'
import { parseOrganization, SessionTitleEditor, type SessionOrganization, type TitleEdit } from './SessionTitleEditor'
import { useSessionFilter } from './SessionFilter'
import type { ChatTarget, TargetEnvironment } from './TargetSelection'
import { DelegationProgress, parentResults, withParentResults } from './DelegationProgress'
import {
  parseTargetCapabilities,
  type ParsedTargetCapabilities,
} from './TargetCapabilityMatrix'
import {
  botChatErrorReason,
  botSelectionBindingKey,
  buildBotChatSubmitBody,
  parseBotSnapshot,
  readJsonBody,
  sessionTitle,
  type BotChatEntry,
  type DueReminder,
  type BotSessionSnapshot,
} from './botChatContract'
export type {
  BotChatEntry,
  BotChatSelection,
  BotSessionChoice,
  BotSessionSnapshot,
} from './botChatContract'
import { BotSetup, DueReminders, useChatNavigation, type BotPanel } from './ChatNavigation'
import styles from './App.module.css'
import { ChildSession, ResultDiff } from './ChildSession'
import type { ConfirmedChild } from './DelegationTree'

const MAX_ACTIVE_PENDING_EVENTS = 100
const MAX_ACTIVE_PENDING_BYTES = 32 * 1024
const EVENTS_PAGE_LIMIT = 200
const MAX_OLDER_PAGES_PER_BATCH = 5
/** Mirrors the Server's hard limit per submission (ADR-0028 M3). */
const MAX_DRAFT_REFERENCES = 8

export interface ControllerSnapshot {
  delegationId: string
  childSessionId: string
  controllerKind: string
  controllerId: string
  controllerEpoch: number
}

interface ControllerEpochStore {
  snapshots: Map<string, ControllerSnapshot>
  knownChildren: Set<string>
  tombstones: Map<string, string>
  childrenByParent: Map<string, Set<string>>
}

const DEFINITIVE_CONTROLLER_ERRORS = new Set([
  'stale_controller_epoch', 'already_terminal', 'binding_mismatch',
  'execution_account_mismatch', 'generation_mismatch', 'environment_revoked',
  'invalid_state_transition',
])

export interface ChatEventMessage {
  nonce: number
  data: unknown
}

export interface ChatSession {
  id: string
  environment_id: string
  device_name: string
  system_account: string
  instance_id: string
  directory: string
  canonical_directory: string
  provider_id: string
  model_id: string
  variant: string
  created_at: number
  updated_at: number
  first_message: string | null
  organization?: SessionOrganization
  needs_verification: boolean
  verification_reason: string | null
  /** Null for regular sessions and for older Servers that omit the field. */
  bot_id: string | null
  /** Null for regular sessions; a malformed snapshot is never guessed. */
  bot_snapshot: BotSessionSnapshot | null
}

export type ReferenceKind = 'file' | 'diff'
export type ReferenceDiffScope = 'unstaged' | 'staged'

/**
 * Seven-dimension session binding echoed by the file / Git envelopes. The
 * Server and Daemon re-verify every field (ADR-0028), so a reference is only
 * ever built from the envelope that produced its digest.
 */
export interface ReferenceBinding {
  account: string
  session_id: string
  environment_id: string
  instance_id: string
  system_account: string
  connection_generation: number
  root: string
}

/** Wire shape of one `ChatSubmit.references[]` item (ADR-0028). */
export interface ChatReference {
  kind: ReferenceKind
  /** Relative path; empty only for a whole-repository diff. */
  path: string
  digest: string
  binding: ReferenceBinding
  diff_scope: ReferenceDiffScope | null
  baseline: string | null
}

/**
 * Latest definitive verdict a panel observed for one logical reference
 * target. Transient failures (network, timeout, cancellation) never produce
 * an observation: "unknown" must not be mistaken for "changed".
 */
export type ReferenceObservation =
  | {
      sessionId: string
      kind: ReferenceKind
      path: string
      diffScope: ReferenceDiffScope | null
      status: 'usable'
      digest: string
      /**
       * The composer's read token of the panel read that produced `digest`
       * (see `beginReferenceRead`); undefined for a verdict reported without
       * a read. It orders the verdict against refusals of the target: one
       * recorded at or after this token arrived while the read was in flight
       * or after its verdict, and the read never saw it.
       */
      readToken?: number
      /**
       * The read that produced `digest` was overtaken (see
       * `evictedReferenceRejections`): a Server refusal of the target that
       * arrived no earlier than the read started has since been evicted from
       * the refusal table — while the read was in flight or after its verdict
       * was stored — so the digest tells what the target held but cannot
       * vouch for that identity against the refusals. References with it stay
       * stale until a fresh read; references with another digest are stale by
       * mismatch as usual.
       */
      overtaken?: true
    }
  | {
      sessionId: string
      kind: ReferenceKind
      path: string
      diffScope: ReferenceDiffScope | null
      status: 'unusable'
      reason: string
      /**
       * Digest a Server verdict was issued against. When present the verdict
       * covers only references with exactly that digest, so retrying an older
       * request must not mark a reference whose digest was updated afterwards
       * as stale. Panel verdicts leave it undefined: they describe the target
       * regardless of digest. Server verdicts about submitted references are
       * kept as `ReferenceRejections` instead of entering the table.
       */
      digest?: string
    }

/**
 * Server verdicts against exact reference identities of one logical target,
 * kept apart from the panel's latest verdict (`ReferenceObservation`): the
 * observation table holds what the panel last saw, this holds what the Server
 * refused since. A verdict about a digest the draft no longer carries must
 * not replace the panel verdict (that verdict is what keeps the current draft
 * reference stale), yet the draft must not be able to send that same identity
 * again just because it equals the panel's last digest. Every entry is dropped
 * as soon as the panel reports a verdict from a read that started after the
 * refusal (`readToken`): that fresh read is the user's re-verification, and
 * the Server re-validates on every submit. A verdict from a read that was
 * already in flight when the refusal arrived says nothing about the refused
 * identity, so the refusal stays. Should the refusal be evicted, every read
 * it could have overtaken — still in flight, or already delivered as a stored
 * verdict — is overtaken and can bring the identity back neither
 * (`overtakenReferenceReads`, `overtakeReferenceObservations`).
 */
export interface ReferenceRejections {
  sessionId: string
  kind: ReferenceKind
  path: string
  diffScope: ReferenceDiffScope | null
  /**
   * Refused identities (`referenceIdentity`) with the Server's code, oldest
   * first. `readToken` is the composer's read counter at the moment of the
   * refusal (see `beginReferenceRead`): a panel read that started later
   * carries a greater token.
   */
  rejected: ReadonlyArray<{ identity: string; reason: string; readToken: number }>
}

interface ChatRequest {
  request_id: string
  session_id: string
  text: string
  state: string
  error: string | null
  created_at?: number
  updated_at?: number
  /**
   * Canonical references the Server persisted for this request. Null when the
   * Server omitted the field (older Server, or a Bearer context without the
   * files scope) or when the projection is malformed; the Web never guesses.
   */
  references: ChatReference[] | null
}

interface ChatHistoryEvent {
  request_id: string
  seq: number
  event: unknown
  created_at?: number
}

type InterruptCapability = 'supported' | 'unsupported' | 'unknown'

interface InitialDelegation {
  delegation_id: string
  parent_session_id: string
  request_id: string
  can_reply: boolean
}

interface ChatDetail {
  initialDelegation?: InitialDelegation | undefined
  isRootSession: boolean
  delegationDispatchAllowed: boolean
  session: ChatSession
  requests: ChatRequest[]
  events: ChatHistoryEvent[]
  interactions: ChatInteraction[]
  latest_seq: number
  /** Highest seq confirmed by a persisted page response (incremental cursor). */
  last_seq: number
  /** Whether older persisted events exist before this loaded window. */
  has_more: boolean
  /** Cursor for loading older events with `before_seq`. */
  next_cursor: number | null
  history_complete: boolean
  pending_interaction_count: number
  target_capabilities: string[] | null
  supports_interrupt: boolean
  /** Null means an older Server did not provide the tri-state capability field. */
  interrupt_capability: InterruptCapability | null
  /** Parsed tri-state/projection when `target_capabilities` carried one. */
  capability_matrix: ParsedTargetCapabilities | null
  active_request_id: string | null
  stop_pending: boolean
  /** Server-authoritative recovery flags from #39 (`needs_verification` etc.). */
  continuation_known: boolean
  continuation_available: boolean
  continuation_unavailable_reason: string | null
  verification_reason: string | null
  needs_verification: boolean
}

interface ChatEventPage {
  events: ChatHistoryEvent[]
  latest_seq: number
  last_seq: number
  has_more: boolean
  next_cursor: number | null
}

interface StopUiState {
  pending?: boolean
  busy?: boolean
  error?: string
  /** Highest event seq observed by this tab when it clicked stop. */
  baseSeq?: number
}

interface InteractionResource {
  raw: string
  resolved: string | null
  outsideWorkspace: boolean
}

interface QuestionOption {
  value: string
  label: string
  description: string | null
}

interface QuestionField {
  key: string
  kind: string
  title: string | null
  description: string | null
  required: boolean
  custom: boolean
  options: QuestionOption[]
}

interface PermissionSpec {
  kind: 'permission'
  permission_id: string
  action: string
  resources: InteractionResource[]
  message: string | null
  source_tool: string | null
  working_directory: string
  options: string[]
}

interface QuestionSpec {
  kind: 'question'
  form_id: string
  title: string | null
  description: string | null
  cancellable: boolean
  unsupported: boolean
  fields: QuestionField[]
}

type InteractionSpec = PermissionSpec | QuestionSpec

interface ChatInteraction {
  interaction_id: string
  request_id: string
  environment_id: string
  connection_generation: number
  kind: 'permission' | 'question'
  item_id: string
  state: string
  spec: InteractionSpec
  decision: string | null
  answer_summary: string | null
  outcome: string | null
  created_at: number
  updated_at: number
}

type InteractionReplyPayload =
  | { decision: 'once' }
  | { decision: 'reject'; message?: string }
  | { decision: 'reply'; answer: Record<string, string | string[]> }
  | { decision: 'cancel'; message?: string }

interface InteractionUiState {
  busy?: boolean
  action?: string
  error?: string
  notice?: string
  overrideState?: string
  overrideDecision?: string | null
  overrideOutcome?: string | null
  blocked?: boolean
  blockedPermanent?: boolean
  rejectedEpoch?: number
  blockedReason?: string
}

interface InteractionViewState {
  state: string
  decision: string | null
  outcome: string | null
  answerSummary: string | null
  updatedAt: number
  blocked: boolean
  blockedReason: string
  busy: boolean
  action: string | null
  error: string
  notice: string
}

const INTERACTION_DECISIONS = new Set(['once', 'reject', 'reply', 'cancel'])

interface ToolRecord {
  id: string
  name: string | null
  state: string
}

interface PermissionRecord {
  id: string
  action: string
}

interface AssistantView {
  texts: { id: string; text: string; final: boolean }[]
  tools: ToolRecord[]
  permissions: PermissionRecord[]
  terminal: { status: string; error: string | null } | null
  sawEvent: boolean
  started: boolean
}

interface DraftEntry {
  text: string
  version: number
  targetKey: string
  /** Complete file / diff references attached to this draft, keyed by logical target. */
  references: ChatReference[]
}

interface RetryRecord {
  requestId: string
  text: string
  kind: 'uncertain' | 'submitting'
  excerpt?: boolean
  bindingKey: string
  /** Exact references of the attempt; a retry must replay them unchanged. */
  references: ChatReference[]
}

interface PendingSubmission {
  requestId: string
  sessionId: string | null
  submissionKey: string
  bindingKey: string
  text: string
  references: ChatReference[]
  version: number
  epoch: number
}

interface SubmissionFeedback {
  requestId: string
  message: string
  retry?: RetryRecord
  inFlight?: PendingSubmission
}

interface ErrorInfo {
  code: string
  state: string | null
}

const ENVIRONMENT_STATUS_LABEL: Record<TargetEnvironment['status'], string> = {
  online: '在线',
  offline: '离线',
  revoked: '已撤销',
}

const TOOL_STATE_LABEL: Record<string, string> = {
  pending: '准备中',
  called: '执行中',
  succeeded: '已完成',
  failed: '失败',
}

const ACTION_LABEL: Record<string, string> = {
  read: '读取文件',
  write: '写入文件',
  edit: '编辑文件',
  patch: '应用修改',
  delete: '删除文件',
  command: '执行命令',
  webfetch: '访问网络',
  unknown: '未分类操作',
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

export function parseSession(value: unknown): ChatSession | null {
  if (!isRecord(value)) return null
  // `bot_id` / `bot_snapshot` are optional: regular sessions and responses
  // from Bearer contexts without the Bot scope omit them.
  const required = [
    'id',
    'environment_id',
    'device_name',
    'system_account',
    'instance_id',
    'directory',
    'canonical_directory',
    'provider_id',
    'model_id',
    'variant',
  ]
  if (required.some((key) => typeof value[key] !== 'string')) return null
  const organization = parseOrganization(value.organization)
  return {
    ...(organization && { organization }),
    id: value.id as string,
    environment_id: value.environment_id as string,
    device_name: value.device_name as string,
    system_account: value.system_account as string,
    instance_id: value.instance_id as string,
    directory: value.directory as string,
    canonical_directory: value.canonical_directory as string,
    provider_id: value.provider_id as string,
    model_id: value.model_id as string,
    variant: value.variant as string,
    created_at: typeof value.created_at === 'number' ? value.created_at : 0,
    updated_at: typeof value.updated_at === 'number' ? value.updated_at : 0,
    first_message: typeof value.first_message === 'string' ? value.first_message : null,
    needs_verification: value.needs_verification === true,
    verification_reason:
      typeof value.verification_reason === 'string' && value.verification_reason.length > 0
        ? value.verification_reason
        : null,
    bot_id: typeof value.bot_id === 'string' && value.bot_id.length > 0 ? value.bot_id : null,
    bot_snapshot: parseBotSnapshot(value.bot_snapshot),
  }
}

/** Shared by the composer and both panels: a digest is only trusted when it is a full lowercase SHA-256. */
export const REFERENCE_SHA256 = /^[0-9a-f]{64}$/

function parseReferenceBinding(value: unknown): ReferenceBinding | null {
  if (!isRecord(value)) return null
  const strings = [
    'account',
    'session_id',
    'environment_id',
    'instance_id',
    'system_account',
    'root',
  ] as const
  if (strings.some((key) => typeof value[key] !== 'string')) return null
  const generation = value.connection_generation
  if (
    typeof generation !== 'number' ||
    !Number.isSafeInteger(generation) ||
    generation <= 0
  ) {
    return null
  }
  return {
    account: value.account as string,
    session_id: value.session_id as string,
    environment_id: value.environment_id as string,
    instance_id: value.instance_id as string,
    system_account: value.system_account as string,
    connection_generation: generation,
    root: value.root as string,
  }
}

function parseChatReference(value: unknown): ChatReference | null {
  if (!isRecord(value)) return null
  if (value.kind !== 'file' && value.kind !== 'diff') return null
  if (typeof value.path !== 'string' || typeof value.digest !== 'string') return null
  if (!REFERENCE_SHA256.test(value.digest)) return null
  const binding = parseReferenceBinding(value.binding)
  if (!binding) return null
  const scope =
    value.diff_scope === 'staged' || value.diff_scope === 'unstaged' ? value.diff_scope : null
  if (value.diff_scope !== null && value.diff_scope !== undefined && scope === null) return null
  const baseline = typeof value.baseline === 'string' ? value.baseline : null
  if (value.baseline !== null && value.baseline !== undefined && baseline === null) return null
  if (value.kind === 'file') {
    if (value.path.length === 0 || scope !== null || baseline !== null) return null
  } else if (scope === null || baseline !== referenceBaseline(scope)) {
    return null
  }
  return {
    kind: value.kind,
    path: value.path,
    digest: value.digest,
    binding,
    diff_scope: scope,
    baseline,
  }
}

/**
 * Fail-closed projection parse: an absent field is "unknown" (null) and a
 * malformed array is never partially trusted, so a manual retry replays only
 * references the Server actually persisted.
 */
function parseRequestReferences(value: unknown): ChatReference[] | null {
  if (value === undefined || value === null) return null
  if (!Array.isArray(value) || value.length > MAX_DRAFT_REFERENCES) return null
  const references: ChatReference[] = []
  for (const item of value) {
    const parsed = parseChatReference(item)
    if (!parsed) return null
    references.push(parsed)
  }
  return references
}

function parseRequest(value: unknown): ChatRequest | null {
  if (
    !isRecord(value) ||
    typeof value.request_id !== 'string' ||
    typeof value.session_id !== 'string'
  )
    return null
  return {
    request_id: value.request_id,
    session_id: value.session_id,
    text: typeof value.text === 'string' ? value.text : '',
    state: typeof value.state === 'string' ? value.state : 'failed',
    error: typeof value.error === 'string' ? value.error : null,
    created_at: typeof value.created_at === 'number' ? value.created_at : 0,
    updated_at: typeof value.updated_at === 'number' ? value.updated_at : 0,
    references: parseRequestReferences(value.references),
  }
}

function parsePermissionSpec(raw: Record<string, unknown>): PermissionSpec | null {
  if (raw.kind !== undefined && raw.kind !== 'permission') return null
  if (typeof raw.permission_id !== 'string') return null
  const resources: InteractionResource[] = []
  if (Array.isArray(raw.resources)) {
    for (const item of raw.resources) {
      if (!isRecord(item) || typeof item.raw !== 'string') continue
      resources.push({
        raw: item.raw,
        resolved: typeof item.resolved === 'string' ? item.resolved : null,
        outsideWorkspace: item.outside_workspace === true,
      })
    }
  }
  const options = Array.isArray(raw.options)
    ? raw.options.filter((item): item is string => typeof item === 'string')
    : []
  return {
    kind: 'permission',
    permission_id: raw.permission_id,
    action: typeof raw.action === 'string' ? raw.action : 'unknown',
    resources,
    message: typeof raw.message === 'string' ? raw.message : null,
    source_tool: typeof raw.source_tool === 'string' ? raw.source_tool : null,
    working_directory: typeof raw.working_directory === 'string' ? raw.working_directory : '',
    options,
  }
}

function parseQuestionField(value: unknown): QuestionField | null {
  if (!isRecord(value) || typeof value.key !== 'string' || typeof value.kind !== 'string')
    return null
  const options: QuestionOption[] = []
  if (Array.isArray(value.options)) {
    for (const item of value.options) {
      if (
        !isRecord(item) ||
        typeof item.value !== 'string' ||
        typeof item.label !== 'string'
      )
        continue
      options.push({
        value: item.value,
        label: item.label,
        description: typeof item.description === 'string' ? item.description : null,
      })
    }
  }
  return {
    key: value.key,
    kind: value.kind,
    title: typeof value.title === 'string' ? value.title : null,
    description: typeof value.description === 'string' ? value.description : null,
    required: value.required === true,
    custom: value.custom === true,
    options,
  }
}

function parseQuestionSpec(raw: Record<string, unknown>): QuestionSpec | null {
  if (raw.kind !== undefined && raw.kind !== 'question') return null
  if (typeof raw.form_id !== 'string') return null
  const fields: QuestionField[] = []
  if (Array.isArray(raw.fields)) {
    for (const item of raw.fields) {
      const field = parseQuestionField(item)
      if (field) fields.push(field)
    }
  }
  return {
    kind: 'question',
    form_id: raw.form_id,
    title: typeof raw.title === 'string' ? raw.title : null,
    description: typeof raw.description === 'string' ? raw.description : null,
    cancellable: raw.cancellable === true,
    unsupported: raw.unsupported === true,
    fields,
  }
}

function parseInteractionSpec(kind: 'permission' | 'question', raw: unknown): InteractionSpec | null {
  if (!isRecord(raw)) return null
  return kind === 'permission' ? parsePermissionSpec(raw) : parseQuestionSpec(raw)
}

function parseInteraction(value: unknown): ChatInteraction | null {
  if (!isRecord(value)) return null
  if (value.kind !== 'permission' && value.kind !== 'question') return null
  if (
    typeof value.interaction_id !== 'string' ||
    typeof value.request_id !== 'string' ||
    typeof value.item_id !== 'string'
  )
    return null
  const spec = parseInteractionSpec(value.kind, value.spec)
  if (!spec) return null
  // Unknown future states stay read-only instead of becoming actionable.
  const state =
    typeof value.state === 'string' && value.state.length > 0 ? value.state : 'unknown'
  return {
    interaction_id: value.interaction_id,
    request_id: value.request_id,
    environment_id: typeof value.environment_id === 'string' ? value.environment_id : '',
    connection_generation:
      typeof value.connection_generation === 'number' ? value.connection_generation : 0,
    kind: value.kind,
    item_id: value.item_id,
    state,
    spec,
    decision:
      typeof value.decision === 'string' && INTERACTION_DECISIONS.has(value.decision)
        ? value.decision
        : null,
    answer_summary: typeof value.answer_summary === 'string' ? value.answer_summary : null,
    outcome: typeof value.outcome === 'string' ? value.outcome : null,
    created_at: typeof value.created_at === 'number' ? value.created_at : 0,
    updated_at: typeof value.updated_at === 'number' ? value.updated_at : 0,
  }
}

function parseHistoryEvent(value: unknown): ChatHistoryEvent | null {
  if (!isRecord(value) || typeof value.request_id !== 'string' || typeof value.seq !== 'number')
    return null
  return {
    request_id: value.request_id,
    seq: value.seq,
    event: value.event,
    created_at: typeof value.created_at === 'number' ? value.created_at : undefined,
  }
}

function parseEventPage(value: unknown): ChatEventPage | null {
  if (!isRecord(value) || !Array.isArray(value.events)) return null
  const events: ChatHistoryEvent[] = []
  for (const item of value.events) {
    const parsed = parseHistoryEvent(item)
    if (parsed) events.push(parsed)
  }
  if (events.length !== value.events.length) return null
  events.sort((a, b) => a.seq - b.seq)
  const eventsMax = events.reduce((max, item) => Math.max(max, item.seq), 0)
  const latestSeq =
    typeof value.latest_seq === 'number' ? Math.max(value.latest_seq, eventsMax) : eventsMax
  const lastSeq =
    typeof value.last_seq === 'number' ? Math.max(value.last_seq, eventsMax) : eventsMax
  const hasMore = value.has_more === true
  const nextCursor =
    typeof value.next_cursor === 'number'
      ? value.next_cursor
      : hasMore && events.length > 0
        ? events[0]!.seq
        : null
  return {
    events,
    latest_seq: latestSeq,
    last_seq: lastSeq,
    has_more: hasMore,
    next_cursor: nextCursor,
  }
}

function parseDetail(value: unknown, recovering: boolean): ChatDetail | null {
  if (!isRecord(value)) return null
  const session = parseSession(value.session)
  if (!session || !Array.isArray(value.requests) || !Array.isArray(value.events)) return null
  const requests = value.requests.flatMap((item) => {
    const parsed = parseRequest(item)
    return parsed ? [parsed] : []
  })
  const events: ChatHistoryEvent[] = []
  for (const item of value.events) {
    const parsed = parseHistoryEvent(item)
    if (parsed) events.push(parsed)
  }
  events.sort((a, b) => a.seq - b.seq)
  const eventsMax = events.reduce((max, item) => Math.max(max, item.seq), 0)
  const latestSeq =
    typeof value.latest_seq === 'number' ? Math.max(value.latest_seq, eventsMax) : eventsMax
  const lastSeq =
    typeof value.last_seq === 'number' ? Math.max(value.last_seq, eventsMax) : eventsMax
  const hasMore = value.has_more === true
  const nextCursor =
    typeof value.next_cursor === 'number'
      ? value.next_cursor
      : hasMore && events.length > 0
        ? events[0]!.seq
        : null
  const interactions: ChatInteraction[] = []
  if (Array.isArray(value.interactions)) {
    for (const item of value.interactions) {
      const parsed = parseInteraction(item)
      if (parsed) interactions.push(parsed)
    }
  }
  if (recovering && (
    requests.length !== value.requests.length ||
    events.length !== value.events.length ||
    (Array.isArray(value.interactions) && interactions.length !== value.interactions.length) ||
    eventsMax !== latestSeq || eventsMax !== lastSeq
  )) return null
  const parsedCapabilities = parseTargetCapabilities(value.target_capabilities, {
    instanceId: session.instance_id,
  })
  let targetCapabilities: string[] | null = null
  let interruptCapability: InterruptCapability | null = null
  let supportsInterrupt = false
  const capabilityMatrix: ParsedTargetCapabilities | null = parsedCapabilities
  if (parsedCapabilities) {
    if (parsedCapabilities.blocked || parsedCapabilities.fatal) {
      // Unknown, failed or mis-bound projections never widen legacy fields.
      targetCapabilities = null
      supportsInterrupt = false
      interruptCapability = 'unknown'
    } else {
      targetCapabilities = parsedCapabilities.interactions
      supportsInterrupt = parsedCapabilities.supportsInterrupt
      interruptCapability = parsedCapabilities.interruptCapability
    }
  }
  const continuationReason =
    typeof value.continuation_unavailable_reason === 'string' &&
    value.continuation_unavailable_reason.length > 0
      ? value.continuation_unavailable_reason
      : null
  const continuationKnown =
    typeof value.continuation_available === 'boolean' ||
    typeof value.continuation_unavailable_reason === 'string'
  const verificationReason =
    typeof value.verification_reason === 'string' && value.verification_reason.length > 0
      ? value.verification_reason
      : session.verification_reason
  const source = value.initial_delegation
  const initialDelegation = value.is_delegation_child === true && isRecord(source) &&
    typeof source.delegation_id === 'string' && typeof source.parent_session_id === 'string' &&
    typeof source.request_id === 'string' ? {
      delegation_id: source.delegation_id, parent_session_id: source.parent_session_id,
      request_id: source.request_id, can_reply: source.can_reply === true,
    } : undefined
  return {
    initialDelegation,
    session,
    requests,
    events,
    interactions,
    latest_seq: latestSeq,
    last_seq: lastSeq,
    has_more: hasMore,
    next_cursor: nextCursor,
    history_complete: !hasMore,
    pending_interaction_count:
      typeof value.pending_interaction_count === 'number' ? value.pending_interaction_count : 0,
    target_capabilities: targetCapabilities,
    supports_interrupt: supportsInterrupt,
    interrupt_capability: interruptCapability,
    capability_matrix: capabilityMatrix,
    active_request_id:
      typeof value.active_request_id === 'string' ? value.active_request_id : null,
    stop_pending: value.stop_pending === true,
    isRootSession: value.is_delegation_child === false,
    delegationDispatchAllowed: value.delegation_dispatch_allowed === undefined || value.delegation_dispatch_allowed === true,
    continuation_known: continuationKnown,
    continuation_available:
      continuationKnown && continuationReason === null
        ? value.continuation_available === true
        : !continuationKnown,
    continuation_unavailable_reason: continuationReason,
    verification_reason: verificationReason,
    needs_verification: value.needs_verification === true || session.needs_verification,
  }
}

function sessionSummaryFromJson(value: unknown): ChatSession[] {
  if (!isRecord(value) || !Array.isArray(value.sessions)) return []
  return value.sessions.flatMap((item) => {
    const parsed = parseSession(item)
    return parsed ? [parsed] : []
  })
}

function eventRecord(item: ChatHistoryEvent): Record<string, unknown> | null {
  return isRecord(item.event) ? item.event : null
}

function isNeedsVerificationTerminal(item: ChatHistoryEvent): boolean {
  const event = eventRecord(item)
  return (
    event?.kind === 'terminal' &&
    event.status === 'incomplete' &&
    event.error === 'needs_verification'
  )
}

function mergeEvents(
  base: ChatHistoryEvent[],
  incoming: ChatHistoryEvent[],
): ChatHistoryEvent[] {
  const bySeq = new Map<number, ChatHistoryEvent>()
  for (const item of base) bySeq.set(item.seq, item)
  for (const item of incoming) bySeq.set(item.seq, item)
  const merged = [...bySeq.values()].sort((a, b) => a.seq - b.seq)
  // A snapshot-verified terminal replaces the conservative needs_verification
  // terminal server-side (ADR-0020). Drop the stale conservative copy kept in
  // memory once the replacement terminal is merged.
  const replaced = new Set<string>()
  for (const item of merged) {
    const event = eventRecord(item)
    if (
      event?.kind === 'terminal' &&
      !(event.status === 'incomplete' && event.error === 'needs_verification')
    ) {
      replaced.add(item.request_id)
    }
  }
  return merged.filter((item) => !(replaced.has(item.request_id) && isNeedsVerificationTerminal(item)))
}

function mergeDetailEvents(
  current: ChatDetail,
  events: ChatHistoryEvent[],
  latestSeq: number,
  lastSeq: number,
): Pick<ChatDetail, 'events' | 'latest_seq' | 'last_seq'> {
  const merged = mergeEvents(current.events, events)
  const mergedMax = merged.reduce((max, item) => Math.max(max, item.seq), 0)
  return {
    events: merged,
    latest_seq: Math.max(current.latest_seq, latestSeq, mergedMax),
    // `last_seq` is the persisted cursor confirmed by server page responses;
    // WSS-only events may arrive out of order and must not skip a gap.
    last_seq: Math.max(current.last_seq, lastSeq),
  }
}

function environmentCapabilitiesAvailable(
  environment: TargetEnvironment | null | undefined,
): boolean {
  return Boolean(
    environment &&
      environment.status === 'online' &&
      typeof environment.connection_generation === 'number' &&
      environment.connection_generation > 0,
  )
}

function detailCapabilityMatrixTrusted(
  detail: ChatDetail,
  environment: TargetEnvironment | null | undefined,
): boolean {
  const matrix = detail.capability_matrix
  if (!matrix || !matrix.projection) return true
  return (
    environmentCapabilitiesAvailable(environment) &&
    matrix.projection.connectionGeneration === environment?.connection_generation &&
    matrix.projection.instanceId === detail.session.instance_id
  )
}

function detailInteractionCapabilities(
  detail: ChatDetail,
  environment: TargetEnvironment | null | undefined,
): string[] | null {
  const matrix = detail.capability_matrix
  if (!matrix || !matrix.projection) return detail.target_capabilities
  if (!detailCapabilityMatrixTrusted(detail, environment)) return null
  return matrix.interactions
}

function mergeDetailSnapshot(
  current: ChatDetail,
  fresh: ChatDetail,
  interruptCapabilityAuthoritative: boolean,
): ChatDetail {
  const mergedEvents = mergeEvents(current.events, fresh.events)
  const mergedMax = mergedEvents.reduce((max, item) => Math.max(max, item.seq), 0)
  // Once the full older history was loaded, keep that coverage; a bounded
  // fresh snapshot only contributes its latest overlapping page.
  const keepComplete = current.history_complete
  // Only accept the fresh page cursor when its oldest event continues the
  // current persisted tail (or the snapshot is empty). Otherwise a gap larger
  // than one bounded page would be skipped forever.
  const freshTailContinuous =
    fresh.events.length === 0 || fresh.events[0]!.seq <= current.last_seq + 1
  const acceptedFreshLastSeq = freshTailContinuous ? fresh.last_seq : current.last_seq
  return {
    ...current,
    session: fresh.session,
    isRootSession: fresh.isRootSession,
    initialDelegation: fresh.initialDelegation,
    delegationDispatchAllowed: fresh.delegationDispatchAllowed,
    requests: mergeRequests(current.requests, fresh.requests),
    events: mergedEvents,
    interactions: mergeInteractionLists(current.interactions, fresh.interactions),
    latest_seq: Math.max(current.latest_seq, fresh.latest_seq, mergedMax),
    last_seq: Math.max(current.last_seq, acceptedFreshLastSeq),
    has_more: keepComplete ? false : current.has_more,
    next_cursor: keepComplete ? null : current.next_cursor,
    history_complete: keepComplete ? true : current.history_complete,
    pending_interaction_count: fresh.pending_interaction_count,
    target_capabilities: fresh.target_capabilities,
    // Unknown, offline and no-current-generation details must not erase a
    // previously confirmed capability. The tri-state itself still advances so
    // a new-generation unknown control stays disabled until fresh confirmation.
    supports_interrupt: interruptCapabilityAuthoritative
      ? fresh.supports_interrupt
      : fresh.supports_interrupt || current.supports_interrupt,
    interrupt_capability: fresh.interrupt_capability,
    capability_matrix: fresh.capability_matrix,
    active_request_id: fresh.active_request_id,
    stop_pending: fresh.stop_pending,
    needs_verification: fresh.needs_verification,
    verification_reason: fresh.verification_reason,
    continuation_known: fresh.continuation_known ? true : current.continuation_known,
    continuation_available: fresh.continuation_known
      ? fresh.continuation_available
      : current.continuation_available,
    continuation_unavailable_reason: fresh.continuation_known
      ? fresh.continuation_unavailable_reason
      : current.continuation_unavailable_reason,
  }
}

function requestStateRank(state: string): number {
  if (state === 'accepted') return 3
  if (state === 'failed') return 2
  return 1
}

function mergeRequestState(existing: ChatRequest, fresh: ChatRequest): ChatRequest {
  const existingRank = requestStateRank(existing.state)
  const freshRank = requestStateRank(fresh.state)
  if (existingRank > freshRank) {
    // References are immutable per request_id; a snapshot that projects them
    // enriches an older entry that never saw the field.
    return !existing.references && fresh.references ? { ...existing, references: fresh.references } : existing
  }
  if (freshRank > existingRank) return fresh
  return fresh.references ? fresh : { ...fresh, references: existing.references }
}

function mergeRequests(current: ChatRequest[], snapshot: ChatRequest[]): ChatRequest[] {
  const currentById = new Map(current.map((item) => [item.request_id, item]))
  const ordered: ChatRequest[] = []
  const seen = new Set<string>()
  for (const item of snapshot) {
    if (seen.has(item.request_id)) continue
    const existing = currentById.get(item.request_id)
    ordered.push(existing ? mergeRequestState(existing, item) : item)
    seen.add(item.request_id)
  }
  for (const item of current) {
    if (!seen.has(item.request_id)) {
      ordered.push(item)
      seen.add(item.request_id)
    }
  }
  return ordered
}

function upsertRequest(requests: ChatRequest[], incoming: ChatRequest): ChatRequest[] {
  const index = requests.findIndex((item) => item.request_id === incoming.request_id)
  if (index < 0) return [...requests, incoming]
  const next = [...requests]
  next[index] = mergeRequestState(requests[index]!, incoming)
  return next
}

function interactionStateRank(state: string): number {
  if (state === 'pending') return 0
  if (state === 'claimed') return 1
  if (state === 'applied' || state === 'expired' || state === 'not_pending' || state === 'failed')
    return 3
  // `uncertain` and any unknown future state are read-only and newer than pending/claimed.
  return 2
}

function mergeInteraction(existing: ChatInteraction, fresh: ChatInteraction): ChatInteraction {
  const existingRank = interactionStateRank(existing.state)
  const freshRank = interactionStateRank(fresh.state)
  if (existingRank > freshRank) {
    return {
      ...fresh,
      state: existing.state,
      decision: existing.decision ?? fresh.decision,
      answer_summary: existing.answer_summary ?? fresh.answer_summary,
      outcome: existing.outcome ?? fresh.outcome,
      updated_at: existing.updated_at,
    }
  }
  if (freshRank > existingRank) return fresh
  return {
    ...fresh,
    decision: fresh.decision ?? existing.decision,
    answer_summary: fresh.answer_summary ?? existing.answer_summary,
    outcome: fresh.outcome ?? existing.outcome,
    updated_at: fresh.updated_at || existing.updated_at,
  }
}

function mergeInteractionLists(
  current: ChatInteraction[],
  snapshot: ChatInteraction[],
): ChatInteraction[] {
  const currentById = new Map(current.map((item) => [item.interaction_id, item]))
  const ordered: ChatInteraction[] = []
  const seen = new Set<string>()
  for (const item of snapshot) {
    if (seen.has(item.interaction_id)) continue
    const existing = currentById.get(item.interaction_id)
    ordered.push(existing ? mergeInteraction(existing, item) : item)
    seen.add(item.interaction_id)
  }
  for (const item of current) {
    if (!seen.has(item.interaction_id)) {
      ordered.push(item)
      seen.add(item.interaction_id)
    }
  }
  return ordered
}

function reconcileInteractions(
  base: ChatInteraction[],
  events: ChatHistoryEvent[],
): ChatInteraction[] {
  const map = new Map<string, ChatInteraction>()
  for (const item of base) map.set(item.interaction_id, item)
  const orderedEvents = [...events].sort((a, b) => a.seq - b.seq)
  for (const item of orderedEvents) {
    const event = item.event
    if (!isRecord(event) || typeof event.kind !== 'string') continue
    if (event.kind === 'permission' || event.kind === 'question') {
      const kind = event.kind
      const spec = parseInteractionSpec(kind, event)
      if (!spec) continue
      if (
        spec.kind === 'permission' &&
        spec.resources.length === 0 &&
        !spec.working_directory &&
        spec.options.length === 0
      ) {
        // Older simplified permission events have no persisted interaction.
        continue
      }
      if (
        spec.kind === 'question' &&
        spec.fields.length === 0 &&
        !spec.title &&
        !spec.description &&
        !spec.cancellable
      ) {
        // Older simplified question events have no persisted interaction.
        continue
      }
      const itemId = spec.kind === 'permission' ? spec.permission_id : spec.form_id
      const interactionId = `${kind}:${itemId}`
      if (map.has(interactionId)) continue
      map.set(interactionId, {
        interaction_id: interactionId,
        request_id: item.request_id,
        environment_id: '',
        connection_generation: 0,
        kind,
        item_id: itemId,
        state: 'pending',
        spec,
        decision: null,
        answer_summary: null,
        outcome: null,
        created_at: item.created_at ?? 0,
        updated_at: item.created_at ?? 0,
      })
      continue
    }
    if (event.kind === 'interaction_claimed') {
      if (
        (event.interaction_kind !== 'permission' && event.interaction_kind !== 'question') ||
        typeof event.item_id !== 'string'
      )
        continue
      const interactionId = `${event.interaction_kind}:${event.item_id}`
      const existing = map.get(interactionId)
      if (!existing) continue
      if (interactionStateRank(existing.state) < interactionStateRank('claimed')) {
        map.set(interactionId, {
          ...existing,
          state: 'claimed',
          updated_at: item.created_at ?? existing.updated_at,
        })
      }
      continue
    }
    if (event.kind === 'interaction_resolved') {
      if (
        (event.interaction_kind !== 'permission' && event.interaction_kind !== 'question') ||
        typeof event.item_id !== 'string' ||
        typeof event.state !== 'string' ||
        event.state.length === 0
      )
        continue
      const interactionId = `${event.interaction_kind}:${event.item_id}`
      const existing = map.get(interactionId)
      if (!existing) continue
      if (interactionStateRank(existing.state) <= interactionStateRank(event.state)) {
        const decision =
          typeof event.decision === 'string' && INTERACTION_DECISIONS.has(event.decision)
            ? event.decision
            : existing.decision
        map.set(interactionId, {
          ...existing,
          state: event.state,
          outcome: typeof event.outcome === 'string' ? event.outcome : existing.outcome,
          decision,
          answer_summary:
            typeof event.answer_summary === 'string'
              ? event.answer_summary
              : existing.answer_summary,
          updated_at: item.created_at ?? existing.updated_at,
        })
      }
      continue
    }
    if (event.kind === 'terminal' && typeof event.status === 'string') {
      for (const [interactionId, existing] of map) {
        if (
          existing.request_id === item.request_id &&
          ['pending', 'claimed', 'uncertain'].includes(existing.state)
        ) {
          map.set(interactionId, {
            ...existing,
            state: 'expired',
            outcome: existing.outcome ?? 'expired',
            updated_at: item.created_at ?? existing.updated_at,
          })
        }
      }
    }
  }
  return [...map.values()]
}

function interactionStateFromConflict(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

function interactionUiKey(sessionId: string, interactionId: string): string {
  return `${sessionId}::${interactionId}`
}

function effectiveInteraction(
  interaction: ChatInteraction,
  ui: InteractionUiState | undefined,
): InteractionViewState {
  let state = interaction.state
  let decision = interaction.decision
  let outcome = interaction.outcome
  const answerSummary = interaction.answer_summary
  let updatedAt = interaction.updated_at
  if (ui?.overrideState) {
    const overrideRank = interactionStateRank(ui.overrideState)
    const currentRank = interactionStateRank(state)
    if (overrideRank > currentRank) {
      state = ui.overrideState
      if (ui.overrideDecision !== undefined) decision = ui.overrideDecision
      if (ui.overrideOutcome !== undefined) outcome = ui.overrideOutcome
      updatedAt = 0
    } else if (overrideRank === currentRank && ui.overrideDecision && !decision) {
      decision = ui.overrideDecision
    }
  }
  if (ui?.overrideDecision && !decision && state === 'claimed') {
    decision = ui.overrideDecision
  }
  if (ui?.overrideOutcome && !outcome) outcome = ui.overrideOutcome
  const blocked = Boolean(ui?.blocked) && state === 'pending'
  return {
    state,
    decision,
    outcome,
    answerSummary,
    updatedAt,
    blocked,
    blockedReason: blocked ? (ui?.blockedReason ?? ui?.error ?? '') : '',
    busy: Boolean(ui?.busy),
    action: ui?.action ?? null,
    error: state === 'pending' ? (ui?.error ?? '') : '',
    notice: ui?.notice ?? '',
  }
}

function interactionErrorReason(code: string): string {
  switch (code) {
    case 'unsupported':
      return '当前运行环境不支持处理此待办类型，无法提交。'
    case 'invalid_decision':
      return '提交的决定无效。'
    case 'invalid_answer':
      return '回答内容不符合提问提供的字段或选项。'
    case 'missing_required_answer':
      return '请填写所有必填字段。'
    case 'not_cancellable':
      return '该提问不支持取消。'
    case 'interaction_mismatch':
      return '待办类型与提交的决定不匹配。'
    case 'invalid_interaction':
      return '待办内容无效，无法提交。'
    case 'target_generation_mismatch':
      return '运行环境连接已变化，该待办不能按旧连接提交。'
    case 'environment_offline':
      return '运行环境已离线，无法提交待办。'
    case 'environment_revoked':
      return '运行环境已撤销，无法提交待办。'
    case 'environment_unavailable':
      return '运行环境当前不可用，无法提交待办。'
    case 'target_unavailable':
    case 'target_mismatch':
      return '运行环境当前不可用或目标不一致。'
    default:
      return '提交待办失败，请核对服务端当前状态。'
  }
}

function interactionOutcomeReason(outcome: string | null): string {
  switch (outcome) {
    case 'unsupported':
      return '运行环境不支持此操作。'
    case 'unauthorized':
      return '执行账号或连接未通过核对。'
    case 'conflict':
      return '待办状态冲突，决定未生效。'
    case 'not_pending':
      return 'Agent 运行环境已不再等待此决定。'
    case 'expired':
      return '待办已过期。'
    case 'timeout':
      return '等待 Agent 确认超时，结果未确认。'
    case 'failed':
      return 'Agent 执行环境未能应用该决定。'
    default:
      return outcome ? `服务端结果：${outcome}。` : '服务端未能处理该决定。'
  }
}

function interactionDecisionLabel(decision: string | null): string {
  if (decision === 'once') return '仅允许这一次'
  if (decision === 'reject') return '已拒绝'
  if (decision === 'cancel') return '已取消提问'
  if (decision === 'reply') return '已回答'
  return '已处理'
}

function formatInteractionTime(seconds: number): string {
  if (!seconds || !Number.isFinite(seconds)) return ''
  const date = new Date(seconds * 1000)
  if (Number.isNaN(date.getTime())) return ''
  try {
    return date.toLocaleString('zh-CN', { dateStyle: 'medium', timeStyle: 'short' })
  } catch {
    return date.toISOString()
  }
}

// A directory response or a chat acknowledgement can predate a local rename.
function mergeSession(existing: ChatSession, fresh: ChatSession): ChatSession {
  return {
    ...existing,
    ...fresh,
    organization: (existing.organization?.revision ?? -1) > (fresh.organization?.revision ?? -1)
      ? existing.organization : fresh.organization,
    first_message: fresh.first_message ?? existing.first_message,
  }
}

function mergeSessionLists(
  current: ChatSession[] | null,
  snapshot: ChatSession[],
  startedSeq: number,
  locallyConfirmed: Map<string, number>,
): ChatSession[] {
  const snapshotById = new Map(snapshot.map((item) => [item.id, item]))
  if (!current) return Array.from(snapshotById.values())
  const ordered: ChatSession[] = []
  const seen = new Set<string>()
  for (const existing of current) {
    if (seen.has(existing.id)) continue
    const fresh = snapshotById.get(existing.id)
    if (fresh) {
      ordered.push(mergeSession(existing, fresh))
      seen.add(existing.id)
      continue
    }
    // The authoritative list no longer contains this session (for example a
    // first request that failed and hid the ghost session). Keep it only when
    // a POST or an activity supplement confirmed it after this read started.
    if ((locallyConfirmed.get(existing.id) ?? -1) >= startedSeq) {
      ordered.push(existing)
      seen.add(existing.id)
    }
  }
  for (const item of snapshot) {
    if (!seen.has(item.id)) {
      ordered.push(item)
      seen.add(item.id)
    }
  }
  return ordered
}

async function readErrorInfo(response: Response): Promise<ErrorInfo> {
  let data: unknown = null
  try {
    data = await response.json()
  } catch {
    // Body is not JSON; use the status/code fallback below.
  }
  const code = isRecord(data) && typeof data.error === 'string' ? data.error : 'query_failed'
  const state = isRecord(data) && typeof data.state === 'string' ? data.state : null
  return { code, state }
}

async function readInteractionError(response: Response): Promise<{
  code: string
  state: string | null
  outcome: string | null
}> {
  let data: unknown = null
  try {
    data = await response.json()
  } catch {
    // Body is not JSON; keep the status-based fallback.
  }
  return {
    code: isRecord(data) && typeof data.error === 'string' ? data.error : '',
    state: isRecord(data) && typeof data.state === 'string' ? data.state : null,
    outcome: isRecord(data) && typeof data.outcome === 'string' ? data.outcome : null,
  }
}

async function readStopError(response: Response): Promise<string> {
  let data: unknown = null
  try {
    data = await response.json()
  } catch {
    // Body is not JSON; keep the safe generic fallback.
  }
  return isRecord(data) && typeof data.error === 'string' && data.error.length > 0
    ? data.error
    : 'stop_failed'
}

function classifyErrorState(
  response: Response,
  code: string,
  state: string | null,
): 'failed' | 'uncertain' | 'submitting' {
  if (response.status === 409 && DEFINITIVE_CONTROLLER_ERRORS.has(code)) return 'failed'
  if (state === 'failed' || state === 'uncertain' || state === 'submitting') return state
  if (response.status === 409) {
    if (code === 'request_in_flight') return 'submitting'
    if (code === 'request_conflict') return 'failed'
    return 'uncertain'
  }
  if (response.status === 408) return 'uncertain'
  if (response.status >= 400 && response.status < 500) return 'failed'
  if (response.status >= 500) return 'uncertain'
  return 'uncertain'
}

const CONTINUATION_UNAVAILABLE_CODES = new Set([
  'session_mapping_missing',
  'session_binding_changed',
  'session_mismatch',
  'session_not_owned',
])

function isContinuationUnavailableCode(code: string): boolean {
  return CONTINUATION_UNAVAILABLE_CODES.has(code)
}

function detailContinuationUnavailableReason(detail: ChatDetail): string | null {
  if (detail.continuation_known) {
    if (detail.continuation_unavailable_reason) return detail.continuation_unavailable_reason
    if (!detail.continuation_available) return 'continuation_unavailable'
    return null
  }
  // Older snapshots without #39 recovery fields fall back to explicit
  // continuation errors already present in their requests or events.
  for (const request of detail.requests) {
    if (request.error && isContinuationUnavailableCode(request.error)) return request.error
  }
  for (const item of detail.events) {
    const event = eventRecord(item)
    if (
      event?.kind === 'terminal' &&
      typeof event.error === 'string' &&
      isContinuationUnavailableCode(event.error)
    ) {
      return event.error
    }
  }
  return null
}

function requestAwaitsVerification(
  request: ChatRequest,
  events: ChatHistoryEvent[],
): boolean {
  return (
    request.state === 'uncertain' ||
    request.error === 'needs_verification' ||
    events.some(isNeedsVerificationTerminal)
  )
}

function continuationUnavailableDetail(code: string | null): string {
  switch (code) {
    case 'session_mapping_missing':
      return '本地执行环境缺少该会话的原生上下文映射，无法继续此会话的原生上下文。'
    case 'session_binding_changed':
      return '原生会话绑定已变化（目录或模型与当前会话不一致），无法继续此会话的原生上下文。'
    case 'session_mismatch':
      return '原生会话绑定与当前会话记录不一致，无法继续此会话的原生上下文。'
    case 'session_not_owned':
      return '该原生会话不属于当前会话绑定，无法继续此会话的原生上下文。'
    default:
      return '当前会话无法继续原生上下文，服务端未提供更多原因。'
  }
}

function verificationReasonDetail(reason: string | null): string {
  switch (reason) {
    case 'buffer_truncated':
      return '断线期间的事件缓存发生过截断，部分执行结果未能确认。'
    case 'daemon_restarted':
      return '执行环境重启，部分执行结果未能确认。'
    case 'history_incomplete':
      return '历史事件不完整，部分执行结果未能确认。'
    case 'snapshot_unavailable':
      return '无法读取上游历史快照，部分执行结果未能确认。'
    case 'session_mapping_missing':
      return '本地执行环境缺少会话映射，无法确认原生上下文中的结果。'
    case 'session_binding_changed':
      return '原生会话绑定已变化，无法确认原生上下文中的结果。'
    default:
      return '服务端无法确认部分执行结果的最终状态。'
  }
}

/**
 * ADR-0028 handoff: an uncertain request whose persisted references bind an
 * older connection generation can only produce a deterministic conflict when
 * retried with the same request_id. Do not send that dead retry; the user
 * must re-add current-generation references and send a new request.
 */
const MANUAL_RETRY_GENERATION_REASON =
  '该请求的引用绑定旧连接代次，按原请求 ID 重试只会重复得到冲突；请重新添加当前代次的引用后作为新消息发送（会使用新的请求 ID）。'

/**
 * Human reason for a submit error code. `withReferences` picks the
 * reference-specific wording for codes whose plain meaning differs: the same
 * code is about the references when the attempt carried some, and about the
 * request itself when it carried none.
 */
function chatErrorReason(code: string, withReferences = false): string {
  switch (code) {
    case 'stale_controller_epoch':
      return '控制权已被其他客户端更新，请重新核对调用树。'
    case 'already_terminal':
      return '会话已结束，不能继续操作。'
    case 'binding_mismatch':
    case 'invalid_state_transition':
      return '控制权或目标绑定已变化，请重新核对调用树。'
    case 'invalid_directory':
      return '工作目录无效、已变化或不在实例允许范围内。'
    case 'instance_not_found':
      return '目标实例不存在或已变化，请重新选择目标。'
    case 'account_mismatch':
    case 'execution_account_mismatch':
    case 'execution_account_unavailable':
      return '运行环境账号核对未通过。'
    case 'environment_mismatch':
      return '目标运行环境与请求不一致。'
    case 'environment_offline':
      return '运行环境已离线。'
    case 'environment_revoked':
      return '运行环境已撤销。'
    case 'target_generation_mismatch':
    case 'generation_mismatch':
      return '运行环境连接已变化，旧选择已作废，请重新校验目标。'
    case 'environment_unavailable':
      return '运行环境当前不可用。'
    case 'forbidden':
      return withReferences
        ? '当前登录或 Token 没有提交此请求所需的权限；引用文件或 Git 差异需要文件读取权限。'
        : '当前登录或 Token 没有提交此请求所需的权限。'
    case 'invalid_request':
      return withReferences
        ? '请求内容无效，或引用不完整（可能已截断、为二进制、不是常规文件或无读取权限）。'
        : '请求内容无效。'
    case 'git_config_forbidden':
      return '仓库 Git 配置包含受限制的选项，无法核对差异引用。'
    case 'query_failed':
      return '服务端查询或核对引用失败。'
    case 'timeout':
      return '核对引用或提交超时，结果未确认。'
    case 'concurrency_limit_exceeded':
      return '同时处理的请求过多，本次未提交。'
    case 'login_unavailable':
      return 'Agent 工具未登录或上游凭据不可用。'
    case 'rate_limited':
    case 'quota_exhausted':
      return '上游额度已耗尽或暂时限流，本次未执行；不会自动切换账号、模型或自动重试。'
    case 'tool_unavailable':
      return 'Agent 工具暂时不可用。'
    case 'session_mismatch':
    case 'session_binding_changed':
    case 'session_not_owned':
      return '原生会话绑定已变化或不属于当前映射。'
    case 'request_conflict':
      return '请求标识与已有内容不一致。'
    case 'request_in_flight':
      return '同一请求正在提交。'
    case 'request_in_progress':
      return '同一请求仍在 Agent 执行环境中处理。'
    case 'request_unverified':
      return '无法核实请求的提交状态。'
    case 'session_mapping_missing':
      return '本地执行环境缺少该会话的原生上下文映射，无法继续续聊。'
    case 'request_settlement_failed':
      return '提交状态暂时无法完成收尾。'
    case 'invalid_text':
      return '消息为空或过长。'
    case 'request_timeout':
      return '提交确认超时。'
    case 'target_unavailable':
      return '目标运行环境当前不可用。'
    case 'target_mismatch':
      return '目标响应与当前发送绑定不一致。'
    case 'invalid_target':
      return '目标或目录校验信息无效。'
    default:
      return botChatErrorReason(code) ?? '提交请求失败。'
  }
}

function targetBindingKey(target: ChatTarget | null): string {
  if (!target) return ''
  return JSON.stringify({
    environmentId: target.environmentId,
    instanceId: target.instanceId,
    directory: target.directory,
    canonicalDirectory: target.canonicalDirectory,
    model: target.model,
  })
}

function referenceBaseline(scope: ReferenceDiffScope): string {
  return scope === 'staged' ? 'head_to_index' : 'index_to_worktree'
}

const REFERENCE_SCOPE_LABEL: Record<ReferenceDiffScope, string> = {
  unstaged: '未暂存',
  staged: '已暂存',
}

function referencePathLabel(reference: ChatReference): string {
  if (reference.kind === 'file') return reference.path
  const scope = reference.diff_scope ? `（${REFERENCE_SCOPE_LABEL[reference.diff_scope]}）` : ''
  return `${reference.path || '全部改动'}${scope}`
}

function referenceLabel(reference: ChatReference): string {
  return `${reference.kind === 'file' ? '文件' : '差异'} ${referencePathLabel(reference)}`
}

/** Human explanation for a panel verdict that made a reference unusable. */
function referenceUnusableReason(reason: string): string {
  switch (reason) {
    case 'truncated':
      return '文件或差异内容已截断，不再是完整结果。'
    case 'binary':
      return '内容已变为二进制，无法作为完整文本引用。'
    case 'invalid_utf8':
      return '内容不是有效的 UTF-8 文本，无法引用。'
    case 'incomplete':
      return '文件或差异结果不完整，无法引用。'
    case 'empty_diff':
      return '差异已为空（改动已提交或还原），原引用失效。'
    case 'permission_denied':
    case 'forbidden':
      return '没有读取该项的权限，引用不可用。'
    case 'file_not_found':
      return '文件或目录已不存在，引用不可用。'
    case 'unreadable':
      return '该项无法读取，引用不可用。'
    case 'non_regular_file':
    case 'symlink_not_allowed':
      return '该项不再是可读取的常规文件，引用不可用。'
    case 'not_a_git_repository':
      return '当前工作区已不是 Git 仓库，差异引用不可用。'
    case 'git_config_forbidden':
    case 'git_metadata_outside_root':
    case 'invalid_git_metadata':
      return 'Git 元数据不可用，差异引用无法核对。'
    case 'request_conflict':
      return '服务端核对未通过：内容、会话绑定或连接代次与引用不一致。'
    case 'invalid_request':
      return '服务端判定引用不完整或不可用（截断、二进制、非常规文件或无权限）。'
    case 'generation_mismatch':
    case 'target_generation_mismatch':
      return '运行环境连接代次已变化，引用绑定的代次已作废。'
    // Not a Server code: the composer's own verdict for a digest read by a
    // panel read that was overtaken by refusals (see `ReferenceObservation`).
    case 'read_overtaken':
      return '这次读取期间服务端拒绝了该项的引用，读取结果不能用于核对，请重新读取后再加入草稿引用。'
    default:
      return '文件或差异已不可用，引用失效。'
  }
}

/** Logical target the Server deduplicates on: `(kind, path, diff_scope)`. */
function referenceTargetKey(reference: ChatReference): string {
  return JSON.stringify([reference.kind, reference.path, reference.diff_scope ?? ''])
}

/**
 * Canonical identity of one reference: every wire field in the Server's
 * canonical sort order (ADR-0028). Two references with the same identity
 * serialize to the same canonical JSON, which is what the Server compares
 * when a `request_id` is retried.
 */
function referenceIdentity(reference: ChatReference): string {
  return JSON.stringify([
    reference.kind,
    reference.path,
    reference.diff_scope ?? '',
    reference.baseline ?? '',
    reference.digest,
    reference.binding.account,
    reference.binding.session_id,
    reference.binding.environment_id,
    reference.binding.instance_id,
    reference.binding.system_account,
    reference.binding.connection_generation,
    reference.binding.root,
  ])
}

/** Order-insensitive comparison of two reference arrays as the Server sees them. */
function sameReferences(
  left: readonly ChatReference[] | null | undefined,
  right: readonly ChatReference[] | null | undefined,
): boolean {
  const a = (left ?? []).map(referenceIdentity).sort()
  const b = (right ?? []).map(referenceIdentity).sort()
  return a.length === b.length && a.every((item, index) => item === b[index])
}

function observationKey(
  sessionId: string,
  kind: ReferenceKind,
  path: string,
  diffScope: ReferenceDiffScope | null,
): string {
  return JSON.stringify([sessionId, kind, path, diffScope ?? ''])
}

/**
 * Server / Daemon verdicts that prove a submitted reference is no longer
 * usable as sent: stale digest, binding or generation mismatch, duplicates,
 * or content that is truncated / binary / non-regular / unreadable. Query
 * failures (`query_failed`, timeouts, concurrency) say nothing about the
 * content and must not mark references stale.
 */
const REFERENCE_FAILURE_CODES = new Set([
  'request_conflict',
  'invalid_request',
  'generation_mismatch',
  'target_generation_mismatch',
])

type ReferenceStaleReason = 'offline' | 'generation' | 'binding' | 'content'

type ReferenceStaleness =
  | { stale: false }
  | { stale: true; reason: ReferenceStaleReason; detail: string }

const REFERENCE_STALE_LABEL: Record<ReferenceStaleReason, string> = {
  offline: '环境离线',
  generation: '代次已变化',
  binding: '会话已变化',
  content: '内容已变化',
}

function referenceStaleness(
  reference: ChatReference,
  context: {
    sessionId: string | null
    environment: TargetEnvironment | null
    observation: ReferenceObservation | undefined
    rejections: ReferenceRejections | undefined
  },
): ReferenceStaleness {
  const { environment, observation } = context
  if (!environment || environment.status !== 'online') {
    return { stale: true, reason: 'offline', detail: '运行环境离线或不可用，引用暂时不能发送。' }
  }
  const generation = environment.connection_generation
  if (
    typeof generation !== 'number' ||
    !Number.isSafeInteger(generation) ||
    generation <= 0 ||
    reference.binding.connection_generation !== generation
  ) {
    return {
      stale: true,
      reason: 'generation',
      detail: `运行环境连接代次已变化（引用绑定代次 ${reference.binding.connection_generation}），请刷新面板后重新添加。`,
    }
  }
  if (
    context.sessionId === null ||
    reference.binding.session_id !== context.sessionId ||
    reference.binding.environment_id !== environment.id
  ) {
    return { stale: true, reason: 'binding', detail: '引用绑定的会话或运行环境与当前会话不一致。' }
  }
  // A Server refusal of this exact identity stands until the panel reports a
  // newer verdict for the target, even when the panel's last digest equals
  // this one: that read happened before the refusal.
  const refused = context.rejections?.rejected.find(
    (item) => item.identity === referenceIdentity(reference),
  )
  if (refused) {
    return { stale: true, reason: 'content', detail: referenceUnusableReason(refused.reason) }
  }
  if (observation) {
    if (observation.status === 'unusable') {
      // A digest-bearing verdict covers only references with that digest; the
      // panel's digest-less verdicts describe the target as a whole.
      if (observation.digest === undefined || observation.digest === reference.digest) {
        return {
          stale: true,
          reason: 'content',
          detail: referenceUnusableReason(observation.reason),
        }
      }
    } else if (observation.digest !== reference.digest) {
      return {
        stale: true,
        reason: 'content',
        detail: '文件或差异内容已变化，与加入草稿时的摘要不一致。',
      }
    } else if (observation.overtaken) {
      // The digest matches, but the read that produced it was overtaken by a
      // refusal that has since been evicted: it cannot vouch for this identity.
      return {
        stale: true,
        reason: 'content',
        detail: referenceUnusableReason('read_overtaken'),
      }
    }
  }
  return { stale: false }
}

/**
 * Upper bound on remembered panel verdicts and Server refusals. Each table
 * is keyed by logical target and normally holds a handful of entries; the cap
 * keeps a long-lived tab bounded even when sessions and drafts churn. The
 * least recently updated targets are dropped first, except for the protected
 * ones (`referenceProtection`): targets a draft, pending or restorable submission
 * still references — dropping those would silently turn a stale draft
 * reference sendable again — plus, per open panel, the reference it offers
 * and the target of its latest read (bounded by one of each per panel kind),
 * whose verdict, in flight or delivered, is what the next candidate is built
 * from. They stay until a newer entry replaces them or whatever depends on
 * them lets go. The bound is soft: after a change that triggers eviction a
 * table holds at most `max(MAX_REFERENCE_OBSERVATIONS, protected targets)`
 * entries; removing a draft reference, moving a panel on or repeating the
 * identical entry does not shrink it, and with every entry protected a new
 * unprotected one may be evicted at once.
 */
export const MAX_REFERENCE_OBSERVATIONS = 64

/**
 * Refused identities remembered per logical target. Each one needs a
 * definitive Server refusal of a distinct identity for the same target with
 * no panel read in between (one failed submission per digest), so even a
 * handful is far beyond real use; the cap only guards against unbounded
 * growth. Past it the oldest identities are dropped first, except for the
 * ones a draft, pending submission, retry or panel still depends on (see
 * `applyReferenceRejection`): dropping those would silently turn the stale
 * reference sendable again, exactly like the per-target bound above. What
 * is dropped may be a refusal that arrived while a panel read of the target
 * was in flight; such a read is then overtaken (`overtakenReferenceReads`)
 * so that its late verdict cannot bring the dropped identity back.
 */
export const MAX_REFERENCE_REJECTIONS_PER_TARGET = 8

function sameObservation(left: ReferenceObservation, right: ReferenceObservation): boolean {
  if (left.status !== right.status) return false
  if (left.status === 'usable') {
    // An overtaken digest, or the same digest from another read, is a
    // different verdict from the stored one: storing it must replace that
    // verdict (and refresh its position), not be skipped as "the same".
    return (
      right.status === 'usable' &&
      left.digest === right.digest &&
      left.readToken === right.readToken &&
      left.overtaken === right.overtaken
    )
  }
  return (
    right.status === 'unusable' &&
    left.reason === right.reason &&
    left.digest === right.digest
  )
}

function sameRejections(left: ReferenceRejections, right: ReferenceRejections): boolean {
  return (
    left.rejected.length === right.rejected.length &&
    left.rejected.every((item, index) => {
      const other = right.rejected[index]
      return (
        other !== undefined &&
        item.identity === other.identity &&
        item.reason === other.reason &&
        item.readToken === other.readToken
      )
    })
  )
}

/**
 * Observation-table keys of every logical target a draft still references.
 * Their verdicts are never evicted (see `applyReferenceObservation`): a
 * stale reference must stay stale until the user updates or removes it, not
 * become sendable because the panel happened to observe enough other targets
 * afterwards. Server refusals for the same targets are protected alike.
 */
function draftObservationKeys(drafts: Record<string, DraftEntry>): Set<string> {
  const keys = new Set<string>()
  for (const entry of Object.values(drafts)) {
    for (const reference of entry.references) {
      keys.add(
        observationKey(
          reference.binding.session_id,
          reference.kind,
          reference.path,
          reference.diff_scope,
        ),
      )
    }
  }
  return keys
}

/**
 * Full identities (`referenceIdentity`) of every reference a draft still
 * carries. Within one target's refusals these are never evicted: the refusal
 * that keeps a stale draft reference unsendable is keyed by identity, not by
 * target, so protecting the target alone is not enough.
 */
function draftReferenceIdentities(drafts: Record<string, DraftEntry>): Set<string> {
  const identities = new Set<string>()
  for (const entry of Object.values(drafts)) {
    for (const reference of entry.references) {
      identities.add(referenceIdentity(reference))
    }
  }
  return identities
}

/**
 * A submission can restore its original references even after a draft edit.
 * Keep one snapshot per composer from dispatch through retry or confirmation.
 */
function restorableReferences(feedback: Record<string, SubmissionFeedback>): ChatReference[] {
  return Object.values(feedback).flatMap(entry => entry.retry?.references ?? entry.inFlight?.references ?? [])
}

/** What a panel can put into a draft without another read: its current candidate and the target of its latest read. */
interface ReferencePanels {
  readonly candidates: ReadonlyMap<ReferenceKind, ChatReference>
  readonly panelTargets: ReadonlyMap<ReferenceKind, string>
}

/**
 * What must not be evicted from either table by a write happening now,
 * evaluated at the moment of the write (see `ReferenceLedger`): the targets
 * and full identities the drafts still depend on — draft references and
 * restorable submissions — plus what each open panel can add with one click
 * and no read in between. That is the reference it currently offers, and the
 * target of its latest read: the verdict of that read, in flight or already
 * delivered, is what its candidate is built from, so the target's records
 * must survive from the moment the read begins — before any candidate exists
 * — until the panel reads another target. Bounded by one candidate and one
 * target per panel kind on top of the draft's own references.
 */
export function referenceProtection(
  panels: ReferencePanels,
  drafts: Record<string, DraftEntry>,
  feedback: Record<string, SubmissionFeedback>,
): { targets: Set<string>; identities: Set<string> } {
  const targets = draftObservationKeys(drafts)
  const identities = draftReferenceIdentities(drafts)
  for (const reference of restorableReferences(feedback)) {
    targets.add(
      observationKey(
        reference.binding.session_id,
        reference.kind,
        reference.path,
        reference.diff_scope,
      ),
    )
    identities.add(referenceIdentity(reference))
  }
  for (const candidate of panels.candidates.values()) {
    targets.add(
      observationKey(
        candidate.binding.session_id,
        candidate.kind,
        candidate.path,
        candidate.diff_scope,
      ),
    )
    identities.add(referenceIdentity(candidate))
  }
  for (const key of panels.panelTargets.values()) targets.add(key)
  return { targets, identities }
}

/** Logical-target fields shared by every per-target table entry. */
export interface ReferenceTargetEntry {
  sessionId: string
  kind: ReferenceKind
  path: string
  diffScope: ReferenceDiffScope | null
}

/**
 * Stores the latest entry for one logical target and keeps the table bounded:
 * a changed entry moves the target to the most-recent position and the least
 * recently updated entries are dropped past `MAX_REFERENCE_OBSERVATIONS`,
 * skipping every key in `protectedTargets` (so the table may exceed the cap
 * while drafts reference more targets than that). An identical entry returns
 * the same object (keeping its position) so React can skip the update.
 */
function upsertTargetEntry<T extends ReferenceTargetEntry>(
  current: Record<string, T>,
  entry: T,
  sameEntry: (left: T, right: T) => boolean,
  protectedTargets: ReadonlySet<string>,
): Record<string, T> {
  const key = observationKey(entry.sessionId, entry.kind, entry.path, entry.diffScope)
  const existing = current[key]
  if (existing && sameEntry(existing, entry)) return current
  const next = { ...current }
  delete next[key]
  next[key] = entry
  const ordered = Object.keys(next)
  let surplus = ordered.length - MAX_REFERENCE_OBSERVATIONS
  if (surplus > 0) {
    for (const evicted of ordered) {
      if (surplus <= 0) break
      if (protectedTargets.has(evicted)) continue
      delete next[evicted]
      surplus -= 1
    }
  }
  return next
}

/** Stores the latest panel verdict for one logical target (see `upsertTargetEntry`). */
export function applyReferenceObservation(
  current: Record<string, ReferenceObservation>,
  observation: ReferenceObservation,
  protectedTargets: ReadonlySet<string> = new Set(),
): Record<string, ReferenceObservation> {
  return upsertTargetEntry(current, observation, sameObservation, protectedTargets)
}

/**
 * Records one Server refusal for a logical target: the refused identity
 * replaces its earlier entry (the Server's latest code and read token win)
 * and moves to the newest position while older refusals for the target are
 * kept, bounded per target by `MAX_REFERENCE_REJECTIONS_PER_TARGET`. Past
 * that bound the oldest identities go first, skipping every identity in
 * `protectedIdentities` and never the one just recorded (so the list may
 * exceed the bound while more identities are protected than that). The
 * target itself follows the same bounded, draft-protected policy as the
 * verdict table, so a refusal a stale draft reference depends on is never
 * evicted by other targets.
 */
export function applyReferenceRejection(
  current: Record<string, ReferenceRejections>,
  rejection: ReferenceTargetEntry & { identity: string; reason: string; readToken: number },
  protectedTargets: ReadonlySet<string> = new Set(),
  protectedIdentities: ReadonlySet<string> = new Set(),
): Record<string, ReferenceRejections> {
  const key = observationKey(
    rejection.sessionId,
    rejection.kind,
    rejection.path,
    rejection.diffScope,
  )
  const rejected = (current[key]?.rejected ?? []).filter(
    (item) => item.identity !== rejection.identity,
  )
  const newest = {
    identity: rejection.identity,
    reason: rejection.reason,
    readToken: rejection.readToken,
  }
  rejected.push(newest)
  // The newest refusal is never the one dropped: when every older identity is
  // protected the list simply grows past the bound.
  const bounded: Array<{ identity: string; reason: string; readToken: number }> = []
  let surplus = rejected.length - MAX_REFERENCE_REJECTIONS_PER_TARGET
  for (const item of rejected.slice(0, -1)) {
    if (surplus > 0 && !protectedIdentities.has(item.identity)) {
      surplus -= 1
      continue
    }
    bounded.push(item)
  }
  bounded.push(newest)
  return upsertTargetEntry(
    current,
    {
      sessionId: rejection.sessionId,
      kind: rejection.kind,
      path: rejection.path,
      diffScope: rejection.diffScope,
      rejected: bounded,
    },
    sameRejections,
    protectedTargets,
  )
}

/** A panel read of one reference target as the composer registers it (`beginReferenceRead`). */
export interface ReferenceReadEntry {
  /**
   * The composer's read token: refusals of the target recorded at or after
   * it arrived while the read was in flight (see `ReferenceRejections`).
   */
  readonly token: number
}

/** What `beginReferenceRead` hands back to a panel for one of its reads. */
export interface ReferenceRead extends ReferenceReadEntry {
  /**
   * Ends the read — it was superseded by a newer read of the same panel,
   * cancelled, or the panel unmounted — so it no longer counts as in
   * flight. A read whose verdict was reported ends by itself; ending a
   * read twice is harmless.
   */
  end(): void
}

/**
 * The refusals the write of `recorded` — which turned `previous` into `next`
 * — evicted, per logical target: every identity that was in `previous` but
 * is not in `next`, plus the one just recorded when the outer bound dropped
 * its whole entry at once (every other target protected). Eviction is the
 * only way a refusal leaves the table without a panel re-verifying it, and
 * each evicted refusal keeps the read token of the moment it arrived, which
 * is what tells whose verdicts it overtakes (`overtakenReferenceReads`,
 * `overtakeReferenceObservations`). A write that changes nothing evicts
 * nothing.
 */
export function evictedReferenceRejections(
  previous: Record<string, ReferenceRejections>,
  next: Record<string, ReferenceRejections>,
  recorded: ReferenceTargetEntry & { identity: string; readToken: number },
): ReadonlyMap<string, ReadonlyArray<{ identity: string; readToken: number }>> {
  const recordedKey = observationKey(
    recorded.sessionId,
    recorded.kind,
    recorded.path,
    recorded.diffScope,
  )
  const evicted = new Map<string, Array<{ identity: string; readToken: number }>>()
  for (const key of new Set([...Object.keys(previous), ...Object.keys(next), recordedKey])) {
    const kept = new Set((next[key]?.rejected ?? []).map((item) => item.identity))
    const gone: Array<{ identity: string; readToken: number }> = (previous[key]?.rejected ?? [])
      .filter((item) => !kept.has(item.identity))
      .map((item) => ({ identity: item.identity, readToken: item.readToken }))
    if (key === recordedKey && !kept.has(recorded.identity)) {
      gone.push({ identity: recorded.identity, readToken: recorded.readToken })
    }
    if (gone.length > 0) evicted.set(key, gone)
  }
  return evicted
}

/**
 * The in-flight panel reads (`reads`: logical target → read) that the write
 * of `recorded` — which turned `previous` into `next` — left unable to vouch
 * for their target: a refusal of that target that arrived after the read
 * started (`readToken` at least the read's) is gone from `next`, whether it
 * was one of the target's older refusals (inner bound), the one just
 * recorded (outer bound, dropped at once when every other target is
 * protected) or the target's whole entry (outer bound). Once it is gone the
 * read's late verdict cannot tell which identities the Server refused, so it
 * must neither lift the remaining refusals nor vouch for the digest it
 * delivers. A refusal that arrived before the read started does not count:
 * the read's verdict would have cleared it anyway.
 */
export function overtakenReferenceReads(
  previous: Record<string, ReferenceRejections>,
  next: Record<string, ReferenceRejections>,
  recorded: ReferenceTargetEntry & { identity: string; readToken: number },
  reads: ReadonlyMap<string, ReferenceReadEntry>,
): ReadonlySet<string> {
  return overtakenReferenceTargets(evictedReferenceRejections(previous, next, recorded), reads)
}

/** Share one eviction snapshot between pending reads and already delivered verdicts. */
export function overtakenReferenceTargets(
  evicted: ReturnType<typeof evictedReferenceRejections>,
  reads: ReadonlyMap<string, ReferenceReadEntry>,
): ReadonlySet<string> {
  const overtaken = new Set<string>()
  for (const [key, read] of reads) {
    if (evicted.get(key)?.some((item) => item.readToken >= read.token)) overtaken.add(key)
  }
  return overtaken
}

/**
 * Flags the stored panel verdicts that the refusals evicted by a write
 * overtake, the counterpart of `overtakenReferenceReads` for reads that have
 * already ended: a `usable` verdict delivered for a read (`readToken`) that
 * started no later than an evicted refusal of its target, and whose digest
 * is the refused one (`identityDigest`), can no longer be matched against
 * the refusals that arrived while that read was in flight — the read has
 * ended, so its verdict cannot be flagged on arrival — and is marked
 * `overtaken` in place. This covers the handoff in which a verdict is
 * delivered, the refusal that overtakes it arrives, and only then does the
 * panel register the candidate built from that verdict. A verdict about
 * another digest vouches for no refused identity and stays as it is, as do
 * verdicts without a token, unusable ones and already overtaken ones; when
 * nothing changes the same object is returned.
 */
export function overtakeReferenceObservations(
  observations: Record<string, ReferenceObservation>,
  evicted: ReadonlyMap<string, ReadonlyArray<{ identity: string; readToken: number }>>,
): Record<string, ReferenceObservation> {
  let next = observations
  for (const [key, items] of evicted) {
    const observation = observations[key]
    if (observation?.status !== 'usable' || observation.overtaken) continue
    const { readToken, digest } = observation
    if (
      readToken !== undefined &&
      items.some((item) => item.readToken >= readToken && identityDigest(item.identity) === digest)
    ) {
      if (next === observations) next = { ...observations }
      next[key] = { ...observation, overtaken: true }
    }
  }
  return next
}

/**
 * The digest inside a canonical identity (`referenceIdentity`): the fifth
 * field of the canonical tuple, after kind, path, diff scope and baseline.
 * Null for anything that is not such an identity.
 */
function identityDigest(identity: string): string | null {
  if (!identity.startsWith('[')) return null
  let fields: unknown
  try {
    fields = JSON.parse(identity)
  } catch {
    return null
  }
  if (!Array.isArray(fields) || typeof fields[4] !== 'string') return null
  return fields[4]
}

/**
 * The composer's authoritative bookkeeping of panel verdicts and Server
 * refusals. Every event — a read beginning or ending, a verdict delivered, a
 * refusal recorded, a panel's candidate changing — is applied to it
 * synchronously in arrival order, and React renders its two tables as one
 * snapshot: no decision depends on when React happens to run a state updater,
 * so a refusal and a late verdict handled in the same batch see each other
 * whichever arrives first.
 */
export interface ReferenceLedger {
  observations: Record<string, ReferenceObservation>
  rejections: Record<string, ReferenceRejections>
  /**
   * Panel reads in flight, keyed by logical target: the entry a read
   * registered when it began (`beginReferenceRead`) with its token and
   * whether it was overtaken. A panel keeps one read at a time and a read
   * ends when its verdict is reported, when the panel supersedes or cancels
   * it or when the panel unmounts, so the map never holds more than one
   * entry per open panel.
   */
  readonly reads: Map<string, { token: number; overtaken: boolean }>
  /** The reference each open panel currently offers to add, by panel kind. */
  readonly candidates: Map<ReferenceKind, ChatReference>
  /**
   * The logical target of each panel's latest read, by panel kind: what the
   * panel is loading or showing, and the target its next verdict and
   * candidate belong to. It protects that target in both tables
   * (`referenceProtection`) from the moment the read begins — before any
   * candidate exists — until the panel reads another target; at most one
   * entry per panel kind.
   */
  readonly panelTargets: Map<ReferenceKind, string>
  /** Issues one monotonic token per panel read (see `ReferenceRejections`). */
  seq: number
}

/**
 * Forgets the Server refusals of one target that a panel read has
 * re-verified: a verdict delivered for the read that started with
 * `readToken` clears every refusal recorded before that read started and
 * keeps the ones recorded while it was in flight (their `readToken` is at
 * least the read's). When nothing is cleared the same object is returned.
 */
export function clearReferenceRejections(
  current: Record<string, ReferenceRejections>,
  key: string,
  readToken: number,
): Record<string, ReferenceRejections> {
  const existing = current[key]
  if (!existing) return current
  const kept = existing.rejected.filter((item) => item.readToken >= readToken)
  if (kept.length === existing.rejected.length) return current
  const next = { ...current }
  if (kept.length === 0) delete next[key]
  else next[key] = { ...existing, rejected: kept }
  return next
}

function normalizedTerminal(status: string, error: string | null): { status: string; error: string | null } {
  // A success marker carrying an error category is contradictory; fail safe.
  if (status === 'succeeded' && error) {
    return { status: 'incomplete', error }
  }
  return { status, error }
}

function isConservativeNeedsVerificationTerminal(terminal: {
  status: string
  error: string | null
}): boolean {
  return terminal.status === 'incomplete' && terminal.error === 'needs_verification'
}

function mergeTerminal(
  existing: { status: string; error: string | null } | null,
  next: { status: string; error: string | null },
): { status: string; error: string | null } {
  if (!existing) return next
  // Only a snapshot-verified terminal may replace the conservative
  // needs_verification marker persisted by #39 sync recovery.
  if (
    isConservativeNeedsVerificationTerminal(existing) &&
    !isConservativeNeedsVerificationTerminal(next)
  ) {
    return next
  }
  const existingSuccess = existing.status === 'succeeded'
  const nextSuccess = next.status === 'succeeded'
  if (existingSuccess && !nextSuccess) return next
  if (!existingSuccess && nextSuccess) return existing
  return existing
}

function assistantView(events: ChatHistoryEvent[]): AssistantView {
  const texts: { id: string; text: string; final: boolean }[] = []
  const textIndex = new Map<string, number>()
  const tools: ToolRecord[] = []
  const toolIndex = new Map<string, number>()
  const permissions: PermissionRecord[] = []
  let terminal: AssistantView['terminal'] = null
  let sawEvent = false
  let started = false
  for (const item of events) {
    const event = item.event
    if (!isRecord(event) || typeof event.kind !== 'string') continue
    if (
      event.kind === 'delta' &&
      typeof event.message_id === 'string' &&
      typeof event.delta === 'string'
    ) {
      sawEvent = true
      started = true
      const existing = textIndex.get(event.message_id)
      if (existing === undefined) {
        textIndex.set(event.message_id, texts.length)
        texts.push({ id: event.message_id, text: event.delta, final: false })
      } else {
        texts[existing]!.text += event.delta
      }
    } else if (
      event.kind === 'text' &&
      typeof event.message_id === 'string' &&
      typeof event.text === 'string'
    ) {
      sawEvent = true
      started = true
      const existing = textIndex.get(event.message_id)
      if (existing === undefined) {
        textIndex.set(event.message_id, texts.length)
        texts.push({ id: event.message_id, text: event.text, final: true })
      } else {
        texts[existing] = { id: event.message_id, text: event.text, final: true }
      }
    } else if (
      event.kind === 'tool' &&
      typeof event.tool_call_id === 'string' &&
      typeof event.state === 'string'
    ) {
      sawEvent = true
      started = true
      const name = typeof event.name === 'string' ? event.name : null
      const existing = toolIndex.get(event.tool_call_id)
      if (existing === undefined) {
        toolIndex.set(event.tool_call_id, tools.length)
        tools.push({ id: event.tool_call_id, name, state: event.state })
      } else {
        const previous = tools[existing]!
        tools[existing] = {
          id: event.tool_call_id,
          name: name ?? previous.name,
          state: event.state,
        }
      }
    } else if (
      event.kind === 'permission' &&
      typeof event.permission_id === 'string' &&
      typeof event.action === 'string'
    ) {
      sawEvent = true
      started = true
      if (!permissions.some((item) => item.id === event.permission_id)) {
        permissions.push({ id: event.permission_id, action: event.action })
      }
    } else if (event.kind === 'question' && typeof event.form_id === 'string') {
      sawEvent = true
    } else if (event.kind === 'terminal' && typeof event.status === 'string') {
      sawEvent = true
      started = true
      const nextTerminal = normalizedTerminal(
        event.status,
        typeof event.error === 'string' ? event.error : null,
      )
      terminal = mergeTerminal(terminal, nextTerminal)
    } else if (event.kind === 'status') {
      sawEvent = true
      if (event.status === 'running') started = true
    }
  }
  return { texts, tools, permissions, terminal, sawEvent, started }
}

type ChatStateKind = 'running' | 'waiting' | 'succeeded' | 'failed' | 'interrupted' | 'incomplete'

interface TerminalDisplay {
  label: string
  tone: 'success' | 'danger' | 'warning'
  state: ChatStateKind
  quotaExhausted: boolean
}

function stopLifecycle(events: ChatHistoryEvent[]): {
  pending: boolean
  failed: string | null
  touched: boolean
  lastSeq: number
} {
  let pending = false
  let failed: string | null = null
  let touched = false
  let lastSeq = 0
  for (const item of events) {
    const event = item.event
    if (!isRecord(event) || typeof event.kind !== 'string') continue
    if (event.kind === 'stop_requested') {
      pending = true
      failed = null
      touched = true
      lastSeq = Math.max(lastSeq, item.seq)
    } else if (event.kind === 'stop_failed') {
      pending = false
      failed = typeof event.error === 'string' && event.error.length > 0 ? event.error : 'failed'
      touched = true
      lastSeq = Math.max(lastSeq, item.seq)
    } else if (event.kind === 'terminal') {
      pending = false
      failed = null
      touched = true
      lastSeq = Math.max(lastSeq, item.seq)
    }
  }
  return { pending, failed, touched, lastSeq }
}

function resolvedStopPending(
  local: StopUiState | undefined,
  lifecycle: ReturnType<typeof stopLifecycle>,
  serverStopPending: boolean,
): boolean {
  // Once the server lifecycle moved past this tab's click (another tab's
  // stop_requested or a shared stop_failed), its persisted state wins so a
  // stale local pending flag can never pin "正在停止".
  const serverAfterClick = lifecycle.touched && lifecycle.lastSeq > (local?.baseSeq ?? 0)
  if (local?.pending !== undefined) {
    if (serverAfterClick) return lifecycle.pending
    return local.pending
  }
  if (lifecycle.touched) return lifecycle.pending
  return serverStopPending
}

function resolvedStopError(
  local: StopUiState | undefined,
  lifecycle: ReturnType<typeof stopLifecycle>,
  pending: boolean,
): string {
  if (pending) return ''
  const serverFailure = lifecycle.touched && lifecycle.failed
    ? stopErrorReason(lifecycle.failed)
    : ''
  if (local?.pending === true && serverFailure) return serverFailure
  return local?.error || serverFailure
}

function activeStopTarget(detail: ChatDetail | null): ChatRequest | null {
  if (!detail) return null
  const terminalRequests = new Set(
    detail.events
      .filter((item) => isRecord(item.event) && item.event.kind === 'terminal')
      .map((item) => item.request_id),
  )
  return (
    detail.requests.find(
      (request) => request.state === 'accepted' && !terminalRequests.has(request.request_id),
    ) ?? null
  )
}

function stopUiKey(sessionId: string, requestId: string): string {
  return `${sessionId}::${requestId}`
}

function stopErrorReason(code: string): string {
  switch (code) {
    case 'stale_controller_epoch':
      return '控制权已被其他客户端更新，请重新核对调用树。'
    case 'already_terminal':
      return '会话已结束，不能继续操作。'
    case 'binding_mismatch':
    case 'invalid_state_transition':
    case 'generation_mismatch':
      return '控制权或目标绑定已变化，请重新核对调用树。'
    case 'no_active_turn':
    case 'not_active':
      return '当前没有可停止的运行，任务可能已经结束。'
    case 'interrupt_unsupported':
    case 'unsupported':
      return '当前实例不支持主动停止。'
    case 'target_generation_mismatch':
      return '运行环境连接已变化，请刷新后重试。'
    case 'environment_offline':
      return '运行环境已离线，暂时无法停止。'
    case 'environment_revoked':
      return '运行环境已撤销，暂时无法停止。'
    case 'environment_unavailable':
      return '运行环境当前不可用，暂时无法停止。'
    case 'unauthorized':
    case 'account_mismatch':
    case 'execution_account_mismatch':
    case 'execution_account_unavailable':
      return '执行账号或连接未通过核对，停止请求未生效。'
    case 'conflict':
    case 'request_conflict':
      return '停止请求与当前运行状态冲突。'
    case 'target_unavailable':
    case 'target_mismatch':
      return '运行环境当前不可用或目标不一致。'
    case 'stop_failed':
      return 'Agent 执行环境未能转交停止请求。'
    default:
      return '停止请求失败，请核对当前状态。'
  }
}

function terminalErrorDetail(error: string | null): string {
  switch (error) {
    case 'auth':
      return '认证失败'
    case 'rate_limited':
    case 'quota_exhausted':
      return '额度耗尽'
    case 'provider':
      return '上游服务错误'
    case 'invalid_request':
      return '请求无效'
    case 'aborted':
      return '执行被中止'
    case 'permission_rejected':
      return '授权被拒绝'
    case 'tool':
      return '工具执行失败'
    case 'http':
      return '上游请求失败'
    case 'stream_closed':
      return '执行流已关闭'
    case 'stream_error':
      return '执行流异常'
    case 'timeout':
      return '等待执行超时'
    case 'login_unavailable':
      return '工具未登录或凭据不可用'
    case 'session_binding_changed':
    case 'session_not_owned':
      return '原生会话绑定已变化'
    default:
      return '未知原因'
  }
}

function interruptReasonDetail(reason: string | null): string | null {
  switch (reason) {
    case 'user':
      return '用户停止'
    case 'shutdown':
      return '运行环境关闭'
    case 'superseded':
      return '被新的运行取代'
    case 'inactivity':
      return '长时间无活动'
    default:
      return null
  }
}

function terminalLabel(status: string, error: string | null): TerminalDisplay {
  const terminalCase =
    status === 'incomplete' && error === 'needs_verification' ? 'needs_verification' : status
  switch (terminalCase) {
    case 'succeeded':
      if (error) {
        return {
          label: '流已中断，未确认完成',
          tone: 'warning',
          state: 'incomplete',
          quotaExhausted: false,
        }
      }
      return { label: '已完成', tone: 'success', state: 'succeeded', quotaExhausted: false }
    case 'failed': {
      const quotaExhausted = error === 'rate_limited' || error === 'quota_exhausted'
      const detail = error ? terminalErrorDetail(error) : ''
      return {
        label: quotaExhausted
          ? '执行失败（额度耗尽）'
          : detail
            ? `执行失败（${detail}）`
            : '执行失败',
        tone: 'danger',
        state: 'failed',
        quotaExhausted,
      }
    }
    case 'interrupted': {
      const reason = interruptReasonDetail(error)
      return {
        label: reason ? `已中断（${reason}）` : '已中断',
        tone: 'warning',
        state: 'interrupted',
        quotaExhausted: false,
      }
    }
    case 'needs_verification':
      return {
        label: '流已中断，结果待核对',
        tone: 'warning',
        state: 'incomplete',
        quotaExhausted: false,
      }
    default:
      return {
        label: '流已中断，未确认完成',
        tone: 'warning',
        state: 'incomplete',
        quotaExhausted: false,
      }
  }
}

function requestStateLabel(
  state: string,
): { label: string; tone: 'success' | 'danger' | 'warning' | 'neutral' } {
  switch (state) {
    case 'accepted':
      return { label: '已提交', tone: 'success' }
    case 'failed':
      return { label: '未提交（失败）', tone: 'danger' }
    case 'uncertain':
      return { label: '提交结果不确定', tone: 'warning' }
    default:
      return { label: '正在提交', tone: 'neutral' }
  }
}

function readChildHistory(data: unknown, node: ConfirmedChild) {
  if (!isRecord(data) || !Array.isArray(data.requests)) return null
  const session = parseSession(data.session)
  const page = parseEventPage(data)
  if (!session || session.id !== node.child_session_id || !page) return null
  const target = node.target_snapshot
  const keys = Object.keys(target) as Array<keyof typeof target>
  if (keys.some(key => session[key] !== target[key])) return null
  const last = page.events.at(-1)?.seq ?? 0
  if (page.latest_seq !== last || page.last_seq !== last) return null
  const requests: ChatRequest[] = []
  for (const item of data.requests) {
    const request = parseRequest(item)
    if (!request || request.session_id !== session.id) return null
    requests.push(request)
  }
  if (!requests.length) return <p>暂无聊天记录。首轮委派可能只在调用树中有记录。</p>
  return (
    <>
      {page.has_more && <p>仅显示最近一页事件，较早的回复可能不完整。</p>}
      {requests.map(request => {
        const view = assistantView(page.events.filter(event => event.request_id === request.request_id))
        const state = view.terminal
          ? terminalLabel(view.terminal.status, view.terminal.error)
          : requestStateLabel(request.state)
        return (
          <article key={request.request_id}>
            <div>本轮消息 <Badge tone={state.tone}>{state.label}</Badge></div>
            <p>{request.text}</p>
            <strong>Agent 回复</strong>
            {view.tools.map(tool => <small key={tool.id}>工具调用 · {tool.name ?? '未知名称'}</small>)}
            {view.texts.map(text => <p key={text.id}>{text.text}</p>)}
            {!view.texts.length && <small>当前记录暂无文字回复。</small>}
          </article>
        )
      })}
    </>
  )
}

function useHistoryScroll(sessionId: string | null) {
  const viewport = useRef<HTMLDivElement>(null)
  const thread = useRef<HTMLDivElement>(null)
  const [reading, setReading] = useState(false)

  useLayoutEffect(() => {
    const element = viewport.current
    if (!element) return
    setReading(false)
    element.scrollTop = sessionId ? element.scrollHeight : 0
    if (!sessionId || !thread.current || typeof ResizeObserver === 'undefined') return

    let following = true
    function onScroll() {
      if (!element) return
      following = element.scrollHeight - element.scrollTop - element.clientHeight <= 2
      setReading(!following)
    }
    const observer = new ResizeObserver(() => {
      if (following) element.scrollTop = element.scrollHeight
    })
    observer.observe(element)
    observer.observe(thread.current)
    element.addEventListener('scroll', onScroll)
    return () => {
      observer.disconnect()
      element.removeEventListener('scroll', onScroll)
    }
  }, [sessionId])

  function jumpToEnd() {
    const element = viewport.current
    if (!element) return
    element.focus()
    element.scrollTop = element.scrollHeight
  }
  return { viewport, thread, reading, jumpToEnd }
}

function botMemoryStatus(session: ChatSession, detail: ChatDetail | null, needsVerification: boolean) {
  const snapshot = session.bot_snapshot
  if (!snapshot?.memory_mode || snapshot.bot_id !== session.bot_id ||
    snapshot.environment_id !== session.environment_id || snapshot.instance_id !== session.instance_id) {
    return '实际状态未知'
  }
  const mode = MEMORY_LABEL[snapshot.memory_mode]
  const latest = detail?.requests.at(-1)
  if (detail && !needsVerification && latest?.session_id === session.id &&
    latest.state === 'accepted' && !latest.error) {
    const events = detail.events.filter((item) => item.request_id === latest.request_id)
    if (assistantView(events).terminal?.status === 'succeeded') return `最近一轮已核实「${mode}」`
  }
  return `已选择「${mode}」，实际状态待核实`
}

function TargetHeader({
  narrow,
  memoryStatus,
  session,
  target,
  botMode = false,
  children,
  pending,
}: {
  narrow: boolean
  memoryStatus: string | null
  session: ChatSession | null
  target: ChatTarget | null
  /** Labels the new-session composer while the Bot entry replaces the target selection. */
  botMode?: boolean
  children: ReactNode
  pending: boolean
}) {
  const device = session?.device_name ?? target?.deviceName
  const account = session?.system_account ?? target?.systemAccount
  const instance = session?.instance_id ?? target?.instanceId
  const directory = session?.canonical_directory ?? target?.canonicalDirectory
  const provider = session?.provider_id ?? target?.model.provider_id
  const model = session?.model_id ?? target?.model.id
  const variant = session?.variant ?? target?.model.variant
  const compact = narrow && Boolean(session)
  const targetLine = directory && (
    <div className={styles.targetLine}>
      <span className={styles.directoryPath}>
        <Folder aria-hidden />
        {`「${directory}」`}
      </span>
      <span>
        <Cpu aria-hidden />
        {provider} / {model}
        {variant && variant !== 'default' && ` · 思考强度 ${variant}`}
      </span>
    </div>
  )
  return (
    <header className={styles.chatHeader} tabIndex={0} aria-label="当前目标">
      <div className={styles.targetInfo}>
        <h1>
          {device ? <Monitor aria-hidden /> : botMode ? <Bot aria-hidden /> : <MessagesSquare aria-hidden />}
          {device
            ? `${device} · ${account} · ${instance}`
            : pending
              ? '正在核对会话目标…'
              : botMode
                ? 'Bot 会话'
                : '新会话'}
        </h1>
        {!compact && targetLine}
        {session && (
          <details key={session.id} className={styles.identifiers}>
            <summary>会话详情</summary>
            {compact && targetLine}
            <code>会话　{session.id}</code>
            <code>环境　{session.environment_id}</code>
            <span>{`模型：${session.provider_id} / ${session.model_id} / ${session.variant}`}</span>
            {session.bot_id && <code>Bot　{session.bot_id}</code>}
            {session.bot_id && (
              <span>
                {session.bot_snapshot
                  ? `Bot 快照：v${session.bot_snapshot.version} · ${session.bot_snapshot.provider_id} / ${session.bot_snapshot.model_id} / ${session.bot_snapshot.variant}`
                  : 'Bot 快照：服务端未提供'}
              </span>
            )}
            {memoryStatus && <span>跨会话记忆 · {memoryStatus}</span>}
          </details>
        )}
      </div>
      <div className={styles.headerActions}>{children}</div>
    </header>
  )
}

function InteractionLocation({
  session,
  workingDirectory,
}: {
  session: ChatSession
  workingDirectory: string
}) {
  const directory = workingDirectory || session.canonical_directory || session.directory
  return (
    <dl className={styles.interactionMeta}>
      <div>
        <dt>执行位置</dt>
        <dd className={styles.interactionLocation}>
          <span>{`设备：${session.device_name}`}</span>
          <span>{`系统账号：${session.system_account}`}</span>
          <span>{`实例：${session.instance_id}`}</span>
          <span>
            工作目录：<code>{directory}</code>
          </span>
        </dd>
      </div>
    </dl>
  )
}

function InteractionCard({
  source,
  interaction,
  destination,
  session,
  capabilities,
  environmentStatus,
  connection,
  archived,
  checking,
  generation,
  ui,
  onSubmit,
  onRefresh,
}: {
  source: InitialDelegation | undefined
  interaction: ChatInteraction
  destination: boolean
  session: ChatSession
  capabilities: string[] | null
  environmentStatus: TargetEnvironment['status'] | null
  connection: 'connecting' | 'connected' | 'reconnecting'
  checking: boolean
  generation: number | null
  archived?: boolean
  ui?: InteractionUiState
  onSubmit: (payload: InteractionReplyPayload) => void
  onRefresh: () => void
}) {
  const baseId = useId()
  const titleId = `${baseId}-title`
  const errorId = `${baseId}-error`
  const cardRef = useRef<HTMLElement>(null)
  const focusInsideRef = useRef(false)
  const view = effectiveInteraction(interaction, ui)
  const isPermission = interaction.kind === 'permission' && interaction.spec.kind === 'permission'
  const permissionSpec = isPermission ? (interaction.spec as PermissionSpec) : null
  const questionSpec =
    interaction.kind === 'question' && interaction.spec.kind === 'question'
      ? (interaction.spec as QuestionSpec)
      : null
  const [rejectMessage, setRejectMessage] = useState('')
  const [cancelMessage, setCancelMessage] = useState('')
  const [singleChoice, setSingleChoice] = useState<Record<string, string>>({})
  const [customText, setCustomText] = useState<Record<string, string>>({})
  const [multiChoice, setMultiChoice] = useState<Record<string, string[]>>({})
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({})

  const capabilityAllowed = capabilities !== null && capabilities.includes(interaction.kind)
  const environmentOnline = environmentStatus === 'online'
  const actionsAvailable =
    view.state === 'pending' &&
    !view.blocked &&
    (!source || source.can_reply) &&
    capabilityAllowed &&
    environmentOnline &&
    !archived
  const connectionReady = connection === 'connected'
  const busy = view.busy
  const permissionOptions = permissionSpec
    ? [...new Set(permissionSpec.options.filter((item) => item === 'once' || item === 'reject'))]
    : []
  const questionUnsupported = Boolean(questionSpec?.unsupported)
  const questionInputsEnabled = actionsAvailable && !questionUnsupported && !busy && connectionReady
  const questionCanReply = actionsAvailable && !questionUnsupported
  const questionCanCancel = actionsAvailable && Boolean(questionSpec?.cancellable)
  // Live-only cards have no binding until a persisted interaction arrives.
  const staleBinding = interaction.connection_generation > 0 &&
    (interaction.connection_generation !== generation || interaction.environment_id !== session.environment_id)
  const controlsDisabled = checking || staleBinding || !actionsAvailable || busy || !connectionReady
  const errorDescribedBy = view.error && view.state === 'pending' ? errorId : undefined

  // A focused input/button can unmount after a WSS settlement or a recheck
  // refresh, which drops focus to <body>. Keep the card as the fallback focus
  // target whenever focus was inside it before the DOM changed.
  useEffect(() => {
    if (!focusInsideRef.current) return
    const card = cardRef.current
    if (!card) return
    const active = document.activeElement
    if (active === card) return
    if (active instanceof HTMLElement && card.contains(active)) {
      if (active instanceof HTMLButtonElement && active.disabled) {
        card.focus({ preventScroll: true })
        focusInsideRef.current = false
      }
      return
    }
    if (!active || active === document.body) {
      card.focus({ preventScroll: true })
    }
    focusInsideRef.current = false
  })

  function handleFocusCapture() {
    focusInsideRef.current = true
  }

  function handleBlurCapture(event: FocusEvent<HTMLElement>) {
    const next = event.relatedTarget
    if (next instanceof Node && event.currentTarget.contains(next)) return
    if (next instanceof HTMLElement && next !== document.body) {
      focusInsideRef.current = false
    }
  }

  function markActionFocus() {
    const active = document.activeElement
    if (active instanceof HTMLElement && cardRef.current?.contains(active)) {
      focusInsideRef.current = true
    }
  }

  function requestRefresh() {
    markActionFocus()
    onRefresh()
  }

  let badgeLabel = interaction.kind === 'permission' ? '待审批' : '待回答'
  let badgeTone: 'neutral' | 'accent' | 'success' | 'warning' | 'danger' = 'warning'
  let statusText =
    interaction.kind === 'permission'
      ? '尚未处理，Agent 正在等待你的审批。'
      : '尚未处理，Agent 正在等待你的回答。'

  if (archived && view.state === 'pending') {
    badgeLabel = '只读归档'
    badgeTone = 'neutral'
    statusText = '会话已进入只读归档，不能继续处理该待办。'
  } else if (view.blocked && view.state === 'pending') {
    badgeLabel = '无法提交'
    badgeTone = 'danger'
    statusText = '无法继续提交，请查看下方原因。'
  } else if (view.busy) {
    badgeLabel = '提交中…'
    badgeTone = 'warning'
    statusText = '正在提交，请稍候…'
  } else if (view.state === 'claimed') {
    badgeLabel = '已提交，等待确认'
    badgeTone = 'warning'
    statusText = view.decision
      ? `已提交「${interactionDecisionLabel(view.decision)}」，正在等待服务端确认，暂不可再次操作。`
      : '已提交，正在等待服务端确认，暂不可再次操作。'
  } else if (view.state === 'uncertain') {
    badgeLabel = '结果待确认'
    badgeTone = 'warning'
    statusText = '提交结果暂未确认，请等待服务端同步最终结果。'
  } else if (view.state === 'applied') {
    badgeLabel = '已处理'
    badgeTone = 'success'
    const decisionText = interactionDecisionLabel(view.decision)
    statusText = view.decision
      ? `已确认：${decisionText}${view.answerSummary ? `（${view.answerSummary}）` : ''}。`
      : view.answerSummary
        ? `已确认：${view.answerSummary}。`
        : '服务端已确认处理完成。'
  } else if (view.state === 'expired') {
    badgeLabel = '已过期'
    badgeTone = 'neutral'
    statusText = '待办已过期，不能继续处理。'
  } else if (view.state === 'not_pending') {
    badgeLabel = '已失效'
    badgeTone = 'neutral'
    statusText = 'Agent 运行环境已不再等待此决定，可能已在其他位置处理。'
  } else if (view.state === 'failed') {
    badgeLabel = '处理失败'
    badgeTone = 'danger'
    statusText = `处理失败：${interactionOutcomeReason(view.outcome)}`
  } else if (view.state === 'pending') {
    if (source && !source.can_reply) {
      badgeLabel = '待核对'
      statusText = '委派已中断或控制权已变化，不能答复此待办。'
    } else if (!capabilityAllowed) {
      statusText =
        capabilities === null
          ? '未获取到运行环境能力，暂不能提交。'
          : '当前运行环境未声明支持处理此待办，无法提交。'
    } else if (!environmentOnline) {
      statusText =
        environmentStatus === null
          ? '未获取到运行环境状态，暂不能提交。'
          : '运行环境当前离线、已撤销或不可用，暂不能提交。'
    } else if (questionSpec?.unsupported) {
      statusText = questionSpec.cancellable
        ? '此提问包含当前版本不支持的字段，无法在此回答，但可以取消该提问。'
        : '此提问包含当前版本不支持的字段，且不可取消，当前无法处理。'
    }
  } else {
    badgeLabel = '状态未知'
    badgeTone = 'neutral'
    statusText = '服务端返回了未识别的待办状态，暂时只能只读查看。'
  }

  const cardTone =
    view.state === 'pending'
      ? view.blocked
        ? 'danger'
        : 'warning'
      : view.state === 'applied'
        ? 'success'
        : view.state === 'failed'
          ? 'danger'
          : view.state === 'claimed' || view.state === 'uncertain'
            ? 'warning'
            : 'neutral'
  const timeText = formatInteractionTime(view.updatedAt)
  const terminal =
    view.state === 'applied' ||
    view.state === 'expired' ||
    view.state === 'not_pending' ||
    view.state === 'failed'

  function fieldLabel(field: QuestionField): string {
    return field.title ?? field.key
  }

  function fieldAnswer(field: QuestionField): string | string[] | null {
    if (field.kind === 'string') {
      if (field.options.length > 0) {
        const custom = customText[field.key] ?? ''
        if (custom.length > 0) return custom
        return singleChoice[field.key] ?? null
      }
      if (field.custom) {
        const custom = customText[field.key] ?? ''
        return custom.length > 0 ? custom : null
      }
      return null
    }
    if (field.kind === 'multiselect') {
      const selected = multiChoice[field.key] ?? []
      return selected.length > 0 ? selected : null
    }
    return null
  }

  function clearFieldError(key: string) {
    setFieldErrors((current) => {
      if (!current[key]) return current
      const next = { ...current }
      delete next[key]
      return next
    })
  }

  function setSingleValue(field: QuestionField, value: string) {
    setSingleChoice((current) => ({ ...current, [field.key]: value }))
    setCustomText((current) => {
      if (!current[field.key]) return current
      const next = { ...current }
      delete next[field.key]
      return next
    })
    clearFieldError(field.key)
  }

  function setCustomValue(field: QuestionField, value: string) {
    setCustomText((current) => ({ ...current, [field.key]: value }))
    if (value.length > 0) {
      setSingleChoice((current) => {
        if (!current[field.key]) return current
        const next = { ...current }
        delete next[field.key]
        return next
      })
    }
    clearFieldError(field.key)
  }

  function toggleMultiValue(field: QuestionField, value: string) {
    const current = multiChoice[field.key] ?? []
    const set = new Set(current)
    if (set.has(value)) set.delete(value)
    else set.add(value)
    const ordered = field.options.map((option) => option.value).filter((item) => set.has(item))
    setMultiChoice((prev) => ({ ...prev, [field.key]: ordered }))
    clearFieldError(field.key)
  }

  function submitReply() {
    if (!questionSpec || !questionCanReply || busy) return
    const errors: Record<string, string> = {}
    const answer: Record<string, string | string[]> = {}
    for (const field of questionSpec.fields) {
      if (field.kind !== 'string' && field.kind !== 'multiselect') continue
      const value = fieldAnswer(field)
      const present =
        typeof value === 'string'
          ? value.length > 0
          : Array.isArray(value)
            ? value.length > 0
            : false
      if (field.required && !present) {
        errors[field.key] = `${fieldLabel(field)}为必填项。`
        continue
      }
      if (present && value !== null) answer[field.key] = value
    }
    if (Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      return
    }
    setFieldErrors({})
    markActionFocus()
    onSubmit({ decision: 'reply', answer })
  }

  function submitPermission(decision: 'once' | 'reject') {
    if (!actionsAvailable || busy) return
    markActionFocus()
    if (decision === 'reject') {
      const message = rejectMessage.trim()
      onSubmit(message ? { decision: 'reject', message } : { decision: 'reject' })
    } else {
      onSubmit({ decision: 'once' })
    }
  }

  function submitCancel() {
    if (!questionCanCancel || busy) return
    markActionFocus()
    const message = cancelMessage.trim()
    onSubmit(message ? { decision: 'cancel', message } : { decision: 'cancel' })
  }

  return (
    <article
      ref={cardRef}
      data-destination={destination || undefined}
      tabIndex={-1}
      className={styles.interactionCard}
      data-tone={cardTone}
      aria-labelledby={titleId}
      aria-describedby={errorDescribedBy}
      onFocusCapture={handleFocusCapture}
      onBlurCapture={handleBlurCapture}
    >
      <div className={styles.interactionHeader}>
        <div className={styles.interactionBadges}>
          {interaction.kind === 'permission' ? (
            <ShieldAlert aria-hidden className={styles.warning} />
          ) : (
            <MessageSquare aria-hidden />
          )}
          <strong id={titleId} className={styles.interactionTitle}>
            {interaction.kind === 'permission' ? '权限审批' : '提问'}
          </strong>
          <Badge tone={badgeTone}>{badgeLabel}</Badge>
        </div>
        {terminal && timeText && (
          <time
            className={styles.interactionTime}
            dateTime={new Date(view.updatedAt * 1000).toISOString()}
          >
            {`处理时间：${timeText}`}
          </time>
        )}
      </div>
      {source && (
        <p className={styles.interactionMessage}>
          委派首轮 · {source.delegation_id} · 父会话 {source.parent_session_id}
        </p>
      )}
      {source && permissionSpec && view.state === 'pending' && (
        <p className={styles.note}>无法核实这项操作是否在授权范围内，首轮仅可拒绝。</p>
      )}
      <p role="status" aria-live="polite" className={styles.interactionStatus}>
        {view.state === 'applied' && view.decision ? (
          <>
            已确认：<strong>{interactionDecisionLabel(view.decision)}</strong>
            {view.answerSummary ? `（${view.answerSummary}）` : ''}。
          </>
        ) : (
          statusText
        )}
      </p>
      {view.notice && (
        <p role="status" className={styles.notice}>
          {view.notice}
        </p>
      )}
      {view.error && view.state === 'pending' && (
        <p id={errorId} role="alert" className={styles.error}>
          {view.error}
        </p>
      )}
      {permissionSpec && (
        <>
          <p className={styles.interactionMessage}>
            <span>操作：</span>
            <strong>{ACTION_LABEL[permissionSpec.action] ?? ACTION_LABEL.unknown}</strong>{' '}
            <code>{permissionSpec.action}</code>
          </p>
          {permissionSpec.message && (
            <p className={styles.interactionMessage}>{permissionSpec.message}</p>
          )}
          {permissionSpec.source_tool && (
            <p className={styles.interactionMetaLine}>
              来源工具：<code>{permissionSpec.source_tool}</code>
            </p>
          )}
          <InteractionLocation
            session={session}
            workingDirectory={permissionSpec.working_directory}
          />
          <section className={styles.interactionSection} aria-label="作用范围">
            <strong className={styles.interactionSectionTitle}>作用范围</strong>
            {permissionSpec.resources.length > 0 ? (
              <ul className={styles.resourceList}>
                {permissionSpec.resources.map((resource, index) => (
                  <li key={`${resource.raw}-${index}`} className={styles.resourceItem}>
                    <div className={styles.resourcePaths}>
                      <span>原始：</span>
                      <code>{resource.raw}</code>
                    </div>
                    {resource.resolved && (
                      <div className={styles.resourcePaths}>
                        <span>解析：</span>
                        <code>{resource.resolved}</code>
                      </div>
                    )}
                    {resource.outsideWorkspace && (
                      <span className={styles.outsideWarning}>超出工作目录</span>
                    )}
                  </li>
                ))}
              </ul>
            ) : (
              <p className={styles.note}>未提供具体资源路径。</p>
            )}
          </section>
        </>
      )}
      {questionSpec && (
        <>
          <p className={styles.questionTitle}>{questionSpec.title ?? '需要你的回答'}</p>
          {questionSpec.description && (
            <p className={styles.interactionMessage}>{questionSpec.description}</p>
          )}
          <InteractionLocation session={session} workingDirectory="" />
          {questionSpec.unsupported && (
            <p className={styles.notice}>
              此提问包含当前版本不支持的字段，无法在此回答。
            </p>
          )}
          <div className={styles.questionFields}>
            {questionSpec.fields.map((field, index) => {
              const label = fieldLabel(field)
              const error = fieldErrors[field.key]
              const descId = `${baseId}-field-${index}-desc`
              const fieldErrorId = `${baseId}-field-${index}-error`
              const describedBy =
                [field.description ? descId : null, error ? fieldErrorId : null]
                  .filter(Boolean)
                  .join(' ') || undefined
              if (field.kind === 'string' && field.options.length > 0) {
                return (
                  <fieldset
                    key={field.key}
                    className={styles.questionField}
                    aria-describedby={describedBy}
                    aria-invalid={error ? true : undefined}
                    aria-required={field.required || undefined}
                  >
                    <legend>
                      {label}
                      {field.required && (
                        <span className={styles.requiredMark} aria-hidden="true">
                          （必填）
                        </span>
                      )}
                    </legend>
                    {field.description && (
                      <p id={descId} className={styles.questionFieldDesc}>
                        {field.description}
                      </p>
                    )}
                    <div className={styles.optionChoices}>
                      {field.options.map((option, optionIndex) => {
                        const optionDescId = `${baseId}-field-${index}-option-${optionIndex}-desc`
                        return (
                          <div key={option.value} className={styles.optionChoice}>
                            <label className={styles.optionRow}>
                              <input
                                type="radio"
                                name={`${baseId}-field-${index}`}
                                value={option.value}
                                checked={singleChoice[field.key] === option.value}
                                disabled={!questionInputsEnabled}
                                aria-describedby={option.description ? optionDescId : undefined}
                                onChange={() => setSingleValue(field, option.value)}
                              />
                              <span>{option.label}</span>
                            </label>
                            {option.description && (
                              <small id={optionDescId} className={styles.optionDesc}>
                                {option.description}
                              </small>
                            )}
                          </div>
                        )
                      })}
                    </div>
                    {field.custom && (
                      <Input
                        label={`${label}（自定义回答）`}
                        value={customText[field.key] ?? ''}
                        disabled={!questionInputsEnabled}
                        autoComplete="off"
                        aria-describedby={describedBy}
                        aria-invalid={error ? true : undefined}
                        onChange={(event) => setCustomValue(field, event.target.value)}
                      />
                    )}
                    {error && (
                      <p id={fieldErrorId} role="alert" className={styles.error}>
                        {error}
                      </p>
                    )}
                  </fieldset>
                )
              }
              if (field.kind === 'string' && field.custom) {
                return (
                  <div key={field.key} className={styles.questionField}>
                    <Input
                      label={label}
                      value={customText[field.key] ?? ''}
                      required={field.required}
                      disabled={!questionInputsEnabled}
                      autoComplete="off"
                      aria-describedby={describedBy}
                      aria-invalid={error ? true : undefined}
                      onChange={(event) => setCustomValue(field, event.target.value)}
                    />
                    {field.description && (
                      <p id={descId} className={styles.questionFieldDesc}>
                        {field.description}
                      </p>
                    )}
                    {field.required && (
                      <span className={styles.requiredMark} aria-hidden="true">
                        （必填）
                      </span>
                    )}
                    {error && (
                      <p id={fieldErrorId} role="alert" className={styles.error}>
                        {error}
                      </p>
                    )}
                  </div>
                )
              }
              if (field.kind === 'multiselect' && field.options.length > 0) {
                return (
                  <fieldset
                    key={field.key}
                    className={styles.questionField}
                    aria-describedby={describedBy}
                    aria-invalid={error ? true : undefined}
                    aria-required={field.required || undefined}
                  >
                    <legend>
                      {label}
                      {field.required && (
                        <span className={styles.requiredMark} aria-hidden="true">
                          （必填）
                        </span>
                      )}
                    </legend>
                    {field.description && (
                      <p id={descId} className={styles.questionFieldDesc}>
                        {field.description}
                      </p>
                    )}
                    <div className={styles.optionChoices}>
                      {field.options.map((option, optionIndex) => {
                        const optionDescId = `${baseId}-field-${index}-option-${optionIndex}-desc`
                        return (
                          <div key={option.value} className={styles.optionChoice}>
                            <label className={styles.optionRow}>
                              <input
                                type="checkbox"
                                value={option.value}
                                checked={(multiChoice[field.key] ?? []).includes(option.value)}
                                disabled={!questionInputsEnabled}
                                aria-describedby={option.description ? optionDescId : undefined}
                                onChange={() => toggleMultiValue(field, option.value)}
                              />
                              <span>{option.label}</span>
                            </label>
                            {option.description && (
                              <small id={optionDescId} className={styles.optionDesc}>
                                {option.description}
                              </small>
                            )}
                          </div>
                        )
                      })}
                    </div>
                    {error && (
                      <p id={fieldErrorId} role="alert" className={styles.error}>
                        {error}
                      </p>
                    )}
                  </fieldset>
                )
              }
              if (field.kind === 'string' || field.kind === 'multiselect') {
                return (
                  <div key={field.key} className={styles.questionField}>
                    <strong>{label}</strong>
                    {field.description && (
                      <p id={descId} className={styles.questionFieldDesc}>
                        {field.description}
                      </p>
                    )}
                    <p className={styles.note}>未提供可选的回答项。</p>
                    {error && (
                      <p id={fieldErrorId} role="alert" className={styles.error}>
                        {error}
                      </p>
                    )}
                  </div>
                )
              }
              return (
                <div key={field.key} className={styles.questionField}>
                  <strong>{label}</strong>
                  {field.description && (
                    <p id={descId} className={styles.questionFieldDesc}>
                      {field.description}
                    </p>
                  )}
                  <p className={styles.note}>{`不支持的字段类型：${field.kind}`}</p>
                </div>
              )
            })}
          </div>
        </>
      )}
      {actionsAvailable && interaction.kind === 'permission' && permissionOptions.length > 0 && (
        <div className={styles.interactionActions}>
          {permissionOptions.includes('reject') && (
            <div className={styles.interactionMessageField}>
              <Input
                label="拒绝说明（可选）"
                value={rejectMessage}
                disabled={controlsDisabled}
                autoComplete="off"
                aria-describedby={errorDescribedBy}
                onChange={(event) => setRejectMessage(event.target.value)}
              />
            </div>
          )}
          <div className={styles.interactionActionGroup}>
            {permissionOptions.includes('reject') && (
              <Button
                busy={busy && view.action === 'reject'}
                disabled={controlsDisabled}
                aria-describedby={errorDescribedBy}
                onClick={() => submitPermission('reject')}
              >
                拒绝
              </Button>
            )}
            {!source && permissionOptions.includes('once') && (
              <Button
                variant="primary"
                busy={busy && view.action === 'once'}
                disabled={controlsDisabled}
                aria-describedby={errorDescribedBy}
                onClick={() => submitPermission('once')}
              >
                仅允许这一次
              </Button>
            )}
          </div>
        </div>
      )}
      {actionsAvailable && questionSpec && (questionCanReply || questionCanCancel) && (
        <div className={styles.interactionActions}>
          {questionCanCancel && (
            <div className={styles.interactionMessageField}>
              <Input
                label="取消说明（可选）"
                value={cancelMessage}
                disabled={controlsDisabled}
                autoComplete="off"
                aria-describedby={errorDescribedBy}
                onChange={(event) => setCancelMessage(event.target.value)}
              />
            </div>
          )}
          <div className={styles.interactionActionGroup}>
            {questionCanCancel && (
              <Button
                busy={busy && view.action === 'cancel'}
                disabled={controlsDisabled}
                aria-describedby={errorDescribedBy}
                onClick={submitCancel}
              >
                取消提问
              </Button>
            )}
            {questionCanReply && (
              <Button
                variant="primary"
                busy={busy && view.action === 'reply'}
                disabled={controlsDisabled}
                aria-describedby={errorDescribedBy}
                onClick={submitReply}
              >
                提交回答
              </Button>
            )}
          </div>
        </div>
      )}
      {view.state === 'pending' && view.blocked && (
        <div className={styles.interactionActions}>
          <div className={styles.interactionActionGroup}>
            <Button onClick={requestRefresh}>重新核对状态</Button>
          </div>
        </div>
      )}
      {view.state === 'pending' && !capabilityAllowed && (
        <p className={styles.note}>
          {capabilities === null
            ? '未获取到运行环境能力，暂不能提交决定。'
            : '当前运行环境未声明支持处理此待办，暂不能提交决定。'}
        </p>
      )}
      {view.state === 'pending' && capabilityAllowed && !environmentOnline && (
        <p className={styles.note}>
          {environmentStatus === null
            ? '未获取到运行环境状态，暂不能提交决定。'
            : '运行环境当前离线、已撤销或不可用，暂不能提交决定。'}
        </p>
      )}
      {actionsAvailable && staleBinding && (
        <p className={styles.note}>运行环境连接已变化，不能处理旧连接的待办。</p>
      )}
      {actionsAvailable && !connectionReady && (
        <p className={styles.note}>实时连接已断开，恢复后再处理该待办。</p>
      )}
      {archived && view.state === 'pending' && (
        <p className={styles.note}>该会话仅可只读查看，不能继续提交待办决定。</p>
      )}
    </article>
  )
}

const recoveryStatus = {
  ready: null,
  checking: '正在核对登录和会话状态，草稿已保留…',
  failed: '登录、目录或会话读取失败，当前内容可能已过期。草稿已保留。',
  behind: '会话事件尚未补齐，请重新核对。草稿已保留。',
  stale: '当前内容可能已过期，草稿已保留。',
}

export function Chat({
  remind,
  handshakeFailures = 0,
  taskTrial,
  patchTrial,
  revalidate,
  environments,
  csrfToken,
  connection,
  target,
  targetPanel,
  draftGuard,
  managingBots = false,
  botEntry,
  botPanel,
  onBotEntryChange,
  chatEvents,
  chatResync,
  onChatEventsConsumed,
  onSessionExpired,
}: {
  environments: TargetEnvironment[] | null
  csrfToken: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  target: ChatTarget | null
  targetPanel?: ReactNode
  draftGuard?: DraftGuard
  managingBots?: boolean
  /** Bot entry state; omitted entirely keeps the classic target-only composer. */
  botEntry?: BotChatEntry
  /** The Bot session picker mounted in place of `targetPanel` while the entry is active. */
  botPanel?: BotPanel
  onBotEntryChange?: (next: BotChatEntry) => void
  chatEvents: ChatEventMessage[]
  chatResync: number
  onChatEventsConsumed?: (throughNonce: number) => void
  remind?: Remind
  handshakeFailures?: number
  taskTrial?: TaskTrial
  patchTrial?: PatchTrial
  revalidate?: (signal: AbortSignal) => Promise<boolean>
  onSessionExpired: () => void
}) {
  const [sessions, setSessions] = useState<ChatSession[] | null>(null)
  const [unavailableReasons, setUnavailableReasons] = useState<Record<string, string>>({})
  const [titleEdit, setTitleEdit] = useState<TitleEdit | null>(null)
  const [sessionsError, setSessionsError] = useState('')
  const [reloadSessions, setReloadSessions] = useState(0)
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null)
  const [detail, setDetail] = useState<ChatDetail | null>(null)
  const [detailReload, setDetailReload] = useState(0)
  const [detailError, setDetailError] = useState('')
  const [detailLoading, setDetailLoading] = useState(false)
  const [historyLoading, setHistoryLoading] = useState(false)
  const [historyError, setHistoryError] = useState('')
  const [syncError, setSyncError] = useState('')
  const focusHistoryAfterLoad = useRef(false)
  const [drafts, setDrafts] = useState<Record<string, DraftEntry>>({})
  // The composer's authoritative reference bookkeeping (`ReferenceLedger`):
  // the latest panel verdict per (session, kind, path, scope) — it survives
  // panel unmounts so a reference observed stale stays stale until re-added —
  // and the Server refusals of submitted references, kept in a table of their
  // own (they must not replace the panel verdict of a target the draft moved
  // on from, yet must keep the refused identity stale if it returns into the
  // draft), both bounded by MAX_REFERENCE_OBSERVATIONS, plus the reads in
  // flight, the panels' candidates and read targets. Every event is applied
  // to the ledger synchronously, in arrival order; React only renders the
  // two tables, as one snapshot.
  const ledgerRef = useRef<ReferenceLedger>({
    observations: {},
    rejections: {},
    reads: new Map(),
    candidates: new Map(),
    panelTargets: new Map(),
    seq: 0,
  })
  const [referenceTables, setReferenceTables] = useState<{
    observations: Record<string, ReferenceObservation>
    rejections: Record<string, ReferenceRejections>
  }>({ observations: {}, rejections: {} })
  const publishedTables = useRef(referenceTables)
  // Hands the ledger's tables to React as a value, never as an updater: the
  // snapshot is what the next render sees, and a publish that changes
  // neither table is skipped.
  const publishReferenceTables = useCallback(() => {
    const ledger = ledgerRef.current
    const published = publishedTables.current
    if (
      published.observations === ledger.observations &&
      published.rejections === ledger.rejections
    ) {
      return
    }
    publishedTables.current = { observations: ledger.observations, rejections: ledger.rejections }
    setReferenceTables(publishedTables.current)
  }, [])
  const [sendingKeys, setSendingKeys] = useState<Record<string, boolean>>({})
  const [feedback, setFeedback] = useState<Record<string, SubmissionFeedback>>({})
  const [interactionUi, setInteractionUi] = useState<Record<string, InteractionUiState>>({})
  const interactionInFlight = useRef(new Set<string>())
  const [stopUi, setStopUi] = useState<Record<string, StopUiState>>({})
  const { guard, canLeave } = useFileDraftGuard(draftGuard)
  const [showFiles, setShowFiles] = useState(false)
  const [showDiff, setShowDiff] = useState(false)
  const [locate, setLocate] = useState<{ parent: string; id: string }>()
  const [showDelegations, setShowDelegations] = useState(false)
  const [delegationRefreshNonce, setDelegationRefreshNonce] = useState(0)
  const epochStore = useRef<ControllerEpochStore>({
    snapshots: new Map(),
    knownChildren: new Set(),
    tombstones: new Map(),
    childrenByParent: new Map(),
  })
  const [, setEpochStoreVersion] = useState(0)
  const stopInFlight = useRef(new Set<string>())
  const pendingSubmissions = useRef(new Map<string, PendingSubmission>())
  const [notice, setNotice] = useState('')
  const composing = useRef(false)
  const draftVersionSeq = useRef(0)
  const detailEpoch = useRef(0)
  const selectionEpoch = useRef(0)
  const destination = useRef<{
    selection: number
    item: Pending & { connection_generation?: number }
    session: ChatSession
    check?: Promise<number>
  } | null>(null)
  const jump = destination.current?.selection === selectionEpoch.current ? destination.current.item : null
  const [inspection, setInspection] = useState<{ selection: number; pending: Set<string>; status?: number }>()
  const jumpChecked = inspection?.selection === selectionEpoch.current
  const treeRead = useRef<AbortController | null>(null)
  useEffect(() => () => treeRead.current?.abort(), [])
  const jumpNotice = useRef<HTMLParagraphElement>(null)
  const listRef = useRef<HTMLElement>(null)
  const focusedSelection = useRef(-1)
  const processedEventNonce = useRef(0)
  const observedSeq = useRef(0)
  useLayoutEffect(() => {
    observedSeq.current = 0
  }, [activeSessionId])
  const activePending = useRef<{ sessionId: string; events: ChatHistoryEvent[] } | null>(null)
  const activeOverflow = useRef<{ sessionId: string; seq: number } | null>(null)
  const requestRefresh = useRef<{ sessionId: string; seq: number } | null>(null)
  const listRequestSeq = useRef(0)
  const locallyConfirmedSessions = useRef<Map<string, number>>(new Map())
  const previousResync = useRef(chatResync)
  const previousConnection = useRef(connection)
  const nextDetailIncremental = useRef(false)
  const activeSessionIdRef = useRef<string | null>(null)
  activeSessionIdRef.current = activeSessionId
  const showDelegationsRef = useRef(showDelegations)
  showDelegationsRef.current = showDelegations
  const draftsRef = useRef(drafts)
  draftsRef.current = drafts
  // A refusal or panel verdict in the same batch must see the handoff to retry
  // immediately, even if React has not rendered either submission state yet.
  const feedbackRef = useRef(feedback)
  const writeFeedback = useCallback((key: string, value?: SubmissionFeedback) => {
    const current = feedbackRef.current
    if (current[key] === value) return
    const next = { ...current }
    if (value) next[key] = value
    else delete next[key]
    feedbackRef.current = next
    setFeedback(next)
  }, [])
  const detailRef = useRef<ChatDetail | null>(null)
  detailRef.current = detail
  const sessionsRef = useRef<ChatSession[] | null>(null)
  sessionsRef.current = sessions
  const environmentsRef = useRef(environments)
  environmentsRef.current = environments
  const knownInterruptCapabilities = useRef(new Map<string, boolean>())
  const composerRef = useRef<HTMLDivElement>(null)
  const archiveBannerRef = useRef<HTMLElement>(null)
  const pendingArchiveFocus = useRef<string | null>(null)
  const announcedVerification = useRef(new Set<string>())

  const invalidateControllerSnapshot = useCallback((sessionId: string, reason: string) => {
    const store = epochStore.current
    const knownChild = store.knownChildren.has(sessionId)
    const staleUnknownChild = reason === 'stale_controller_epoch'
    if (!knownChild && !staleUnknownChild) return
    store.snapshots.delete(sessionId)
    store.knownChildren.add(sessionId)
    store.tombstones.set(sessionId, reason)
    for (const [sourceSessionId, children] of store.childrenByParent) {
      if (children.has(sessionId) && activeSessionIdRef.current === sourceSessionId && showDelegationsRef.current) {
        setDelegationRefreshNonce((value) => value + 1)
        break
      }
    }
    setEpochStoreVersion((value) => value + 1)
  }, [])

  const handleDelegationSnapshot = useCallback((update: {
    sourceSessionId: string
    snapshots: ControllerSnapshot[]
    knownChildSessionIds: string[]
    invalidateChildSessionIds?: string[]
    reason?: string
  }) => {
    const store = epochStore.current
    const children = store.childrenByParent.get(update.sourceSessionId) ?? new Set<string>()
    for (const child of update.knownChildSessionIds) {
      store.knownChildren.add(child)
      children.add(child)
    }
    store.childrenByParent.set(update.sourceSessionId, children)
    for (const child of update.invalidateChildSessionIds ?? []) {
      store.snapshots.delete(child)
      if (update.reason !== 'expired') store.tombstones.set(child, update.reason ?? 'refresh_failed')
    }
    for (const snapshot of update.snapshots) {
      if (!Number.isSafeInteger(snapshot.controllerEpoch) || snapshot.controllerEpoch < 1) continue
      store.snapshots.set(snapshot.childSessionId, snapshot)
      store.tombstones.delete(snapshot.childSessionId)
    }
    setEpochStoreVersion((value) => value + 1)
  }, [])

  const expireSession = useCallback(() => {
    if (epochStore.current.snapshots.size > 0) {
      epochStore.current.snapshots.clear()
      setEpochStoreVersion((value) => value + 1)
    }
    onSessionExpired()
  }, [onSessionExpired])

  function controllerHeader(sessionId: string): { blocked: boolean; epoch?: number } {
    const store = epochStore.current
    if (!store.knownChildren.has(sessionId)) return { blocked: false }
    if (store.tombstones.has(sessionId)) return { blocked: true }
    const snapshot = store.snapshots.get(sessionId)
    if (!snapshot || !Number.isSafeInteger(snapshot.controllerEpoch) || snapshot.controllerEpoch < 1) return { blocked: true }
    return { blocked: false, epoch: snapshot.controllerEpoch }
  }

  const hasEnvironments = environments !== null && environments.length > 0
  // The Bot entry replaces the normal target selection for the new-session
  // composer. Its explicit choice bypasses the target requirement: the Bot
  // payload never carries target fields and the Server re-validates the Bot.
  const botMode = botEntry !== undefined && botEntry.mode !== 'normal'
  const botSelection =
    !activeSessionId && botEntry?.mode === 'ready' ? botEntry.selection : null
  const bindingKey = botSelection ? botSelectionBindingKey(botSelection) : targetBindingKey(target)
  const draftKey = activeSessionId ?? 'new'
  const submissionKey = activeSessionId
    ? `session:${activeSessionId}`
    : `new:${bindingKey}`
  const currentSubmissionKey = useRef(submissionKey)
  currentSubmissionKey.current = submissionKey
  const draft = drafts[draftKey]?.text ?? ''
  const draftReferences: ChatReference[] = drafts[draftKey]?.references ?? []
  const activeError = feedback[submissionKey]?.message ?? ''
  const activeRetry = feedback[submissionKey]?.retry
  const currentRetryBinding = activeSessionId ?? bindingKey
  // A re-read may restore the exact same references. Reuse the request ID
  // only for a matching uncertain or submitting record, regardless of edits.
  function matchingRetry(text: string, references: ChatReference[]) {
    return activeRetry &&
      activeRetry.text === text &&
      activeRetry.bindingKey === currentRetryBinding &&
      sameReferences(activeRetry.references, references)
      ? activeRetry
      : null
  }
  const retryForDraft = matchingRetry(draft, draftReferences)
  const staleRetry = activeRetry && !retryForDraft ? activeRetry : null
  const sending = Boolean(sendingKeys[submissionKey])
  const visibleDetail =
    detail && activeSessionId && detail.session.id === activeSessionId ? detail : null
  const activeSession =
    visibleDetail?.session ?? sessions?.find((item) => item.id === activeSessionId) ?? null
  const activeEnvironment = activeSession
    ? ((environments ?? []).find(
        (environment) => environment.id === activeSession.environment_id,
      ) ?? null)
    : null
  const activeInteractionCapabilities = visibleDetail
    ? detailInteractionCapabilities(visibleDetail, activeEnvironment)
    : null
  function stalenessOf(reference: ChatReference, tables = referenceTables) {
    const key = observationKey(
      reference.binding.session_id,
      reference.kind,
      reference.path,
      reference.diff_scope,
    )
    return referenceStaleness(reference, {
      sessionId: activeSessionId,
      environment: activeEnvironment,
      observation: tables.observations[key],
      rejections: tables.rejections[key],
    })
  }
  const draftReferenceStates = draftReferences.map(reference => ({ reference, staleness: stalenessOf(reference) }))
  const staleReferenceStates = draftReferenceStates.filter((item) => item.staleness.stale)
  const delegationResults = useMemo(
    () => parentResults(visibleDetail?.events ?? []),
    [visibleDetail?.events],
  )
  const renderChildCopy = activeSession && activeEnvironment?.status === 'online' &&
    activeEnvironment.connection_generation && activeEnvironment.connection_generation > 0
    ? renderConfirmation : undefined
  const sessionInteractions = useMemo(
    () =>
      visibleDetail
        ? reconcileInteractions(visibleDetail.interactions, visibleDetail.events)
        : [],
    [visibleDetail],
  )
  const localUnavailableReason = activeSessionId
    ? (unavailableReasons[activeSessionId] ?? null)
    : null
  const continuationUnavailableDetailCode = localUnavailableReason
    ? localUnavailableReason
    : visibleDetail
      ? detailContinuationUnavailableReason(visibleDetail)
      : null
  const continuationUnavailable = continuationUnavailableDetailCode !== null
  const needsVerification = Boolean(
    visibleDetail &&
      (visibleDetail.needs_verification ||
        visibleDetail.verification_reason !== null ||
        visibleDetail.requests.some(
          (request) => request.state === 'uncertain' || request.error === 'needs_verification',
        ) ||
        sessionInteractions.some((interaction) => interaction.state === 'uncertain') ||
        visibleDetail.events.some(isNeedsVerificationTerminal)),
  )
  const verificationReason = visibleDetail?.verification_reason ?? null
  const canManualRetry = Boolean(
    visibleDetail &&
      !continuationUnavailable &&
      connection === 'connected' &&
      !sending &&
      activeEnvironment &&
      activeEnvironment.status === 'online' &&
      typeof activeEnvironment.connection_generation === 'number' &&
      activeEnvironment.connection_generation > 0,
  )
  function manualRetryBlockedReason(): string {
    if (checking) return '正在核对会话，暂时不能重试。'
    if (continuationUnavailable) return '会话仅可只读查看，不能重试。'
    if (connection === 'connecting') return '实时连接建立中，恢复后再重试。'
    if (connection === 'reconnecting') return '实时连接已断开，恢复后再重试。'
    if (!activeEnvironment || activeEnvironment.status !== 'online')
      return '运行环境当前离线、已撤销或不可用，暂时不能重试。'
    if (
      typeof activeEnvironment.connection_generation !== 'number' ||
      activeEnvironment.connection_generation <= 0
    )
      return '暂时无法确认运行环境连接代次，暂不能重试。'
    if (sending) return '正在提交，请稍候。'
    return ''
  }
  function manualRetryRequestBlockedReason(request: ChatRequest): string {
    const base = manualRetryBlockedReason()
    if (base) return base
    if (
      request.references &&
      request.references.some(
        (reference) =>
          reference.binding.connection_generation !== activeEnvironment?.connection_generation ||
          reference.binding.session_id !== activeSessionId,
      )
    ) {
      return MANUAL_RETRY_GENERATION_REASON
    }
    return ''
  }

  const previousBindingKey = useRef(bindingKey)
  useEffect(() => {
    if (bindingKey === previousBindingKey.current) return
    previousBindingKey.current = bindingKey
    // Top target selection only affects the new-session composer. Existing
    // conversations stay bound to their own session id and persisted target.
    if (activeSessionIdRef.current === null) selectionEpoch.current += 1
  }, [bindingKey])

  // Announce a newly observed pending-verification banner once per session
  // episode via the existing composer status line instead of making the whole
  // banner a live region.
  useEffect(() => {
    if (!activeSessionId || !visibleDetail) return
    if (needsVerification) {
      if (!announcedVerification.current.has(activeSessionId)) {
        announcedVerification.current.add(activeSessionId)
        setNotice('会话结果待核对')
      }
    } else {
      announcedVerification.current.delete(activeSessionId)
      setNotice((current) => (current === '会话结果待核对' ? '' : current))
    }
  }, [activeSessionId, visibleDetail, needsVerification])

  // When a submitted continuation fails into read-only archive while focus was
  // in the composer, move focus to the archive banner's primary action instead
  // of letting it fall to document.body.
  useEffect(() => {
    const pending = pendingArchiveFocus.current
    if (!pending) return
    if (activeSessionId !== pending) {
      pendingArchiveFocus.current = null
      return
    }
    if (!visibleDetail || !continuationUnavailable) return
    pendingArchiveFocus.current = null
    archiveBannerRef.current
      ?.querySelector<HTMLButtonElement>('button')
      ?.focus({ preventScroll: true })
  }, [activeSessionId, visibleDetail, continuationUnavailable])

  // A POST, the persisted snapshot and a WSS event can arrive in any order.
  // Only the attempt still owning this request can settle its composer.
  const confirmSubmission = useCallback(
    (requestId: string, sessionId: string, text?: string, references?: ChatReference[] | null) => {
      const pending = pendingSubmissions.current.get(requestId)
      if (
        !pending ||
        (pending.sessionId && pending.sessionId !== sessionId) ||
        (text !== undefined && pending.text !== text) ||
        (references !== undefined && references !== null && !sameReferences(references, pending.references))
      )
        return
      pendingSubmissions.current.delete(requestId)
      const { submissionKey: key, bindingKey: owner, version } = pending
      const source = pending.sessionId ?? 'new'
      const entering =
        !pending.sessionId &&
        activeSessionIdRef.current === null &&
        pending.epoch === selectionEpoch.current &&
        currentSubmissionKey.current === key
      if (feedbackRef.current[key]?.requestId === requestId) writeFeedback(key)
      setDrafts((current) => {
        const entry = current[source]
        if (!entry || entry.targetKey !== owner) return current
        const next = { ...current }
        if (entry.version !== version) {
          // Carry later edits only when following this send into its new session.
          if (!entering || current[sessionId]) return current
          next[sessionId] = { ...entry, targetKey: sessionId }
        }
        delete next[source]
        return next
      })
      return { pending, entering }
    },
    [writeFeedback],
  )

  /** Evaluate each eviction against the current ledger, rendered drafts and synchronous feedback. */
  const protectionNow = useCallback(
    () => referenceProtection(ledgerRef.current, draftsRef.current, feedbackRef.current),
    [],
  )

  /**
   * Registers a panel read of `target` as in flight and hands the panel its
   * handle: the token orders the read's verdict against Server refusals of
   * the target, and `end` unregisters it. One entry per target: a read that
   * begins while an older one of the same target is still registered
   * replaces it (the panels end superseded reads themselves, this only
   * keeps the registry bounded). From here on the panel of `target.kind` is
   * reading this target, which protects the target's records in both tables
   * until the panel reads another one.
   */
  const beginReferenceRead = useCallback((target: ReferenceTargetEntry): ReferenceRead => {
    const ledger = ledgerRef.current
    const key = observationKey(target.sessionId, target.kind, target.path, target.diffScope)
    ledger.seq += 1
    const entry = { token: ledger.seq, overtaken: false }
    ledger.reads.set(key, entry)
    ledger.panelTargets.set(target.kind, key)
    return {
      token: entry.token,
      end: () => {
        if (ledger.reads.get(key) === entry) ledger.reads.delete(key)
      },
    }
  }, [])

  const observeReference = useCallback(
    (observation: ReferenceObservation, readToken?: number) => {
      const ledger = ledgerRef.current
      const key = observationKey(
        observation.sessionId,
        observation.kind,
        observation.path,
        observation.diffScope,
      )
      // The read this verdict belongs to, if it is still registered. Its
      // verdict settles it. Panels report a verdict before ending their
      // read, so a read still in flight here is this verdict's.
      const read = readToken === undefined ? undefined : ledger.reads.get(key)
      const inFlight = read !== undefined && read.token === readToken
      // A read that lost a refusal to eviction (see `overtakenReferenceReads`)
      // still tells what the target held, but cannot vouch for that digest
      // against the refusals recorded while it was in flight: the digest is
      // kept as overtaken (references with it stay stale until a fresh read)
      // and the verdict lifts no refusal.
      const overtaken = inFlight && read.overtaken
      if (inFlight) ledger.reads.delete(key)
      // The verdict remembers the read it came from, so that a refusal of the
      // target evicted later — the read has ended, its candidate may not even
      // be registered yet — can still tell whether it overtook this read.
      let verdict = observation
      if (observation.status === 'usable' && readToken !== undefined) {
        verdict = { ...observation, readToken }
        if (overtaken) verdict = { ...verdict, overtaken: true }
      }
      // Protection is evaluated per write against the latest rendered drafts
      // and the ledger: a reference the user has removed since is no longer
      // protected, one just added is; the target of the panel's latest read
      // is, from the moment that read began.
      const { targets } = protectionNow()
      ledger.observations = applyReferenceObservation(ledger.observations, verdict, targets)
      // A panel verdict is the user's re-verification of the target only for
      // the refusals that already existed when its read started, even when
      // the verdict itself is unchanged (which leaves the table object as
      // is). Refusals recorded while that read was in flight are about a
      // submission the read never saw, so they stay; a verdict without a
      // token (a panel that reports a verdict without reading the target)
      // or from an overtaken read clears nothing.
      if (readToken !== undefined && !overtaken) {
        ledger.rejections = clearReferenceRejections(ledger.rejections, key, readToken)
      }
      publishReferenceTables()
    },
    [protectionNow, publishReferenceTables],
  )

  const recordReferenceRejection = useCallback(
    (rejection: ReferenceTargetEntry & { identity: string; reason: string }) => {
      const ledger = ledgerRef.current
      // Protection is evaluated at eviction time against the latest rendered
      // drafts, the restorable submissions and the panels' candidates and
      // read targets: the target (outer bound) and the full identities
      // (inner bound) something still depends on.
      const { targets, identities } = protectionNow()
      // Stamped with the counter as it is now: the write below happens at
      // once, so the record is ordered against exactly the reads that began
      // before this moment.
      const stamped = { ...rejection, readToken: ledger.seq }
      const previous = ledger.rejections
      const next = applyReferenceRejection(previous, stamped, targets, identities)
      if (next === previous) return
      const evicted = evictedReferenceRejections(previous, next, stamped)
      // Evicting a refusal that arrived while a read of the same target is in
      // flight overtakes that read: its late verdict will be stored as
      // overtaken and lift nothing. Marking is idempotent; a read that
      // already ended is no longer registered.
      for (const key of overtakenReferenceTargets(evicted, ledger.reads)) {
        const read = ledger.reads.get(key)
        if (read) read.overtaken = true
      }
      // ... and so does one that arrived no earlier than a read whose verdict
      // is already stored: that verdict is flagged overtaken in place, before
      // the panel has had a chance to register the candidate built from it.
      ledger.observations = overtakeReferenceObservations(ledger.observations, evicted)
      ledger.rejections = next
      publishReferenceTables()
    },
    [protectionNow, publishReferenceTables],
  )

  // Panels report the reference they currently offer to add (null when none),
  // so its refusal is protected from eviction like a draft's; at most one
  // entry per panel kind is kept and unmounting clears it.
  const noteReferenceCandidate = useCallback(
    (kind: ReferenceKind, candidate: ChatReference | null) => {
      const candidates = ledgerRef.current.candidates
      if (candidate) candidates.set(kind, candidate)
      else candidates.delete(kind)
    },
    [],
  )
  const noteFileCandidate = useCallback(
    (candidate: ChatReference | null) => noteReferenceCandidate('file', candidate),
    [noteReferenceCandidate],
  )
  const noteDiffCandidate = useCallback(
    (candidate: ChatReference | null) => noteReferenceCandidate('diff', candidate),
    [noteReferenceCandidate],
  )

  // References are added only inside an existing session (the Server rejects
  // non-empty references for new sessions with 409), and a late callback from
  // another session is dropped rather than attached to the current draft.
  // Adding, updating or removing a reference is a draft edit: it bumps the
  // version so an in-flight submission cannot clear the newer draft.
  const addDraftReference = useCallback((reference: ChatReference) => {
    const sessionId = activeSessionIdRef.current
    if (!sessionId || reference.binding.session_id !== sessionId) return
    const references = draftsRef.current[sessionId]?.references ?? []
    const target = referenceTargetKey(reference)
    const existing = references.find((item) => referenceTargetKey(item) === target)
    if (existing) {
      // Exact duplicate: the Server rejects repeated logical targets.
      if (referenceIdentity(existing) === referenceIdentity(reference)) return
    } else if (references.length >= MAX_DRAFT_REFERENCES) {
      setNotice(`最多加入 ${MAX_DRAFT_REFERENCES} 条引用，请先移除不再需要的引用。`)
      return
    }
    draftVersionSeq.current += 1
    const version = draftVersionSeq.current
    const nextReferences = existing
      ? references.map((item) => (referenceTargetKey(item) === target ? reference : item))
      : [...references, reference]
    setDrafts((current) => ({
      ...current,
      [sessionId]: {
        text: current[sessionId]?.text ?? '',
        version,
        targetKey: current[sessionId]?.targetKey ?? sessionId,
        references: nextReferences,
      },
    }))
    setNotice(
      `${existing ? '已更新' : '已加入'}草稿引用：${referenceLabel(reference)}`,
    )
  }, [])

  const removeDraftReference = useCallback((target: string) => {
    const sessionId = activeSessionIdRef.current
    if (!sessionId) return
    const references = draftsRef.current[sessionId]?.references ?? []
    if (!references.some((item) => referenceTargetKey(item) === target)) return
    draftVersionSeq.current += 1
    const version = draftVersionSeq.current
    const nextReferences = references.filter((item) => referenceTargetKey(item) !== target)
    setDrafts((current) =>
      current[sessionId]
        ? { ...current, [sessionId]: { ...current[sessionId]!, version, references: nextReferences } }
        : current,
    )
    setNotice('已移除草稿引用。')
  }, [])

  const draftReferenceStatus = useCallback(
    (candidate: ChatReference): 'absent' | 'added' | 'changed' => {
      const target = referenceTargetKey(candidate)
      const existing = draftReferences.find((item) => referenceTargetKey(item) === target)
      if (!existing) return 'absent'
      return referenceIdentity(existing) === referenceIdentity(candidate) ? 'added' : 'changed'
    },
    [draftReferences],
  )

  const fetchIncrementalEvents = useCallback(
    async (
      sessionId: string,
      sinceSeq: number,
      epoch: number,
    ): Promise<
      | { kind: 'ok'; events: ChatHistoryEvent[]; latestSeq: number; lastSeq: number }
      | { kind: 'unsupported' }
      | { kind: 'failed' }
      | { kind: 'expired' }
    > => {
      let cursor = sinceSeq
      let latestSeq = 0
      let lastSeq = sinceSeq
      const collected: ChatHistoryEvent[] = []
      try {
        while (true) {
          const response = await fetch(
            `/api/sessions/${encodeURIComponent(sessionId)}/events?after_seq=${cursor}&limit=${EVENTS_PAGE_LIMIT}`,
            { credentials: 'same-origin' },
          )
          if (epoch !== detailEpoch.current) return { kind: 'failed' }
          if (response.status === 401) {
            expireSession()
            return { kind: 'expired' }
          }
          if (response.status === 404) return { kind: 'unsupported' }
          if (!response.ok) return { kind: 'failed' }
          const data: unknown = await response.json()
          if (epoch !== detailEpoch.current) return { kind: 'failed' }
          const page = parseEventPage(data)
          if (!page) return { kind: 'failed' }
          // Verified terminals can replace an older sequence. Prove coverage
          // using the actual page tail, never advance on cursor metadata alone.
          const tail = Math.max(cursor, page.events.at(-1)?.seq ?? 0)
          if (page.last_seq > tail) {
            return { kind: 'failed' }
          }
          collected.push(...page.events.filter((event) => event.seq > cursor))
          latestSeq = Math.max(latestSeq, page.latest_seq)
          lastSeq = tail
          if (!page.has_more) {
            if (tail < latestSeq) return { kind: 'failed' }
            break
          }
          if (tail <= cursor || page.next_cursor !== tail) return { kind: 'failed' }
          cursor = tail
        }
        return { kind: 'ok', events: collected, latestSeq, lastSeq }
      } catch {
        return { kind: 'failed' }
      }
    },
    [expireSession],
  )

  const loadOlderPages = useCallback(
    async (
      sessionId: string,
      epoch: number,
      startCursor: number,
      maxPages = MAX_OLDER_PAGES_PER_BATCH,
    ) => {
      setHistoryLoading(true)
      let cursor = startCursor
      let failed = false
      let pages = 0
      try {
        while (pages < maxPages) {
          const response = await fetch(
            `/api/sessions/${encodeURIComponent(sessionId)}/events?before_seq=${cursor}&limit=${EVENTS_PAGE_LIMIT}`,
            { credentials: 'same-origin' },
          )
          if (epoch !== detailEpoch.current) return
          if (response.status === 401) {
            expireSession()
            return
          }
          if (!response.ok) {
            failed = true
            break
          }
          const data: unknown = await response.json()
          if (epoch !== detailEpoch.current) return
          const page = parseEventPage(data)
          if (!page) {
            failed = true
            break
          }
          const nextCursor =
            page.has_more && page.events.length > 0
              ? (page.next_cursor ?? page.events[0]!.seq)
              : null
          const done = nextCursor === null || nextCursor >= cursor
          const current = detailRef.current
          if (!current || current.session.id !== sessionId) return
          const merged = mergeDetailEvents(current, page.events, page.latest_seq, current.last_seq)
          const nextDetail: ChatDetail = {
            ...current,
            ...merged,
            has_more: !done,
            next_cursor: done ? null : nextCursor,
            history_complete: done,
          }
          setHistoryError('')
          detailRef.current = nextDetail
          setDetail(nextDetail)
          pages += 1
          if (done || pages >= maxPages) break
          cursor = nextCursor!
        }
        if (failed && epoch === detailEpoch.current) {
          setHistoryError('无法加载更早历史，请稍后重试。')
        }
      } catch {
        if (epoch === detailEpoch.current) {
          setHistoryError('无法加载更早历史，请稍后重试。')
        }
      } finally {
        if (epoch === detailEpoch.current) setHistoryLoading(false)
      }
    },
    [expireSession],
  )

  const loadSessionDetail = useCallback(
    async (sessionId: string, mode: 'snapshot' | 'incremental' | 'recovery') => {
      const selection = selectionEpoch.current
      const recovering = mode === 'recovery'
      const incrementalRequested = mode !== 'snapshot'
      const epoch = ++detailEpoch.current
      const existingAtStart =
        detailRef.current?.session.id === sessionId ? detailRef.current : null
      const sinceSeq = existingAtStart?.last_seq ?? 0
      if (!existingAtStart) {
        setSyncError('')
        focusHistoryAfterLoad.current = false
      }
      setDetailLoading(true)
      setDetailError('')
      setHistoryError('')
      setHistoryLoading(false)
      let syncResolved = false
      try {
        treeRead.current?.abort()
        const selected = destination.current?.selection === selection ? destination.current : null
        const item = selected?.item
        const status = selected?.check ? await selected.check : undefined
        if (epoch !== detailEpoch.current || selectionEpoch.current !== selection) return
        if (status === 401) {
          expireSession()
          return
        }
        const controller = new AbortController()
        treeRead.current = controller
        const child = item?.delegation_id ? await readPendingChild(sessionId, item, controller.signal) : null
        if (controller.signal.aborted || epoch !== detailEpoch.current) return
        if (child === 'expired') {
          expireSession()
          return
        }
        let incremental: {
          events: ChatHistoryEvent[]
          latestSeq: number
          lastSeq: number
        } | null = null
        const response = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}`, {
          credentials: 'same-origin',
        })
        if (epoch !== detailEpoch.current) return
        if (response.status === 401) {
          expireSession()
          return
        }
        if (!response.ok) {
          setDetailError(selected?.check && (response.status === 403 || response.status === 404)
            ? '会话不存在或无权访问，请返回会话列表。' : '无法加载会话历史，请稍后重试。')
          return
        }
        const data: unknown = await response.json()
        if (epoch !== detailEpoch.current) return
        const parsedRaw = parseDetail(data, recovering)
        if (!parsedRaw || parsedRaw.session.id !== sessionId) {
          setDetailError('会话历史格式无效，已停止使用该响应。')
          return
        }
        if (incrementalRequested && existingAtStart) {
          const result = await fetchIncrementalEvents(sessionId, sinceSeq, epoch)
          if (result.kind === 'expired') return
          if (epoch !== detailEpoch.current) return
          if (result.kind === 'ok' && result.lastSeq >= parsedRaw.latest_seq) {
            incremental = {
              events: result.events,
              latestSeq: result.latestSeq,
              lastSeq: result.lastSeq,
            }
            syncResolved = true
          } else if (result.kind === 'unsupported') {
            // Older servers may lack a cursor endpoint. Only rely on a
            // contiguous snapshot when opening writes after a suspension.
            syncResolved = !recovering || parsedRaw.latest_seq <= sinceSeq ||
              (parsedRaw.events[0]?.seq ?? Infinity) <= sinceSeq + 1
          }
          if (!syncResolved) {
            setSyncError('无法补齐缺失的会话事件，请稍后重试。')
            if (recovering) return false
          }
        }
        const environmentId = parsedRaw.session.environment_id
        const sessionEnvironment = (environmentsRef.current ?? []).find(
          (environment) => environment.id === environmentId,
        )
        const environmentAvailable = environmentCapabilitiesAvailable(sessionEnvironment)
        // A projection bound to another connection generation fails closed to
        // unknown until the current generation is authoritatively confirmed.
        const parsed =
          parsedRaw.capability_matrix?.projection &&
          !detailCapabilityMatrixTrusted(parsedRaw, sessionEnvironment)
            ? {
                ...parsedRaw,
                supports_interrupt: false,
                interrupt_capability: 'unknown' as const,
              }
            : parsedRaw
        const hasInterruptCapabilityState = parsed.interrupt_capability !== null
        // New Servers explicitly distinguish unknown from unsupported. Older
        // Servers retain the previous online + current-generation fallback.
        const interruptCapabilityAuthoritative =
          environmentAvailable && parsed.interrupt_capability !== 'unknown'
        const confirmedInterruptSupport = hasInterruptCapabilityState
          ? parsed.interrupt_capability === 'supported'
          : parsed.supports_interrupt
        if (interruptCapabilityAuthoritative) {
          knownInterruptCapabilities.current.set(sessionId, confirmedInterruptSupport)
        }
        const snapshot =
          !interruptCapabilityAuthoritative &&
          knownInterruptCapabilities.current.get(sessionId) === true &&
          !parsed.supports_interrupt
            ? { ...parsed, supports_interrupt: true }
            : parsed
        if (snapshot.continuation_known) {
          setUnavailableReasons((current) => {
            const local = current[sessionId]
            if (!local) return current
            const resolvedPersisted =
              snapshot.continuation_available &&
              !snapshot.continuation_unavailable_reason &&
              isContinuationUnavailableCode(local)
            const authoritativeFailure =
              !snapshot.continuation_available &&
              snapshot.continuation_unavailable_reason !== null
            if (!resolvedPersisted && !authoritativeFailure) return current
            const next = { ...current }
            delete next[sessionId]
            return next
          })
        }
        const source = snapshot.initialDelegation
        const verified = child && isRecord(data) && data.is_delegation_child === true &&
          (!source || (source.delegation_id === child.delegation_id &&
            source.request_id === child.child_request_id && source.parent_session_id === child.parent_session_id)) &&
          Object.entries(child.target_snapshot).every(([key, value]) =>
            snapshot.session[key as keyof ChatSession] === value)
        // A refreshed snapshot is authoritative: transient blocks (for example
        // a 409 without a final state) clear once the interaction is still pending.
        setInteractionUi((current) => {
          let changed = false
          const next = { ...current }
          const prefix = `${sessionId}::`
          for (const [key, entry] of Object.entries(current)) {
            if (!key.startsWith(prefix) || !entry.blocked) continue
            const newerControl = verified && entry.rejectedEpoch !== undefined &&
              child.controller_epoch > entry.rejectedEpoch
            if (entry.blockedPermanent && !newerControl) continue
            const interactionId = key.slice(prefix.length)
            const fresh = snapshot.interactions.find(
              (item) => item.interaction_id === interactionId,
            )
            if (fresh && fresh.state === 'pending') {
              next[key] = newerControl
                ? { ...entry, blocked: false, blockedReason: '', blockedPermanent: false, rejectedEpoch: undefined, error: '' }
                : { ...entry, blocked: false, blockedReason: '' }
              changed = true
            }
          }
          return changed ? next : current
        })
        for (const request of snapshot.requests) {
          if (request.state === 'accepted' && request.session_id === sessionId) {
            confirmSubmission(request.request_id, sessionId, request.text, request.references)
          }
        }
        const base =
          detailRef.current?.session.id === sessionId ? detailRef.current : existingAtStart
        let nextDetail = base
          ? mergeDetailSnapshot(base, snapshot, interruptCapabilityAuthoritative)
          : snapshot
        if (incremental) {
          nextDetail = {
            ...nextDetail,
            ...mergeDetailEvents(
              nextDetail,
              incremental.events,
              incremental.latestSeq,
              incremental.lastSeq,
            ),
          }
        }
        detailRef.current = nextDetail
        setDetail(nextDetail)
        if (item && destination.current?.selection === selection) {
          if (item.delegation_id) {
            handleDelegationSnapshot({
              sourceSessionId: item.parent_session_id, knownChildSessionIds: [sessionId],
              invalidateChildSessionIds: verified ? [] : [sessionId],
              snapshots: verified ? [{
                delegationId: child.delegation_id, childSessionId: sessionId,
                controllerKind: child.controller_kind, controllerId: child.controller_id,
                controllerEpoch: child.controller_epoch,
              }] : [],
            })
          }
          // Merging history preserves earlier events, including prompts that no
          // longer have a corresponding actionable record in this snapshot.
          const pending = snapshot.interactions.filter((item) =>
            item.request_id === snapshot.active_request_id && item.state === 'pending' &&
            item.environment_id === environmentId && item.connection_generation === sessionEnvironment?.connection_generation &&
            snapshot.requests.some((request) => request.request_id === item.request_id &&
              request.session_id === sessionId && request.state === 'accepted'),
          )
          setInspection({ selection, status, pending: new Set(pending.map((item) => item.interaction_id)) })
        }
        // Clear a previous incremental sync error only after the detail
        // snapshot parsed and merged successfully; a failed detail refresh
        // must keep the error entry and retry affordance visible.
        if (syncResolved) setSyncError('')
        if (
          nextDetail.has_more &&
          nextDetail.next_cursor !== null &&
          !nextDetail.history_complete
        ) {
          // Do not hold first-page loading open while older pages backfill;
          // epoch guards still cancel stale batches on session switches.
          void loadOlderPages(sessionId, epoch, nextDetail.next_cursor)
        }
        return true
      } catch {
        if (epoch === detailEpoch.current) {
          setDetailError('无法连接服务器，加载会话历史失败，请稍后重试。')
        }
      } finally {
        if (epoch === detailEpoch.current) setDetailLoading(false)
      }
    },
    [expireSession, confirmSubmission, fetchIncrementalEvents, loadOlderPages, handleDelegationSnapshot],
  )

  const invalidateDetail = useCallback(() => {
    treeRead.current?.abort()
    detailEpoch.current += 1
    focusHistoryAfterLoad.current = false
    setDetailLoading(false)
    setHistoryLoading(false)
  }, [])

  const refreshDetail = useCallback(async () => {
    if (!activeSessionId) return 'ready'
    if (!(await loadSessionDetail(activeSessionId, 'recovery'))) return 'failed'
    const latest = detailRef.current
    if (latest?.session.id !== activeSessionId) return 'failed'
    // The persisted cursor already accounts for replaced terminals (ADR-0020).
    // Only check continuity above it. Never advance that cursor from live frames.
    let through = latest.last_seq
    if (through < observedSeq.current) {
      for (const event of latest.events) {
        if (event.seq === through + 1) through = event.seq
      }
    }
    return through < observedSeq.current ? 'behind' : 'ready'
  }, [activeSessionId, loadSessionDetail])
  const recovery = useChatRecovery(
    selectionEpoch.current,
    connection,
    handshakeFailures,
    revalidate,
    invalidateDetail,
    refreshDetail,
  )
  const checking = recovery.phase !== 'ready'

  const startNewSession = useCallback(() => {
    if (!canLeave()) return false
    selectionEpoch.current += 1
    setNotice('')
    setShowFiles(false)
    setShowDiff(false)
    setShowDelegations(false)
    setActiveSessionId(null)
    setDetail(null)
    setDetailError('')
    setSyncError('')
    focusHistoryAfterLoad.current = false
    setDetailReload((value) => value + 1)
    return true
  }, [canLeave])

  const readSessions = useCallback(async (signal: AbortSignal) => {
    const response = await fetch('/api/sessions', { credentials: 'same-origin', signal })
    signal.throwIfAborted()
    if (response.status === 401) {
      expireSession()
      return null
    }
    if (!response.ok) return null
    const data: unknown = await response.json()
    signal.throwIfAborted()
    const snapshot = sessionSummaryFromJson(data)
    return isRecord(data) && Array.isArray(data.sessions) && snapshot.length === data.sessions.length
      ? snapshot : null
  }, [expireSession])

  useEffect(() => {
    if (!hasEnvironments) {
      setSessions([])
      return
    }
    const controller = new AbortController()
    const startedSeq = ++listRequestSeq.current
    setSessionsError('')
    async function loadSessions() {
      try {
        const snapshot = await readSessions(controller.signal)
        if (controller.signal.aborted) return
        if (!snapshot) {
          setSessionsError('无法加载会话列表，请稍后重试。')
          return
        }
        const activeId = activeSessionIdRef.current
        if (
          activeId &&
          !snapshot.some((session) => session.id === activeId) &&
          (locallyConfirmedSessions.current.get(activeId) ?? -1) < startedSeq
        ) {
          // A failed first request can leave a detail page without a native
          // context. Return to the original draft, never continue that session.
          if (!startNewSession()) return
        }
        setSessions((current) =>
          mergeSessionLists(current, snapshot, startedSeq, locallyConfirmedSessions.current),
        )
      } catch {
        if (!controller.signal.aborted) setSessionsError('无法连接服务器，加载会话列表失败，请稍后重试。')
      }
    }
    void loadSessions()
    return () => controller.abort()
  }, [hasEnvironments, reloadSessions, readSessions, startNewSession])

  const activity = useSessionActivity(
    hasEnvironments && recovery.accountReady && connection !== 'reconnecting',
    expireSession, sessions, environments,
  )
  const wasManagingBots = useRef(managingBots)
  useLayoutEffect(() => {
    // Chat stays mounted behind Bot management. Invalidate pre-edit reads before revealing it.
    if (wasManagingBots.current && !managingBots) activity.refresh()
    wasManagingBots.current = managingBots
  }, [managingBots, activity.refresh])
  usePendingReminders(activity, remind)
  const { byId, missing, phase } = activity
  const patchInbox = usePatchInbox(recovery.accountReady && connection === 'connected' ? patchTrial : undefined, csrfToken, byId)
  // A Daemon reconnect can rebind a pending interaction without a chat event.
  // A fresh inbox snapshot triggers at most one detail read for the open card.
  const checkedActivity = useRef<typeof byId | null>(null)
  useEffect(() => {
    if (phase !== 'ready' || checkedActivity.current === byId || !visibleDetail ||
        detailLoading || activeEnvironment?.status !== 'online') return
    checkedActivity.current = byId
    const pending = byId.get(visibleDetail.session.id)?.pending
    if (pending?.some((item) => visibleDetail.interactions.some((interaction) =>
      interaction.interaction_id === item.interaction_id && interaction.state === 'pending' &&
      (interaction.connection_generation !== activeEnvironment.connection_generation ||
        !activeInteractionCapabilities?.includes(item.kind)),
    ))) {
      nextDetailIncremental.current = true
      setDetailReload((value) => value + 1)
    }
  }, [phase, byId, visibleDetail, detailLoading, activeEnvironment, activeInteractionCapabilities])

  const [supplementFailed, setSupplementFailed] = useState(false)
  useEffect(() => {
    setSupplementFailed(false)
    if (!missing || phase !== 'ready') return
    // One additive pass per activity snapshot. A partial directory must never
    // evict the current selection or turn this lookup into a retry loop.
    const controller = new AbortController()
    const { signal } = controller
    const startedSeq = listRequestSeq.current
    async function supplement() {
      try {
        const snapshot = await readSessions(signal)
        if (signal.aborted || startedSeq !== listRequestSeq.current) return
        if (!snapshot) {
          setSupplementFailed(true)
          return
        }
        // Protect only new IDs from older in-flight lists. The next
        // authoritative read has a higher sequence and may remove them.
        const known = new Set(sessionsRef.current?.map((session) => session.id))
        const additions = snapshot.filter(({ id }) => byId.has(id) && !known.has(id))
        for (const { id } of additions) locallyConfirmedSessions.current.set(id, startedSeq)
        setSessions((current) => {
          if (!current) return current
          const merged = new Map(current.map((session) => [session.id, session]))
          for (const session of additions) {
            if (!merged.has(session.id)) merged.set(session.id, session)
          }
          return Array.from(merged.values())
        })
      } catch {
        if (!signal.aborted && startedSeq === listRequestSeq.current) setSupplementFailed(true)
      }
    }
    void supplement()
    return () => controller.abort()
  }, [byId, missing, phase, readSessions])
  function updateOrganization(id: string, organization: SessionOrganization) {
    setSessions((current) => current && current.map((session) =>
      session.id === id && (session.organization?.revision ?? -1) < organization.revision
        ? { ...session, organization } : session,
    ))
  }

  const [saving, setSaving] = useState<{ id: string; field: 'pinned' | 'archived' } | null>(null)
  const [flagError, setFlagError] = useState('')
  const flagRequest = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => flagRequest.current?.abort(), [])

  async function toggleFlag({ id, organization }: ChatSession, field: 'pinned' | 'archived') {
    if (flagRequest.current || organization?.[field] === undefined) return
    const value = !organization[field]
    const label = field === 'archived' ? '归档' : '置顶'
    const controller = new AbortController()
    flagRequest.current = controller
    setSaving({ id, field })
    setFlagError('')
    try {
      const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(30_000)])
      const response = await fetch('/api/sessions/' + encodeURIComponent(id) + '/' + field, {
        method: 'POST', credentials: 'same-origin', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ [field]: value, expected_revision: organization.revision }),
      })
      signal.throwIfAborted()
      if (response.status === 401) return expireSession()
      if (response.status === 403) return setFlagError(label + '操作未获授权，请重新登录。')
      if (response.status === 409) {
        const conflict = await readJsonBody(response)
        if (field === 'archived') activity.refresh()
        if (isRecord(conflict) && conflict.error === 'session_not_ended') {
          return setFlagError('会话状态已变化，仅已结束的会话可以归档。')
        }
        const latest = (await readSessions(signal))?.find((s) => s.id === id)?.organization
        if (latest) updateOrganization(id, latest)
        return setFlagError(latest ? '会话已在别处更新，请核对后再操作。' : '会话已在别处更新，请刷新后重新核对。')
      }
      const saved = await readJsonBody(response)
      if (!response.ok || !isRecord(saved) || saved[field] !== value || saved.revision !== organization.revision + 1) {
        return setFlagError('无法确认' + label + '状态，请刷新后核对。')
      }
      updateOrganization(id, { ...organization, [field]: value, revision: saved.revision })
    } catch {
      setFlagError('无法连接服务器，请刷新后核对' + label + '状态。')
    } finally {
      flagRequest.current = null
      setSaving(null)
    }
  }

  const sessionFilter = useSessionFilter(sessions, expireSession, activity)

  // Register every queued WSS event in order; a render batch can contain more
  // than one delta/tool/terminal frame and none may be dropped. Only the active
  // session keeps event payloads; unopened sessions reload from history when opened.
  useEffect(() => {
    if (chatEvents.length === 0) return
    let progressed = false
    let activeId = activeSessionIdRef.current
    let interactionResolvedForActive = false
    let recoverySyncForActive = false
    let recoverySessionsChanged = false
    const activeBatches = new Map<string, ChatHistoryEvent[]>()
    for (const message of chatEvents) {
      if (message.nonce <= processedEventNonce.current) continue
      processedEventNonce.current = message.nonce
      progressed = true
      const data = message.data
      if (!isRecord(data) || data.type !== 'chat_event') continue
      const sessionId = typeof data.session_id === 'string' ? data.session_id : null
      const requestId = typeof data.request_id === 'string' ? data.request_id : null
      const seq = typeof data.seq === 'number' ? data.seq : null
      if (!sessionId || !requestId || seq === null) continue
      const confirmation = confirmSubmission(requestId, sessionId)
      if (confirmation && !confirmation.pending.sessionId) {
        setReloadSessions((value) => value + 1)
        if (confirmation.entering) {
          activeId = sessionId
          setActiveSessionId(sessionId)
        }
      }
      if (
        confirmation &&
        activeId === sessionId &&
        detailRef.current?.session.id === sessionId
      ) {
        // A local submission may not be in history yet. Its text is already
        // known and the persisted event proves acceptance even if GET fails.
        const accepted: ChatRequest = {
          request_id: requestId,
          session_id: sessionId,
          text: confirmation.pending.text,
          references: confirmation.pending.references,
          state: 'accepted',
          error: null,
        }
        setDetail((current) =>
          current?.session.id === sessionId
            ? { ...current, requests: upsertRequest(current.requests, accepted) }
            : current,
        )
        setDetailReload((value) => value + 1)
      }
      const incomingEvent = data.event
      const nonConservativeTerminal =
        isRecord(incomingEvent) &&
        incomingEvent.kind === 'terminal' &&
        typeof incomingEvent.status === 'string' &&
        !(incomingEvent.status === 'incomplete' && incomingEvent.error === 'needs_verification')
      if (nonConservativeTerminal) {
        const currentDetail = detailRef.current
        const detailForSession =
          currentDetail?.session.id === sessionId ? currentDetail : null
        const hadConservativeTerminal = Boolean(
          detailForSession?.events.some(
            (item) => item.request_id === requestId && isNeedsVerificationTerminal(item),
          ),
        )
        const sessionPendingVerification = Boolean(
          (detailForSession &&
            (detailForSession.needs_verification ||
              detailForSession.verification_reason !== null ||
              detailForSession.session.needs_verification)) ||
            sessionsRef.current?.some(
              (item) => item.id === sessionId && item.needs_verification,
            ),
        )
        if (hadConservativeTerminal || sessionPendingVerification) {
          recoverySessionsChanged = true
          if (sessionId === activeId) recoverySyncForActive = true
        }
      }
      const entry: ChatHistoryEvent = { request_id: requestId, seq, event: incomingEvent }
      if (sessionId === activeId) {
        observedSeq.current = Math.max(observedSeq.current, seq)
        const batch = activeBatches.get(sessionId) ?? []
        if (!batch.some((item) => item.seq === seq)) batch.push(entry)
        activeBatches.set(sessionId, batch)
        if (
          isRecord(incomingEvent) &&
          incomingEvent.kind === 'interaction_resolved' &&
          detailRef.current?.session.id === sessionId
        ) {
          interactionResolvedForActive = true
        }
      }
    }
    if (interactionResolvedForActive) setDetailReload((value) => value + 1)
    if (recoverySessionsChanged) setReloadSessions((value) => value + 1)
    if (recoverySyncForActive) setDetailReload((value) => value + 1)
    if (activeId && activeBatches.has(activeId)) {
      const batch = activeBatches.get(activeId)!
      if (detailRef.current?.session.id !== activeId) {
        const existing =
          activePending.current?.sessionId === activeId ? activePending.current.events : []
        const merged = mergeEvents(existing, batch)
        const encoder = new TextEncoder()
        const bytes = merged.reduce(
          (sum, item) => sum + encoder.encode(JSON.stringify(item)).length,
          0,
        )
        if (merged.length > MAX_ACTIVE_PENDING_EVENTS || bytes > MAX_ACTIVE_PENDING_BYTES) {
          const latest = merged[merged.length - 1]?.seq ?? 0
          activePending.current = null
          activeOverflow.current = { sessionId: activeId, seq: latest }
        } else {
          activePending.current = { sessionId: activeId, events: merged }
        }
      }
      setDetail((existing) => {
        if (!existing || existing.session.id !== activeId) return existing
        return { ...existing, events: mergeEvents(existing.events, batch) }
      })
    }
    if (progressed) {
      activity.refresh()
      onChatEventsConsumed?.(processedEventNonce.current)
    }
  }, [chatEvents, onChatEventsConsumed, confirmSubmission])

  // An event can already be in a snapshot whose request is stale. Reconcile
  // every known event, including those deduplicated during the first load.
  useEffect(() => {
    if (!detail || detail.session.id !== activeSessionId) {
      requestRefresh.current = null
      return
    }
    const pending = activePending.current
    const buffered = pending?.sessionId === activeSessionId ? pending.events : []
    activePending.current = null
    const events = buffered.length ? mergeEvents(buffered, detail.events) : detail.events
    const requests = new Map(detail.requests.map((item) => [item.request_id, item]))
    const executed = new Set<string>()
    let staleSeq = 0
    for (const event of events) {
      const request = requests.get(event.request_id)
      if (request && request.state !== 'submitting' && request.state !== 'uncertain') continue
      staleSeq = Math.max(staleSeq, event.seq)
      if (request) {
        executed.add(event.request_id)
        confirmSubmission(event.request_id, activeSessionId, request.text, request.references)
      }
    }
    if (buffered.length || executed.size) {
      setDetail((current) => {
        if (!current || current.session.id !== activeSessionId) return current
        return {
          ...current,
          events: buffered.length ? mergeEvents(buffered, current.events) : current.events,
          requests: current.requests.map((item) =>
            executed.has(item.request_id) && item.state !== 'failed'
              ? { ...item, state: 'accepted', error: null }
              : item,
          ),
        }
      })
    }
    // A permanently missing request must not cause an unbounded GET loop.
    const previous = requestRefresh.current
    if (staleSeq && (previous?.sessionId !== activeSessionId || staleSeq > previous.seq)) {
      requestRefresh.current = { sessionId: activeSessionId, seq: staleSeq }
      setDetailReload((value) => value + 1)
    }
    const overflow = activeOverflow.current
    if (overflow && overflow.sessionId === detail.session.id) {
      const maxSeq = detail.events.reduce((max, item) => Math.max(max, item.seq), 0)
      activeOverflow.current = null
      if (maxSeq < overflow.seq) {
        setDetailReload((value) => value + 1)
      }
    }
  }, [activeSessionId, detail, confirmSubmission])

  useEffect(() => {
    if (chatResync === previousResync.current) return
    previousResync.current = chatResync
    if (!revalidate || !activeSessionIdRef.current) activity.refresh()
    if (activeSessionIdRef.current) {
      if (revalidate) {
        if (!recovery.deferRefresh()) void recovery.recover()
        return
      }
      nextDetailIncremental.current = true
      setDetailReload((value) => value + 1)
      setNotice('实时事件存在缺口，已重新加载当前会话历史。')
      if (showDelegationsRef.current) {
        setDelegationRefreshNonce((value) => value + 1)
      }
    }
  }, [chatResync])

  useEffect(() => {
    const previous = previousConnection.current
    previousConnection.current = connection
    if (connection !== 'connected' || previous === 'connected') return
    if (previous === 'reconnecting') {
      if (revalidate) return
      setReloadSessions((value) => value + 1)
    }
    if (activeSessionIdRef.current) {
      nextDetailIncremental.current = true
      setDetailReload((value) => value + 1)
    }
  }, [connection, revalidate])

  useEffect(() => {
    if (connection === 'connected' && !checking) return
    epochStore.current.snapshots.clear()
    for (const child of epochStore.current.knownChildren) {
      epochStore.current.tombstones.set(child, 'connection_unavailable')
    }
    setEpochStoreVersion((value) => value + 1)
  }, [connection, checking])

  useEffect(() => {
    if (!activeSessionId) {
      detailEpoch.current += 1
      setDetail(null)
      activePending.current = null
      setDetailError('')
      setDetailLoading(false)
      setHistoryLoading(false)
      setHistoryError('')
      setSyncError('')
      focusHistoryAfterLoad.current = false
      return
    }
    if (activePending.current && activePending.current.sessionId !== activeSessionId) {
      activePending.current = null
    }
    if (activeOverflow.current && activeOverflow.current.sessionId !== activeSessionId) {
      activeOverflow.current = null
    }
    setDetail((current) => (current && current.session.id === activeSessionId ? current : null))
    const incremental = nextDetailIncremental.current
    nextDetailIncremental.current = false
    if (recovery.deferRefresh()) return
    void loadSessionDetail(activeSessionId, incremental ? 'incremental' : 'snapshot')
  }, [activeSessionId, detailReload, loadSessionDetail])

  const selectSession = (session: ChatSession, item?: Pending | CapabilityCheck, locateId?: string) => {
    const sessionId = session.id
    if (sessionId !== activeSessionId && !canLeave()) return
    selectionEpoch.current += 1
    setDetailError('')
    const selection = selectionEpoch.current
    // Only a deliberate selection starts a probe. Detail refreshes share its result.
    const check = item && 'connection_generation' in item
      ? verifyInteraction(sessionId, item, csrfToken).then((status) => {
          if (selectionEpoch.current === selection) activity.refresh()
          return status
        })
      : undefined
    destination.current = item ? { selection, session, item, check } : null
    if (item?.delegation_id) invalidateControllerSnapshot(sessionId, 'stale_controller_epoch')
    setNotice('')
    setSyncError('')
    if (locateId) {
      setLocate({ parent: sessionId, id: locateId })
      setShowFiles(false)
      setShowDiff(false)
    }
    setShowDelegations(!!locateId)
    focusHistoryAfterLoad.current = false
    setActiveSessionId(sessionId)
    setDetailReload((value) => value + 1)
  }

  function reminderBlocked(item: DueReminder) {
    if (item.status === 'disabled') return 'Bot 已禁用'
    if (connection !== 'connected') return '实时连接不可用'
    const env = environments?.find((entry) => entry.id === item.environment_id)
    if (env?.status === 'offline') return '运行环境离线'
    if (env?.status === 'revoked') return '运行环境已撤销'
    if (!env?.connection_generation) return '运行环境不可用'
    if (phase !== 'ready' || checking) return '提醒待核对'
    return null
  }

  const reminder = botEntry?.mode === 'ready' ? botEntry.reminder : undefined
  const currentReminder = reminder && activity.reminders.find((item) =>
    item.bot_id === reminder.bot_id && item.revision === reminder.revision && item.due_at === reminder.due_at &&
    item.environment_id === reminder.environment_id && item.name === reminder.name,
  )
  const reminderError = !activeSessionId && reminder
    ? currentReminder ? reminderBlocked(currentReminder) : '提醒已变化，请重新选择 Bot。'
    : null
  const canSubmit =
    !checking &&
    !sending &&
    !continuationUnavailable &&
    // A stale reference is never sent: the Server would reject it, and the
    // user must re-add it from a fresh panel result instead.
    staleReferenceStates.length === 0 &&
    connection === 'connected' &&
    (activeSessionId
      ? Boolean(
          visibleDetail?.requests[0]?.state !== 'failed' &&
          activeEnvironment &&
          activeEnvironment.status === 'online' &&
          typeof activeEnvironment.connection_generation === 'number' &&
          activeEnvironment.connection_generation > 0,
        )
      : botMode
        ? botSelection !== null && !reminderError
        : Boolean(target))

  const canSend = canSubmit && draft.trim().length > 0

  const renderExcerpt: RenderExcerpt = (range, cancel, reference) =>
    renderConfirmation({ ...range, device: activeSession?.device_name ?? '' }, cancel, reference)

  // A child workspace passes only its selection and close callback. Never transfer its binding.
  function renderConfirmation(selection: ExcerptSelection, cancel: () => void, reference?: ChatReference) {
    if (!activeSession || !activeEnvironment?.connection_generation) return null
    const sameSession = selection.source.binding?.session_id === activeSession.id
    if (sameSession !== Boolean(reference)) return null
    const device = activeSession.device_name
    const status = reference && draftReferenceStatus(reference)
    const references = reference && status === 'absent' ? [...draftReferences, reference] : draftReferences
    const error = reference && (stalenessOf(reference).stale || status === 'changed' ||
      reference.binding.root !== (activeSession.canonical_directory || activeSession.directory))
      ? '引用已失效或版本不同，请重新读取后更新草稿引用。'
      : references.length > MAX_DRAFT_REFERENCES
        ? `最多加入 ${MAX_DRAFT_REFERENCES} 条引用，请先移除不再需要的引用。`
        : !canSubmit ? sendHint() : ''
    return (
      <ExcerptConfirmation
        input={{
          selection,
          draft: { text: draft, version: drafts[draftKey]?.version ?? 0 },
          target: {
            sessionId: activeSession.id, device, systemAccount: activeSession.system_account,
            instanceId: activeSession.instance_id, environmentId: activeSession.environment_id,
            generation: activeEnvironment.connection_generation,
          },
        }}
        error={error}
        cancel={cancel}
        send={text => { void submitMessage(undefined, { text, references }) }}
      />
    )
  }

  async function submitMessage(manualRetry?: {
    requestId: string
    text: string
    sessionId: string
    /**
     * References the Server persisted for the original request; null when
     * unknown. A manual retry replays exactly these and never the draft's.
     */
    references: ChatReference[] | null
  }, excerpt?: { text: string; references: ChatReference[] }) {
    if (checking || recovery.blocked.current) return
    // A refusal can reach the ledger before React renders the updated table.
    if (excerpt && excerpt.references.some(ref => stalenessOf(ref, ledgerRef.current).stale)) {
      setNotice('引用已失效，请重新读取后预览。')
      return
    }
    if (manualRetry) {
      if (!canManualRetry || activeSessionId !== manualRetry.sessionId || composing.current) return
      if (
        manualRetry.references &&
        manualRetry.references.some(
          (reference) =>
            reference.binding.connection_generation !==
              activeEnvironment?.connection_generation ||
            reference.binding.session_id !== manualRetry.sessionId,
        )
      ) {
        setNotice(MANUAL_RETRY_GENERATION_REASON)
        return
      }
    } else if (!(excerpt ? canSubmit : canSend) || composing.current) {
      return
    }
    const startSessionId = manualRetry?.sessionId ?? activeSessionId
    const startDraftKey = startSessionId ?? draftKey
    // Manual retry must preserve whatever draft the user currently has.
    const startDraftVersion = manualRetry ? -1
      : excerpt ? ++draftVersionSeq.current : (drafts[startDraftKey]?.version ?? 0)
    const startSubmissionKey = startSessionId ? `session:${startSessionId}` : submissionKey
    const startBindingKey = startSessionId ?? bindingKey
    // A newer first send supersedes the previous auto-open intent, even on
    // the same target. Both requests can still appear in the list.
    if (!startSessionId) selectionEpoch.current += 1
    const startEpoch = selectionEpoch.current
    const text = manualRetry?.text ?? excerpt?.text ?? draft
    if (!text.trim()) return
    // Only an existing session may carry references (ADR-0028): new sessions
    // and Bot new_session get a 409 from the Server, so the Web never offers
    // that path and never sends references there.
    const references: ChatReference[] =
      startSessionId === null ? [] : manualRetry ? (manualRetry.references ?? []) : excerpt?.references ?? draftReferences
    const requestId = manualRetry?.requestId ?? matchingRetry(text, references)?.requestId ?? newRequestId()
    const pending = {
      requestId,
      text,
      references,
      sessionId: startSessionId,
      submissionKey: startSubmissionKey,
      bindingKey: startBindingKey,
      version: startDraftVersion,
      epoch: startEpoch,
    }
    pendingSubmissions.current.set(requestId, pending)
    function report(message: string, kind?: RetryRecord['kind']) {
      if (pendingSubmissions.current.get(requestId) !== pending) return
      if (!kind) pendingSubmissions.current.delete(requestId)
      if (!startSessionId) setReloadSessions((value) => value + 1)
      if (manualRetry) {
        // Keep the composer's draft-level retry/feedback state intact while
        // surfacing the manual request retry outcome.
        setNotice(message)
        return
      }
      const retry = kind
        ? { requestId, text, kind, bindingKey: startBindingKey, references, excerpt: Boolean(excerpt) }
        : undefined
      if (references.length && feedbackRef.current[startSubmissionKey]?.inFlight !== pending) return
      writeFeedback(startSubmissionKey, { requestId, message, retry })
    }
    /**
     * A definitive Server verdict against a submitted reference (stale digest,
     * binding/generation mismatch, truncated/binary/unreadable content) is
     * remembered as a refusal of that exact identity (`referenceIdentity`)
     * stamped with the current read token; query failures carry no such
     * verdict and leave everything untouched. Refusals are kept apart from
     * the panel verdicts, so a manual retry that replays references the draft
     * has updated since neither replaces the panel verdict that keeps the
     * current draft reference stale, nor gets lost: putting the refused
     * identity back into the draft keeps it stale until a panel read that
     * starts after the refusal reports its verdict. With no draft reference
     * for the target the refusal is kept just the same, so the identity
     * starts out stale if it is restored into the draft later.
     */
    function markReferencesStale(code: string) {
      if (references.length === 0 || !REFERENCE_FAILURE_CODES.has(code)) return
      for (const reference of references) {
        recordReferenceRejection({
          sessionId: startSessionId!,
          kind: reference.kind,
          path: reference.path,
          diffScope: reference.diff_scope,
          identity: referenceIdentity(reference),
          reason: code,
        })
      }
    }
    // Extra guidance only when this attempt carried references; the plain
    // `chatErrorReason` texts stay identical for reference-free submissions.
    function referenceFailureHint(code: string): string {
      if (references.length === 0) return ''
      switch (code) {
        case 'tool_unavailable':
          return ' 当前运行环境的 Daemon 不支持引用文件或差异，请移除引用后再发送。'
        case 'request_conflict':
        case 'invalid_request':
        case 'generation_mismatch':
        case 'target_generation_mismatch':
          return ' 请刷新文件或差异面板核对后，更新或移除已失效的引用。'
        default:
          return ''
      }
    }
    setSendingKeys((current) => ({ ...current, [startSubmissionKey]: true }))
    if (!manualRetry) {
      writeFeedback(startSubmissionKey, references.length
        ? { requestId, message: '', inFlight: pending }
        : undefined)
    }
    if (startEpoch === selectionEpoch.current) setNotice('')
    // Mark the draft as owned by this submission target without changing its
    // edit version. A later edit bumps the version and cannot be cleared by
    // this response; a concurrent submission on another target takes ownership.
    setDrafts((current) => {
      const entry = current[startDraftKey]
      // Keep the question editable and the selected version protected through a refusal.
      if (excerpt) {
        return {
          ...current,
          [startDraftKey]: { text: draft, references, targetKey: startBindingKey, version: startDraftVersion },
        }
      }
      if (
        !entry ||
        entry.version !== startDraftVersion ||
        entry.targetKey === startBindingKey
      ) {
        return current
      }
      return { ...current, [startDraftKey]: { ...entry, targetKey: startBindingKey } }
    })
    try {
      let body: Record<string, unknown>
      if (startSessionId) {
        body = {
          request_id: requestId,
          session_id: startSessionId,
          connection_generation: activeEnvironment?.connection_generation ?? null,
          text,
          // Reference-free continuations keep their pre-#98 payload shape.
          ...(references.length > 0 ? { references } : {}),
        }
      } else if (botSelection) {
        // Bot submissions carry only the explicit choice. The Server probes
        // the Bot's default target for new_session and the persisted snapshot
        // for recent_session; target/model overrides are rejected there.
        body = buildBotChatSubmitBody(requestId, botSelection, text)
      } else {
        if (!target) {
          report('请先完成目标和目录校验，再发送消息。')
          return
        }
        body = {
          request_id: requestId,
          environment_id: target.environmentId,
          instance_id: target.instanceId,
          directory: target.directory,
          canonical_directory: target.canonicalDirectory,
          connection_generation: target.connectionGeneration,
          model: target.model,
          text,
        }
      }
      const finalSessionId = typeof body.session_id === 'string' ? body.session_id : null
      const controller = finalSessionId ? controllerHeader(finalSessionId) : { blocked: false }
      if (controller.blocked) {
        report('请重新打开父会话核对调用树。')
        return
      }
      const response = await fetch('/api/sessions', {
        method: 'POST',
        credentials: 'same-origin',
        headers: {
          'Content-Type': 'application/json',
          'X-CSRF-Token': csrfToken,
          ...(controller.epoch !== undefined ? { 'X-Controller-Epoch': String(controller.epoch) } : {}),
        },
        body: JSON.stringify(body),
      })
      if (response.status === 401) {
        expireSession()
        return
      }
      if (response.ok) {
        const data: unknown = await response.json()
        const session =
          isRecord(data) && isRecord(data.session) ? parseSession(data.session) : null
        if (!session) {
          const message =
            '服务器已接受请求，但响应格式无效；提交结果不确定，请刷新会话列表确认消息是否已提交。'
          report(message, 'uncertain')
          return
        }
        const viewingSameExisting =
          startSessionId !== null && activeSessionIdRef.current === startSessionId
        const viewingOpenedNew =
          startSessionId === null && activeSessionIdRef.current === session.id
        const viewingNewStill =
          startSessionId === null &&
          activeSessionIdRef.current === null &&
          startEpoch === selectionEpoch.current
        confirmSubmission(requestId, session.id)
        // A successful first message consumes only the Bot choice that sent it.
        // A newer selection may already own the new-session composer.
        if (botSelection && startEpoch === selectionEpoch.current) onBotEntryChange?.({ mode: 'normal' })
        locallyConfirmedSessions.current.set(session.id, listRequestSeq.current)
        setSessions((current) => {
          const list = current ?? []
          const existing = list.findIndex((item) => item.id === session.id)
          const next = [...list]
          if (existing >= 0) {
            next[existing] = mergeSession(list[existing]!, session)
          } else {
            next.unshift({ ...session, first_message: session.first_message ?? text })
          }
          return next
        })
        const responseRequest =
          isRecord(data) && isRecord(data.request) ? parseRequest(data.request) : null
        if (viewingSameExisting || viewingOpenedNew || viewingNewStill) {
          setNotice('消息已提交，页面关闭后任务仍会继续。')
          if (startSessionId === null && activeSessionIdRef.current === null) {
            setActiveSessionId(session.id)
            setDetailReload((value) => value + 1)
          } else {
            const targetSessionId = startSessionId ?? session.id
            if (responseRequest) {
              setDetail((current) =>
                current && current.session.id === targetSessionId
                  ? {
                      ...current,
                      session: { ...current.session, ...session },
                      requests: upsertRequest(current.requests, responseRequest),
                    }
                  : current,
              )
            }
            setDetailReload((value) => value + 1)
          }
        }
        return
      }
      const info = await readErrorInfo(response)
      if (pendingSubmissions.current.get(requestId) !== pending) return
      const outcome = classifyErrorState(response, info.code, info.state)
      const reason = chatErrorReason(info.code, references.length > 0)
      if (response.status === 409 && DEFINITIVE_CONTROLLER_ERRORS.has(info.code) && finalSessionId) {
        invalidateControllerSnapshot(finalSessionId, info.code)
      }
      const continuationFailure =
        startSessionId && isContinuationUnavailableCode(info.code) ? info.code : null
      if (continuationFailure && startSessionId) {
        if (
          activeSessionIdRef.current === startSessionId &&
          composerRef.current?.contains(document.activeElement)
        ) {
          pendingArchiveFocus.current = startSessionId
        }
        setUnavailableReasons((current) =>
          current[startSessionId] === continuationFailure
            ? current
            : { ...current, [startSessionId]: continuationFailure },
        )
      }
      const activeId = activeSessionIdRef.current
      const activeDetail = detailRef.current
      const viewingSameExistingFailure = startSessionId !== null && activeId === startSessionId
      const viewingOpenedNewFailure =
        startSessionId === null &&
        activeId !== null &&
        activeDetail?.session.id === activeId &&
        activeDetail.requests.some((item) => item.request_id === requestId)
      if (viewingSameExistingFailure || viewingOpenedNewFailure) {
        const targetSessionId = startSessionId ?? activeId
        if (info.code !== 'request_conflict') {
          const nextState =
            outcome === 'failed'
              ? 'failed'
              : outcome === 'submitting'
                ? 'submitting'
                : 'uncertain'
          const nextError = outcome === 'failed' || outcome === 'uncertain' ? info.code : null
          setDetail((current) => {
            if (!current || current.session.id !== targetSessionId) return current
            const existing = current.requests.find((item) => item.request_id === requestId)
            if (!existing) return current
            return {
              ...current,
              requests: upsertRequest(current.requests, {
                ...existing,
                state: nextState,
                error: nextError,
              }),
            }
          })
        }
        setDetailReload((value) => value + 1)
      }
      if (outcome === 'failed') {
        markReferencesStale(info.code)
        if (continuationFailure) {
          report(
            `${continuationUnavailableDetail(continuationFailure)} 消息未提交，历史已保留，请新建会话。`,
          )
        } else {
          report(`${reason}${referenceFailureHint(info.code)} 消息未提交，请保留输入后重试。`)
        }
      } else if (outcome === 'submitting') {
        report(`${reason} 请求仍在提交中。`, 'submitting')
      } else {
        // Uncertain: nothing is re-sent automatically. The attempt keeps its
        // references so an explicit retry replays the identical submission.
        report(`${reason} 提交结果不确定，消息可能已提交。`, 'uncertain')
      }
    } catch {
      report('提交结果不确定：无法连接服务器，消息可能已提交。', 'uncertain')
      if (excerpt && activeSessionIdRef.current === startSessionId) setDetailReload(value => value + 1)
    } finally {
      // Early exits (e.g. 401) release only this attempt, never a retry or its replacement.
      if (feedbackRef.current[startSubmissionKey]?.inFlight === pending) writeFeedback(startSubmissionKey)
      activity.refresh()
      setSendingKeys((current) => {
        const next = { ...current }
        delete next[startSubmissionKey]
        return next
      })
    }
  }

  function handleKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (event.key !== 'Enter' || event.shiftKey) return
    if (composing.current || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229)
      return
    event.preventDefault()
    void submitMessage()
  }

  const { viewport, thread, reading, jumpToEnd } = useHistoryScroll(activeSessionId)
  const currentItems = activeSessionId ? byId.get(activeSessionId)?.pending : undefined
  function listed(interaction: Pick<Pending, 'interaction_id' | 'kind'>) {
    return currentItems?.some((item) =>
      item.interaction_id === interaction.interaction_id && item.kind === interaction.kind &&
      (item.delegation_id
        ? item.delegation_id === jump?.delegation_id && item.controller_epoch === jump.controller_epoch &&
          item.parent_session_id === jump.parent_session_id
        : !jump?.delegation_id))
  }
  const targetInteraction = jump && sessionInteractions.find((i) =>
    i.interaction_id === jump.interaction_id && i.kind === jump.kind)
  const targetView = targetInteraction && activeSessionId
    ? effectiveInteraction(targetInteraction, interactionUi[interactionUiKey(activeSessionId, targetInteraction.interaction_id)])
    : null
  const controlLost = jump && jumpChecked && activeSessionId && (jump.delegation_id
    ? controllerHeader(activeSessionId).epoch !== jump.controller_epoch
    : !visibleDetail?.isRootSession)
  const verifying = jump?.connection_generation !== undefined
  const original = destination.current?.session
  const targetChanged = verifying && (jump.connection_generation !== activeEnvironment?.connection_generation ||
    activeSession?.environment_id !== original?.environment_id || activeSession?.instance_id !== original?.instance_id ||
    activeSession?.system_account !== original?.system_account || activeEnvironment?.system_account !== original?.system_account ||
    activeSession?.canonical_directory !== original?.canonical_directory ||
    (targetInteraction && targetInteraction.connection_generation !== jump.connection_generation))
  const checkFailed = verifying && jumpChecked && inspection.status !== 204
  function canReplyFromInbox(interaction: ChatInteraction) {
    return !jump || (jumpChecked && !controlLost && !targetChanged && !checkFailed && listed(interaction) &&
      inspection.pending.has(interaction.interaction_id))
  }
  const removed = !!jump && !listed(jump)
  // The summary may drop a pending item before its first detail resolves.
  // Keep actions closed and reserve focus until one newer inspection arrives.
  const [rechecking, setRechecking] = useState<typeof inspection>()
  const stillUnknown = verifying && activeSessionId && byId.get(activeSessionId)?.capability_checks?.some(
    (item) => item.interaction_id === jump.interaction_id && item.connection_generation === jump.connection_generation)
  const needsRecheck = removed && !stillUnknown && jumpChecked && !controlLost && !detailError &&
    inspection.pending.has(jump.interaction_id) && targetView?.state === 'pending' &&
    !targetView.blocked && !targetView.busy && rechecking?.selection !== inspection.selection
  const awaitingRecheck = !detailError && (needsRecheck || (jumpChecked && rechecking === inspection))
  useEffect(() => {
    if (!removed) setRechecking(undefined)
    else if (needsRecheck && !checking && !detailLoading) {
      setRechecking(inspection)
      setDetailReload((value) => value + 1)
    }
  }, [removed, needsRecheck, checking, detailLoading, inspection])
  const jumpMissing = jump && jumpChecked &&
    (!targetView || (targetView.state === 'pending' && (!inspection.pending.has(jump.interaction_id) || removed)))
  const jumpMessage = jump && detailError ? '无法核对待办，请重试。'
    : jump && jumpChecked && activeEnvironment?.status !== 'online' ? '待办所属环境离线或不可用，暂不能处理。'
    : verifying && !jumpChecked ? '正在核对目标和待办…'
    : targetChanged || (jumpChecked && inspection.status === 409) ? '目标或连接已变化，请返回列表重新核对。'
    : controlLost ? '无法确认子会话控制权，请重新核对待办。'
    : checkFailed && (inspection.status === 403 || inspection.status === 404)
      ? '待办不存在或无权核对此待办，请返回会话列表。'
    : checkFailed ? '未能核对目标，请返回列表重试。'
    : verifying && phase === 'failed' ? '未能核对最新待办，请返回列表重试。'
    : stillUnknown && targetView?.state === 'pending' ? '目标能力尚未确认，请返回列表重试。'
    : verifying && targetView?.state === 'pending' && !activeInteractionCapabilities?.includes(jump.kind)
      ? '当前目标未声明支持此待办，暂不能处理。'
    : awaitingRecheck ? '正在核对待办…'
    : jumpMissing ? '待办已处理或失效，请查看最新状态。' : ''

  useLayoutEffect(() => {
    if (!jump || awaitingRecheck || (!jumpChecked && !jumpMessage) ||
        focusedSelection.current === selectionEpoch.current) return
    if (verifying && !detailError && (!jumpChecked || phase === 'stale' || phase === 'loading')) return
    const element = jumpNotice.current ?? viewport.current?.querySelector<HTMLElement>('[data-destination]')
    if (!element) return
    if (!detailError) focusedSelection.current = selectionEpoch.current
    element.focus({ preventScroll: true })
    element.scrollIntoView?.({ block: 'start' })
    viewport.current?.dispatchEvent(new Event('scroll'))
    if (!verifying && (jumpMessage || targetView?.state !== 'pending')) activity.refresh()
  }, [jump, verifying, phase, jumpChecked, jumpMessage, awaitingRecheck, detailError, viewport, activity.refresh])
  useEffect(() => {
    if (
      visibleDetail &&
      !detailLoading &&
      !historyLoading &&
      !historyError &&
      !syncError &&
      focusHistoryAfterLoad.current
    ) {
      focusHistoryAfterLoad.current = false
      viewport.current?.focus({ preventScroll: true })
    }
  }, [visibleDetail, detailLoading, historyLoading, historyError, syncError, viewport])
  const [collapsed, setCollapsed] = useState(false)
  useEffect(() => {
    if (!target) setCollapsed(false)
  }, [target])
  const showSetup = !activeSessionId && (!target || !collapsed)
  const hintId = useId()
  const errorId = useId()
  const stopErrorId = useId()
  const stopReasonId = useId()
  const retryHintBase = useId()
  const staleReasonId = useId()
  function sendHint() {
    if (continuationUnavailable) return '该会话无法继续原生上下文，历史已保留为只读；请新建会话。'
    if (connection === 'connecting') return '实时连接建立中，请稍候再发送；历史与草稿会保留。'
    if (connection === 'reconnecting') return '实时连接已断开，恢复后再发送；历史与草稿会保留。'
    if (checking) return '草稿可以继续编辑，核对完成后再发送。'
    if (reminderError) return reminderError
    if (!activeSessionId && botMode && !botSelection) {
      return '请先选择 Bot，并明确新建会话或继续最近会话后再发送。'
    }
    if (!activeSessionId && !botMode && !target) return '可以先写草稿，选好目标并校验目录后再发送。'
    if (activeSessionId && activeEnvironment && activeEnvironment.status !== 'online')
      return `运行环境当前${ENVIRONMENT_STATUS_LABEL[activeEnvironment.status]}，不能发送新消息，历史仍可查看。`
    if (activeSessionId && visibleDetail?.requests[0]?.state === 'failed')
      return '首条消息未提交，请新建会话后重试。'
    if (activeSessionId && !activeEnvironment?.connection_generation)
      return '暂时无法确认运行环境，请等待连接恢复。'
    if (sending) return '正在提交，请稍候。'
    if (staleReferenceStates.length > 0)
      return '有引用已失效（内容、权限或连接代次已变化），请移除或刷新面板后更新引用再发送。'
    return draft.trim() ? 'Enter 发送，Shift + Enter 换行' : '输入消息后可发送，Shift + Enter 换行'
  }

  const buttonLabel = sending
    ? '正在发送…'
    : retryForDraft?.kind === 'uncertain'
      ? '重试提交'
      : retryForDraft?.kind === 'submitting'
        ? '继续提交'
        : '发送'

  const stopTargetRequest = activeStopTarget(visibleDetail)
  const supportsInterrupt = visibleDetail?.supports_interrupt === true
  const capabilityProjectionStale = Boolean(
    visibleDetail?.capability_matrix?.projection &&
      !detailCapabilityMatrixTrusted(visibleDetail, activeEnvironment),
  )
  const effectiveInterruptCapability: InterruptCapability | null = capabilityProjectionStale
    ? 'unknown'
    : (visibleDetail?.interrupt_capability ?? null)
  const stopTargetKey =
    visibleDetail && stopTargetRequest
      ? stopUiKey(visibleDetail.session.id, stopTargetRequest.request_id)
      : ''
  const stopTargetLocal = stopTargetKey ? stopUi[stopTargetKey] : undefined
  const stopTargetEvents =
    visibleDetail && stopTargetRequest
      ? visibleDetail.events.filter((item) => item.request_id === stopTargetRequest.request_id)
      : []
  const stopTargetLifecycle = stopLifecycle(stopTargetEvents)
  const stopTargetServerPending = Boolean(
    visibleDetail?.stop_pending &&
      stopTargetRequest &&
      visibleDetail.active_request_id === stopTargetRequest.request_id,
  )
  const stopTargetPending = resolvedStopPending(
    stopTargetLocal,
    stopTargetLifecycle,
    stopTargetServerPending,
  )
  const stopTargetBusy = Boolean(stopTargetLocal?.busy) || stopTargetPending
  const canStopRequest =
    !checking &&
    Boolean(stopTargetRequest) &&
    supportsInterrupt &&
    effectiveInterruptCapability !== 'unknown' &&
    !continuationUnavailable &&
    activeEnvironment?.status === 'online' &&
    Boolean(activeEnvironment?.connection_generation) &&
    connection === 'connected'
  const stopTargetError = resolvedStopError(
    stopTargetLocal,
    stopTargetLifecycle,
    stopTargetPending,
  )
  const stopTargetDescribedBy =
    [
      stopTargetError ? stopErrorId : '',
      !canStopRequest && !stopTargetBusy ? stopReasonId : '',
    ]
      .filter(Boolean)
      .join(' ') || undefined
  function stopBlockedReason(): string {
    if (checking) return '正在核对会话，暂时无法停止。'
    if (continuationUnavailable) return '会话仅可只读查看，无法停止。'
    if (!activeEnvironment || activeEnvironment.status !== 'online')
      return '运行环境当前离线、已撤销或不可用，暂时无法停止。'
    if (
      typeof activeEnvironment.connection_generation !== 'number' ||
      activeEnvironment.connection_generation <= 0
    )
      return '无法确认运行环境连接代次，暂时无法停止。'
    if (effectiveInterruptCapability === 'unknown' && connection === 'connected')
      return '当前连接尚未确认实例是否支持主动停止，暂时无法停止。'
    return '实时连接未就绪，暂时无法停止。'
  }

  async function requestStop(
    sessionId: string,
    requestId: string,
    environmentId: string,
  ) {
    const key = stopUiKey(sessionId, requestId)
    if (recovery.blocked.current || !canStopRequest || stopInFlight.current.has(key)) return
    const environment = (environments ?? []).find((item) => item.id === environmentId)
    const generation = environment?.connection_generation
    if (
      !environment ||
      environment.status !== 'online' ||
      !generation ||
      connection !== 'connected'
    ) {
      setStopUi((current) => ({
        ...current,
        [key]: {
          ...current[key],
          busy: false,
          error:
            !environment || environment.status !== 'online'
              ? '运行环境当前离线、已撤销或不可用，暂时无法停止。'
              : connection !== 'connected'
                ? '实时连接未就绪，暂时无法停止。'
                : '无法确认运行环境连接代次，暂时无法停止。',
        },
      }))
      return
    }
    const controller = controllerHeader(sessionId)
    if (controller.blocked) {
      setStopUi((current) => ({
        ...current,
        [key]: { ...current[key], busy: false, pending: false, error: '请重新打开父会话核对调用树。' },
      }))
      return
    }
    stopInFlight.current.add(key)
    const activeAtStart = activeSessionIdRef.current === sessionId
    function reloadIfActive() {
      if (activeSessionIdRef.current === sessionId) setDetailReload((value) => value + 1)
    }
    const currentDetail =
      detailRef.current?.session.id === sessionId ? detailRef.current : null
    const baseSeq = currentDetail
      ? currentDetail.events
          .filter((item) => item.request_id === requestId)
          .reduce((max, item) => Math.max(max, item.seq), 0)
      : 0
    setStopUi((current) => ({
      ...current,
      [key]: { ...current[key], pending: true, busy: true, error: '', baseSeq },
    }))
    try {
      const response = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/stop`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: {
          'Content-Type': 'application/json',
          'X-CSRF-Token': csrfToken,
          ...(controller.epoch !== undefined ? { 'X-Controller-Epoch': String(controller.epoch) } : {}),
        },
        body: JSON.stringify({ connection_generation: generation }),
      })
      if (response.status === 401) {
        setStopUi((current) => ({
          ...current,
          [key]: { ...current[key], busy: false, pending: undefined },
        }))
        expireSession()
        return
      }
      if (response.ok) {
        // 202 only means the stop request was accepted for delivery; keep the
        // stopping state until an authoritative terminal event arrives.
        setStopUi((current) => ({
          ...current,
          [key]: { ...current[key], pending: true, busy: false, error: '' },
        }))
        reloadIfActive()
        return
      }
      const code = await readStopError(response)
      const reason = stopErrorReason(code)
      if (response.status === 409 && DEFINITIVE_CONTROLLER_ERRORS.has(code)) {
        invalidateControllerSnapshot(sessionId, code)
      }
      setStopUi((current) => ({
        ...current,
        [key]: { ...current[key], pending: false, busy: false, error: reason },
      }))
      if (activeAtStart) reloadIfActive()
    } catch {
      setStopUi((current) => ({
        ...current,
        [key]: {
          ...current[key],
          pending: undefined,
          busy: false,
          error: '无法连接服务器，正在核对停止状态。',
        },
      }))
      if (activeAtStart) reloadIfActive()
    } finally {
      activity.refresh()
      stopInFlight.current.delete(key)
    }
  }

  async function submitInteraction(
    sessionId: string,
    interaction: ChatInteraction,
    payload: InteractionReplyPayload,
  ) {
    const key = interactionUiKey(sessionId, interaction.interaction_id)
    if (recovery.blocked.current || interactionInFlight.current.has(key)) return
    if (!canReplyFromInbox(interaction)) return
    const controller = controllerHeader(sessionId)
    if (controller.blocked) {
      setInteractionUi((current) => ({
        ...current,
        [key]: { ...current[key], busy: false, error: '请重新打开父会话核对调用树。' },
      }))
      return
    }
    interactionInFlight.current.add(key)
    const activeAtStart = activeSessionIdRef.current === sessionId
    function reloadIfActive() {
      if (activeSessionIdRef.current === sessionId) setDetailReload((value) => value + 1)
    }
    if (activeAtStart) {
      setInteractionUi((current) => ({
        ...current,
        [key]: {
          ...current[key],
          busy: true,
          action: payload.decision,
          error: '',
          notice: '',
        },
      }))
    }
    function clearBusy() {
      setInteractionUi((current) => {
        if (!current[key]?.busy) return current
        return {
          ...current,
          [key]: { ...current[key], busy: false, action: undefined },
        }
      })
    }
    try {
      const response = await fetch(
        `/api/sessions/${encodeURIComponent(sessionId)}/interactions/${encodeURIComponent(interaction.interaction_id)}/reply`,
        {
          method: 'POST',
          credentials: 'same-origin',
          headers: {
            'Content-Type': 'application/json',
            'X-CSRF-Token': csrfToken,
            ...(controller.epoch !== undefined ? { 'X-Controller-Epoch': String(controller.epoch) } : {}),
          },
          body: JSON.stringify(payload),
        },
      )
      if (response.status === 401) {
        clearBusy()
        expireSession()
        return
      }
      if (response.ok) {
        setInteractionUi((current) => {
          const previous = current[key] ?? {}
          const nextState =
            interactionStateRank(previous.overrideState ?? 'pending') <
            interactionStateRank('claimed')
              ? 'claimed'
              : previous.overrideState
          return {
            ...current,
            [key]: {
              ...previous,
              busy: false,
              action: undefined,
              error: '',
              notice: '',
              blocked: false,
              blockedPermanent: false,
              blockedReason: '',
              overrideState: nextState,
              overrideDecision: payload.decision,
            },
          }
        })
        reloadIfActive()
        return
      }
      const info = await readInteractionError(response)
      if (response.status === 409) {
        if (DEFINITIVE_CONTROLLER_ERRORS.has(info.code)) invalidateControllerSnapshot(sessionId, info.code)
        const currentState = interactionStateFromConflict(info.state)
        const nextState = currentState && currentState !== 'pending' ? currentState : undefined
        const generationConflict = info.code === 'target_generation_mismatch'
        const deterministicControllerConflict = DEFINITIVE_CONTROLLER_ERRORS.has(info.code)
        const permanentConflict =
          deterministicControllerConflict ||
          generationConflict ||
          info.code === 'environment_revoked' ||
          info.code === 'environment_unavailable'
        const blocked = !nextState || currentState === 'pending' || permanentConflict
        const reason = deterministicControllerConflict
          ? info.code === 'environment_revoked' && !epochStore.current.knownChildren.has(sessionId)
            ? '运行环境已撤销，无法提交待办。'
            : chatErrorReason(info.code)
          : interactionErrorReason(info.code || 'conflict')
        const claimedByOther = currentState === 'claimed' && !blocked
        setInteractionUi((current) => {
          const previous = current[key] ?? {}
          const next: InteractionUiState = {
            ...previous,
            busy: false,
            action: undefined,
            overrideState: deterministicControllerConflict
              ? previous.overrideState
              : nextState ?? previous.overrideState,
            overrideDecision: null,
            overrideOutcome: info.outcome ?? previous.overrideOutcome ?? null,
            blocked,
            blockedPermanent: blocked ? permanentConflict : false,
            rejectedEpoch: info.code === 'stale_controller_epoch' ? controller.epoch : undefined,
            blockedReason: blocked ? reason : '',
            error: blocked ? reason : '',
            notice: blocked
              ? ''
              : claimedByOther
                ? '该待办已被其他页面处理，正在等待最终结果。'
                : '该待办已在其他页面处理或已过期，已同步服务端最新结果。',
          }
          return { ...current, [key]: next }
        })
        reloadIfActive()
        return
      }
      if (response.status === 422) {
        const reason = interactionErrorReason(info.code)
        const permanent = [
          'unsupported',
          'not_cancellable',
          'interaction_mismatch',
          'invalid_interaction',
        ].includes(info.code)
        setInteractionUi((current) => {
          const previous = current[key] ?? {}
          return {
            ...current,
            [key]: {
              ...previous,
              busy: false,
              action: undefined,
              error: reason,
              notice: '',
              blocked: previous.blocked || permanent,
              blockedPermanent: previous.blockedPermanent || permanent,
              blockedReason: permanent ? reason : (previous.blockedReason ?? ''),
            },
          }
        })
        return
      }
      if (response.status === 404) {
        const reason = '待办不存在、已被移除或不属于当前会话，已同步服务端状态。'
        setInteractionUi((current) => {
          const previous = current[key] ?? {}
          return {
            ...current,
            [key]: {
              ...previous,
              busy: false,
              action: undefined,
              error: reason,
              notice: '',
              blocked: true,
              blockedPermanent: true,
              blockedReason: reason,
            },
          }
        })
        reloadIfActive()
        return
      }
      const reason = '提交结果不确定，正在同步服务端最新状态，请稍后核对。'
      setInteractionUi((current) => {
        const previous = current[key] ?? {}
        return {
          ...current,
          [key]: {
            ...previous,
            busy: false,
            action: undefined,
            error: reason,
            notice: '',
          },
        }
      })
      reloadIfActive()
    } catch {
      const reason = '无法连接服务器，提交结果不确定，已请求同步服务端状态。'
      setInteractionUi((current) => {
        const previous = current[key] ?? {}
        return {
          ...current,
          [key]: {
            ...previous,
            busy: false,
            action: undefined,
            error: reason,
            notice: '',
          },
        }
      })
      reloadIfActive()
    } finally {
      activity.refresh()
      interactionInFlight.current.delete(key)
    }
  }

  const nav = useChatNavigation(viewport)
  const jumpButton = reading && (
    <Button onClick={jumpToEnd}>
      <ArrowDown aria-hidden />
      回到底部
    </Button>
  )
  const filesPanelOpen = showFiles && activeSessionId !== null
  const diffPanelOpen = showDiff && activeSessionId !== null
  const delegationsPanelOpen = showDelegations && activeSessionId !== null

  const offlineEnvironments = new Set(environments?.filter((env) => env.status === 'offline').map((env) => env.id))
  const pending = (sessions ?? []).flatMap((session) =>
    (byId.get(session.id)?.pending ?? []).map((item) => ({ session, item })),
  )
  const toCheck = (sessions ?? []).flatMap((session) =>
    (byId.get(session.id)?.capability_checks ?? []).map((item) => ({ session, item })),
  )
  const toTakeOver = (sessions ?? []).flatMap((session) =>
    (byId.get(session.id)?.takeover_checks ?? []).map((item) => ({
      session, item, parent: sessions?.find((candidate) => candidate.id === item.parent_session_id),
    })),
  )
  const pendingCount = pending.length + (patchInbox.pending ? 1 : 0)
  const incomplete = activity.missing || sessions?.some((session) => !byId.has(session.id))
  const taskOverview = taskTrial && recovery.accountReady && connection === 'connected' && sessions && !sessionsError && environments && (
    <TaskOverview trial={taskTrial} csrfToken={csrfToken} sessions={sessions} environments={environments}
      open={root => { nav.close(); selectSession(root) }} />
  )
  const sessionList = (
      <aside ref={listRef} tabIndex={-1} className={styles.sessionList} aria-label="会话导航">
        <div className={styles.statusRow}>
          <h2>会话列表</h2>
          <Button
            onClick={() => {
              nav.close()
              startNewSession()
            }}
          >
            <Plus aria-hidden />
            新会话
          </Button>
        </div>
        {botPanel && onBotEntryChange && (
          <DueReminders items={activity.reminders} blocked={reminderBlocked} open={(reminder) => {
            if (!startNewSession()) return
            nav.close()
            onBotEntryChange({
              mode: 'ready', selection: { botId: reminder.bot_id, choice: 'new_session' }, reminder,
            })
          }} />
        )}
        {taskOverview}
        {hasEnvironments && activity.stale && (
          <div aria-live="polite">
            <small>
              {activity.phase === 'loading' ? '正在加载任务状态…'
                : activity.phase === 'failed' ? '任务状态加载失败，数据可能已过期。'
                : !recovery.accountReady ? '任务状态已过期，等待恢复核对。'
                : supplementFailed ? '会话目录补查失败，列表可能已过期。'
                : activity.missing ? '会话目录已过期，部分任务尚未核对。'
                : '任务状态已过期，正在核对…'}
            </small>
            {activity.phase === 'failed' && (
              <Button variant="quiet" onClick={activity.refresh}>重试任务状态</Button>
            )}
          </div>
        )}
        {!sessionsError && (!!sessions?.length || patchInbox.pending || patchInbox.failed) && recovery.accountReady && phase !== 'loading' && (
          <section className={styles.inbox} aria-label="集中待办">
            <strong aria-live="polite">
              {phase !== 'ready' ? '待办 · 待核对'
                : incomplete ? '已核对待办 ' + pendingCount + ' · 部分会话未核对' : '待办 ' + pendingCount}
            </strong>
            {patchInbox.failed && <small>开发待办未核对，请在 GitHub 选票查询开发授权。</small>}
            {patchInbox.pending && <button type="button" className={styles.sessionButton} onClick={() => {
              nav.close()
              if (patchInbox.pending) patchTrial?.open(patchInbox.pending)
            }}>
              <ShieldAlert aria-hidden />审批 · Codex 文件补丁 #{patchInbox.pending.number}
            </button>}
            {!!toTakeOver.length && <small> · 需接管 {toTakeOver.length}</small>}
            {toTakeOver.map(({ session, item, parent }) => (
              <button
                key={interactionUiKey(session.id, item.interaction_id)}
                type="button"
                disabled={!parent || checking || connection !== 'connected' || phase !== 'ready' ||
                  !environments?.some((env) => env.id === session.environment_id && env.status === 'online')}
                className={styles.sessionButton}
                onClick={() => {
                  if (!parent) return
                  nav.close()
                  selectSession(parent, undefined, item.delegation_id)
                }}
              >
                <ShieldAlert aria-hidden />
                <span className={styles.sessionText}>
                  <strong>需接管 · {item.kind === 'permission' ? '审批' : '提问'} · {sessionTitle(session, session.id)}</strong>
                  <small>委派首轮 · {item.delegation_id}</small>
                  <small>在调用树接管后，回到待办答复</small>
                </span>
              </button>
            ))}
            {[...pending, ...toCheck].map(({ session, item }) => (
              <button
                key={interactionUiKey(session.id, item.interaction_id)}
                type="button"
                disabled={checking || connection !== 'connected' || phase !== 'ready' ||
                  !environments?.some((env) => env.id === session.environment_id && env.status === 'online')}
                className={styles.sessionButton}
                aria-current={session.id === activeSessionId && jump?.interaction_id === item.interaction_id
                  ? 'location' : undefined}
                onClick={() => {
                  nav.close()
                  selectSession(session, item)
                }}
              >
                {item.kind === 'permission' ? <ShieldAlert aria-hidden /> : <MessageSquare aria-hidden />}
                {'connection_generation' in item && '待核对'}{item.kind === 'permission' ? '审批' : '提问'}
                <span className={styles.sessionText}>
                  <strong>{sessionTitle(session, session.id)}</strong>
                  <small>{item.interaction_id}</small>
                  <span className={styles.visuallyHidden}>{session.id}</span>
                </span>
              </button>
            ))}
          </section>
        )}
        {!sessionsError && sessions?.length ? sessionFilter.controls : null}
        {flagError && <small role="alert" className={styles.error}>{flagError}</small>}
        {sessionsError ? (
          <div className={styles.environmentError}>
            <p role="note" aria-live="polite" className={styles.error}>
              {sessionsError}
            </p>
            <Button onClick={() => setReloadSessions((value) => value + 1)}>重试</Button>
          </div>
        ) : !hasEnvironments || sessions === null ? (
          <p className={styles.note}>
            {hasEnvironments ? '正在加载会话列表…' : '接入运行环境后可查看会话。'}
          </p>
        ) : sessions.length === 0 && !activity.missing ? (
          <Empty title="暂无会话">
            <span>选好目标或 Bot 后发送第一条消息，会创建一条 Clowder 会话。</span>
          </Empty>
        ) : (
          <ul className={styles.sessionItems} data-with-task={taskOverview ? true : undefined}>
            {sessionFilter.visible.map(({ session, item, status, ended }) => (
              <li key={session.id}>
                <button
                  type="button"
                  className={styles.sessionButton}
                  title={`${sessionTitle(session)} · ${session.device_name} · ${session.system_account} · ${session.instance_id} · ${session.id}`}
                  aria-current={session.id === activeSessionId ? 'page' : undefined}
                  onClick={() => {
                    nav.close()
                    selectSession(session)
                  }}
                >
                  {session.id === activeSessionId ? (
                    <Check aria-hidden />
                  ) : (
                    <MessageSquare aria-hidden />
                  )}
                  <span className={styles.sessionText}>
                    <strong>{sessionTitle(session)}</strong>
                    <small>
                      {session.device_name} · {session.system_account} · {session.instance_id}
                    </small>
                    {session.bot_id && <small>Bot · {sessionFilter.botLabel(session.bot_id)}</small>}
                    <small className={styles.sessionActivity}>
                      <span data-state={status}>{groups[status]}</span>
                      {item?.phase === 'interrupted' && ' · 已中断'}
                      {item && item.processing_count > 0 && ' · 处理中 ' + item.processing_count}
                      {offlineEnvironments.has(session.environment_id) && ' · 离线'}
                    </small>
                    <span className={styles.visuallyHidden}>{session.id}</span>
                  </span>
                  {drafts[session.id]?.text && <small>草稿</small>}
                </button>
                {session.organization && (
                  <IconButton label={'修改会话标题 · ' + sessionTitle(session)} aria-haspopup="dialog"
                    onClick={() => setTitleEdit({ id: session.id, organization: session.organization! })}>
                    <Pencil aria-hidden />
                  </IconButton>
                )}
                {session.organization?.pinned !== undefined && (
                  <IconButton label={(session.organization.pinned ? '取消置顶' : '置顶会话') + ' · ' + sessionTitle(session)}
                    busy={saving?.id === session.id && saving.field === 'pinned'} disabled={saving !== null}
                    onClick={() => toggleFlag(session, 'pinned')}>
                    {(saving?.id !== session.id || saving.field !== 'pinned') && <Pin aria-hidden fill={session.organization.pinned ? 'currentColor' : 'none'} />}
                  </IconButton>
                )}
                {session.organization?.archived !== undefined && (session.organization.archived || ended) && (
                  <IconButton label={(session.organization.archived ? '移回常规列表' : '归档会话') + ' · ' + sessionTitle(session)}
                    busy={saving?.id === session.id && saving.field === 'archived'}
                    disabled={saving !== null || (!session.organization.archived && activity.stale)}
                    onClick={() => toggleFlag(session, 'archived')}>
                    {(saving?.id !== session.id || saving.field !== 'archived') &&
                      (session.organization.archived ? <ArchiveRestore aria-hidden /> : <Archive aria-hidden />)}
                  </IconButton>
                )}
              </li>
            ))}
          </ul>
        )}
      </aside>
  )

  return (
    <section
      className={`${styles.chatGrid} ${filesPanelOpen || diffPanelOpen || delegationsPanelOpen ? styles.chatGridWithFiles : ''}`}
      aria-label="对话"
    >
      {nav.navigation(sessionList, Boolean(botPanel && onBotEntryChange), jumpButton)}
      {titleEdit && (
        <SessionTitleEditor edit={titleEdit} csrfToken={csrfToken} onExpired={expireSession}
          close={() => setTitleEdit(null)}
          refresh={async (signal) => (await readSessions(signal))?.find((s) => s.id === titleEdit.id)?.organization}
          update={(organization) => updateOrganization(titleEdit.id, organization)}
        />
      )}
      <div className={styles.conversation}>
        <TargetHeader
          narrow={nav.narrow}
          pending={Boolean(activeSessionId)}
          session={activeSession}
          memoryStatus={activeSession?.bot_id ? botMemoryStatus(activeSession, visibleDetail, needsVerification) : null}
          target={activeSessionId ? null : target}
          botMode={botMode}
        >
          {visibleDetail && stopTargetRequest && supportsInterrupt && (
            <div className={styles.stopControl}>
              <Button
                variant="danger"
                busy={stopTargetBusy}
                disabled={!canStopRequest || stopTargetPending}
                aria-describedby={stopTargetDescribedBy}
                onClick={() => {
                  if (!visibleDetail || !stopTargetRequest) return
                  void requestStop(
                    visibleDetail.session.id,
                    stopTargetRequest.request_id,
                    visibleDetail.session.environment_id,
                  )
                }}
              >
                {!stopTargetBusy && <CircleStop aria-hidden />}
                {stopTargetBusy ? '正在停止…' : '停止'}
              </Button>
              {!canStopRequest && !stopTargetBusy && (
                <span id={stopReasonId} className={styles.note}>
                  {stopBlockedReason()}
                </span>
              )}
            </div>
          )}
          {stopTargetError && (
            <p id={stopErrorId} role="alert" className={styles.error}>
              {stopTargetError}
            </p>
          )}
          {activeSessionId && (
            <>
              <Button
                aria-expanded={filesPanelOpen}
                aria-controls={filesPanelOpen ? 'session-files-panel' : undefined}
                onClick={() => {
                  if (!canLeave()) return
                  const next = !showFiles
                  setShowFiles(next)
                  if (next) {
                    setShowDiff(false)
                    setShowDelegations(false)
                  }
                }}
              >
                <FolderOpen aria-hidden />
                文件
              </Button>
              <Button
                aria-expanded={diffPanelOpen}
                aria-controls={diffPanelOpen ? 'session-diff-panel' : undefined}
                onClick={() => {
                  if (!canLeave()) return
                  const next = !showDiff
                  setShowDiff(next)
                  if (next) {
                    setShowFiles(false)
                    setShowDelegations(false)
                  }
                }}
              >
                <GitCompare aria-hidden />
                差异
              </Button>
              <Button
                aria-expanded={delegationsPanelOpen}
                aria-controls={delegationsPanelOpen ? 'session-delegations-panel' : undefined}
                onClick={() => {
                  if (!canLeave()) return
                  const next = !showDelegations
                  setShowDelegations(next)
                  if (next) {
                    setShowFiles(false)
                    setShowDiff(false)
                  }
                }}
              >
                <Network aria-hidden />
                调用树
              </Button>
              {delegationsPanelOpen && (
                <Button onClick={() => setDelegationRefreshNonce((value) => value + 1)}>
                  刷新委派进度
                </Button>
              )}
            </>
          )}
          <DelegationDispatch
            parentSessionId={visibleDetail?.isRootSession && visibleDetail.delegationDispatchAllowed && !checking && connection === 'connected' ? visibleDetail.session.id : null}
            csrfToken={csrfToken}
            environments={environments}
            connection={connection}
            onSessionExpired={expireSession}
            onLocate={(id) => {
              if (!activeSessionId || !canLeave()) return
              setLocate({ parent: activeSessionId, id })
              setShowFiles(false)
              setShowDiff(false)
              setShowDelegations(true)
            }}
          />
          {activeEnvironment && (
            <span className={styles.presence} data-state={activeEnvironment.status}>
              {ENVIRONMENT_STATUS_LABEL[activeEnvironment.status]}
            </span>
          )}
          {!nav.narrow && !activeSessionId && !botMode && botPanel && onBotEntryChange && (
            <Button
              onClick={() => {
                setNotice('')
                onBotEntryChange({ mode: 'picking' })
              }}
            >
              <Bot aria-hidden />
              用 Bot 开始
            </Button>
          )}
          {!activeSessionId && !botMode && target && targetPanel && (
            <Button aria-expanded={showSetup} onClick={() => setCollapsed(!collapsed)}>
              {showSetup ? <ChevronUp aria-hidden /> : <ChevronDown aria-hidden />}
              {showSetup ? '收起设置' : '修改目标'}
            </Button>
          )}
        </TargetHeader>
        {checking && (
          <div role="status" className={styles.historyStatus}>
            {recoveryStatus[recovery.phase]}
            {(recovery.phase === 'failed' || recovery.phase === 'behind') && (
              <Button onClick={recovery.recover}>重新核对</Button>
            )}
          </div>
        )}
        {jumpMessage && (
          <p ref={jumpNotice} tabIndex={-1} role="status" className={styles.historyStatus}>
            {jumpMessage}
            {verifying && (jumpChecked || detailError) && (
              <Button variant="quiet" onClick={(event) => {
                if (nav.narrow) nav.open('sessions', event.currentTarget)
                else listRef.current?.focus()
              }}>返回会话列表</Button>
            )}
          </p>
        )}
        {activeSessionId && detailError && (
          <div className={styles.environmentError}>
            <p role="alert" className={styles.error}>
              {detailError}
            </p>
            {!checking && <Button onClick={() => setDetailReload((value) => value + 1)}>重试</Button>}
          </div>
        )}
        {visibleDetail && syncError && (
          <div className={styles.historyStatus}>
            <p role="alert" className={styles.error}>
              {syncError}
            </p>
            <Button
              disabled={checking}
              busy={detailLoading}
              onClick={() => {
                if (!detailLoading) {
                  focusHistoryAfterLoad.current = true
                  void loadSessionDetail(visibleDetail.session.id, 'incremental')
                }
              }}
            >
              重试补齐事件
            </Button>
          </div>
        )}
        {visibleDetail && historyError && (
          <div className={styles.historyStatus}>
            <p role="alert" className={styles.error}>
              {historyError}
            </p>
            <Button
              onClick={() => {
                const cursor = visibleDetail.next_cursor
                if (cursor !== null && !historyLoading) {
                  focusHistoryAfterLoad.current = true
                  void loadOlderPages(visibleDetail.session.id, detailEpoch.current, cursor)
                }
              }}
              busy={historyLoading}
            >
              重试加载更早历史
            </Button>
          </div>
        )}
        {visibleDetail && historyLoading && !historyError && (
          <div className={styles.historyStatus}>
            <p role="status" aria-live="polite" className={styles.note}>
              正在加载更早历史…
            </p>
          </div>
        )}
        {visibleDetail &&
          visibleDetail.has_more &&
          visibleDetail.next_cursor !== null &&
          !historyLoading &&
          !historyError && (
            <div className={styles.historyStatus}>
              <Button
                onClick={() => {
                  const cursor = visibleDetail.next_cursor
                  if (cursor !== null && !historyLoading) {
                    focusHistoryAfterLoad.current = true
                    void loadOlderPages(visibleDetail.session.id, detailEpoch.current, cursor)
                  }
                }}
              >
                加载更早历史
              </Button>
            </div>
          )}
        {visibleDetail && continuationUnavailable && (
          <section
            ref={archiveBannerRef}
            className={styles.recoveryBanner}
            data-tone="danger"
            aria-label="无法继续会话"
          >
            <div className={styles.recoveryHeader}>
              <Badge tone="danger">只读归档</Badge>
              <strong>无法继续此会话</strong>
            </div>
            <p>{continuationUnavailableDetail(continuationUnavailableDetailCode)}</p>
            <p className={styles.note}>
              历史记录已保留，仅可查阅；不能继续发送消息或处理待办。请基于当前目标新建会话。
            </p>
            <div className={styles.recoveryActions}>
              <Button variant="primary" onClick={startNewSession}>
                <Plus aria-hidden />
                新建会话
              </Button>
            </div>
          </section>
        )}
        {visibleDetail && needsVerification && (
          <section className={styles.recoveryBanner} data-tone="warning" aria-label="结果待核对">
            <div className={styles.recoveryHeader}>
              <Badge tone="warning">待核对</Badge>
              <strong>结果待核对</strong>
            </div>
            <p>{verificationReasonDetail(verificationReason)}</p>
            {continuationUnavailable ? (
              <p className={styles.note}>
                不会自动重发消息或审批决定。历史中仍有待核对记录；当前会话为只读归档，请新建会话。
              </p>
            ) : (
              <>
                <p className={styles.note}>
                  不会自动重发消息或审批决定。请先核对会话历史；确认仍需要继续时，可显式手动重试原请求。
                </p>
                <div className={styles.recoveryActions}>
                  <Button
                    busy={detailLoading}
                    onClick={() => {
                      if (!detailLoading) setDetailReload((value) => value + 1)
                    }}
                  >
                    核对最新状态
                  </Button>
                </div>
              </>
            )}
          </section>
        )}
        <div
          className={styles.messageHistory}
          ref={viewport}
          role="region"
          aria-label="消息历史"
          tabIndex={0}
        >
          <div ref={thread} className={styles.thread}>
            <div hidden={!showSetup}>{!botMode && targetPanel}</div>
            <BotSetup
              panel={botPanel}
              reminder={reminder}
              active={botMode}
              hidden={!showSetup}
              picking={nav.picking}
              close={nav.close}
              cancel={nav.cancel}
              confirm={(selection) => {
                if (!startNewSession()) return
                onBotEntryChange?.({ mode: 'ready', selection })
              }}
            />
            {activeSessionId && detailLoading && !visibleDetail ? (
              <p role="status" className={styles.note}>
                正在加载会话历史…
              </p>
            ) : visibleDetail && (visibleDetail.requests.length || delegationResults.length) ? (
              withParentResults(
                visibleDetail.requests,
                visibleDetail.events,
                delegationsPanelOpen ? [] : delegationResults,
              ).map((request) => {
                if (Array.isArray(request)) {
                  return (
                    <DelegationProgress
                      key={`results:${visibleDetail.session.id}:${request[0]!.seq}`}
                      results={request}
                      renderDiff={result => (
                        <ResultDiff
                          key={result.seq}
                          sessionId={visibleDetail.session.id}
                          result={result}
                          environments={environments}
                          connection={connection}
                          refreshing={checking}
                          readHistory={readChildHistory}
                          parentGeneration={activeEnvironment?.connection_generation}
                          renderCopy={renderChildCopy}
                          onSessionExpired={expireSession}
                        />
                      )}
                    />
                  )
                }
                const stateInfo = requestStateLabel(request.state)
                const events = visibleDetail.events.filter(
                  (item) => item.request_id === request.request_id,
                )
                const view = assistantView(events)
                const requestInteractions = sessionInteractions.filter(
                  (interaction) => interaction.request_id === request.request_id,
                )
                const interactionPermissionIds = new Set(
                  requestInteractions
                    .filter((interaction) => interaction.kind === 'permission')
                    .map((interaction) => interaction.item_id),
                )
                const legacyPermissions = view.permissions.filter(
                  (permission) => !interactionPermissionIds.has(permission.id),
                )
                const result = view.terminal
                  ? terminalLabel(view.terminal.status, view.terminal.error)
                  : null
                const requestActive = request.state === 'accepted' && !view.terminal
                const localStopKey = stopUiKey(visibleDetail.session.id, request.request_id)
                const localStop = stopUi[localStopKey]
                const lifecycle = stopLifecycle(events)
                const serverStopPending =
                  visibleDetail.stop_pending &&
                  visibleDetail.active_request_id === request.request_id
                const stopPending =
                  requestActive &&
                  resolvedStopPending(localStop, lifecycle, serverStopPending)
                const waitingInteractions = requestInteractions.some((interaction) =>
                  ['pending', 'claimed', 'uncertain'].includes(interaction.state),
                )
                const requestNeedsVerification = requestAwaitsVerification(request, events)
                const requestRetryBlockedReason =
                  requestNeedsVerification ? manualRetryRequestBlockedReason(request) : ''
                let agentState: ChatStateKind | null = null
                let agentLabel = ''
                let agentTone: 'success' | 'danger' | 'warning' | 'running' | undefined
                if (result) {
                  agentState = result.state
                  agentLabel = result.label
                  agentTone = result.tone
                } else if (request.state === 'accepted') {
                  if (stopPending) {
                    agentState = 'waiting'
                    agentLabel = '正在停止，等待确认'
                    agentTone = 'warning'
                  } else if (waitingInteractions) {
                    agentState = 'waiting'
                    agentLabel = '等待处理'
                    agentTone = 'warning'
                  } else if (view.started) {
                    agentState = 'running'
                    agentLabel = '运行中'
                    agentTone = 'running'
                  } else {
                    agentState = 'waiting'
                    agentLabel = '已提交，等待执行'
                    agentTone = 'warning'
                  }
                }
                return (
                  <article
                    key={request.request_id}
                    className={styles.turn}
                    aria-label="一轮对话"
                    data-state={agentState ?? undefined}
                  >
                    <div className={styles.userMessage}>
                      <div className={styles.lineHeader}>
                        <strong>你</strong>
                        <span
                          className={styles.state}
                          aria-live="polite"
                          data-tone={stateInfo.tone}
                          title={`请求 ID：${request.request_id}`}
                        >
                          {stateInfo.label}
                        </span>
                      </div>
                      <div className={styles.messageText}>{request.text}</div>
                      {request.references && request.references.length > 0 && (
                        <p className={styles.note}>
                          {`引用：${request.references.map(referenceLabel).join('；')}`}
                        </p>
                      )}
                    </div>
                    <div className={styles.assistantMessage}>
                      <div className={styles.lineHeader}>
                        <Bot aria-hidden />
                        <strong>Agent</strong>
                        <span
                          className={styles.state}
                          aria-live="polite"
                          aria-atomic="true"
                          data-state={agentState ?? undefined}
                        >
                          {agentState ? (
                            <span data-tone={agentTone}>
                              {result?.tone === 'success' && <Check aria-hidden />}
                              {agentState === 'running' && <span className={styles.runningDot} />}
                              {agentState === 'interrupted' && <CircleStop aria-hidden />}
                              {agentLabel}
                            </span>
                          ) : null}
                        </span>
                      </div>
                      {requestNeedsVerification &&
                        visibleDetail &&
                        !continuationUnavailable && (
                          <div
                            className={styles.requestRecovery}
                            role="group"
                            aria-label={`请求 ${request.request_id} 待核对操作`}
                          >
                            <span className={styles.note}>
                              该请求结果待核对，不会自动重发。
                            </span>
                            <Button
                              disabled={requestRetryBlockedReason !== ''}
                              title={`沿用原请求 ID：${request.request_id}`}
                              aria-describedby={
                                requestRetryBlockedReason
                                  ? `${retryHintBase}-${request.request_id}`
                                  : undefined
                              }
                              onClick={() => {
                                if (requestRetryBlockedReason) return
                                void submitMessage({
                                  requestId: request.request_id,
                                  text: request.text,
                                  sessionId: visibleDetail.session.id,
                                  references: request.references,
                                })
                              }}
                            >
                              {request.state === 'uncertain' ||
                              request.error === 'needs_verification'
                                ? '按原请求 ID 重试'
                                : '按原请求 ID 重新核实'}
                            </Button>
                            {requestRetryBlockedReason && (
                              <span
                                id={`${retryHintBase}-${request.request_id}`}
                                className={styles.note}
                              >
                                {requestRetryBlockedReason}
                              </span>
                            )}
                          </div>
                        )}
                      {stopPending && (
                        <p className={styles.note} role="status">
                          正在等待 Agent 确认中断；确认前不会标记为已中断。
                        </p>
                      )}
                      {request.state !== 'accepted' && !view.sawEvent && (
                        <p className={styles.note}>
                          {request.state === 'failed'
                            ? `消息未提交：${chatErrorReason(
                                request.error ?? 'query_failed',
                                (request.references?.length ?? 0) > 0,
                              )}`
                            : request.state === 'uncertain'
                              ? '提交结果不确定：消息可能已被接受，尚未收到执行确认。'
                              : '正在提交，尚未收到接受确认。'}
                        </p>
                      )}
                      {result?.quotaExhausted && (
                        <p className={styles.failureNote}>
                          上游额度已耗尽或暂时限流，本次运行已失败。不会自动切换账号、模型或自动重试，请确认额度后手动重试。
                        </p>
                      )}
                      {view.texts.map((text) => (
                        <div key={text.id}>
                          <AgentReply text={text.text} />
                          {!text.final && !view.terminal && (
                            <small className={styles.streaming}>正在输出…</small>
                          )}
                        </div>
                      ))}
                      {view.tools.length > 0 && (
                        <ul className={styles.toolList} aria-label="工具记录">
                          {view.tools.map((tool) => (
                            <li key={tool.id}>
                              <Wrench aria-hidden />
                              <span>{`工具调用：${tool.name ?? '未知名称'}`}</span>
                              <span
                                className={styles.state}
                                data-tone={
                                  tool.state === 'succeeded'
                                    ? 'success'
                                    : tool.state === 'failed'
                                      ? 'danger'
                                      : 'neutral'
                                }
                              >
                                {TOOL_STATE_LABEL[tool.state] ?? '未知状态'}
                              </span>
                            </li>
                          ))}
                        </ul>
                      )}
                      {requestInteractions.length > 0 && (
                        <div className={styles.interactionList}>
                          {requestInteractions.map((interaction) => {
                            const uiKey = interactionUiKey(
                              visibleDetail.session.id,
                              interaction.interaction_id,
                            )
                            return (
                              <InteractionCard
                                key={interaction.interaction_id}
                                source={visibleDetail.initialDelegation?.request_id === interaction.request_id
                                  ? visibleDetail.initialDelegation : undefined}
                                interaction={interaction}
                                destination={jump?.interaction_id === interaction.interaction_id}
                                session={visibleDetail.session}
                                capabilities={activeInteractionCapabilities}
                                environmentStatus={activeEnvironment?.status ?? null}
                                connection={connection}
                                checking={checking || (!!jump && (!jumpChecked || !!detailError || detailLoading || phase !== 'ready'))}
                                generation={activeEnvironment?.connection_generation ?? null}
                                archived={continuationUnavailable}
                                ui={jumpChecked && !canReplyFromInbox(interaction)
                                  ? { ...interactionUi[uiKey], blocked: true }
                                  : interactionUi[uiKey]}
                                onSubmit={(payload) => {
                                  void submitInteraction(
                                    visibleDetail.session.id,
                                    interaction,
                                    payload,
                                  )
                                }}
                                onRefresh={() => setDetailReload((value) => value + 1)}
                              />
                            )
                          })}
                        </div>
                      )}
                      {legacyPermissions.length > 0 &&
                        (view.terminal && view.terminal.status !== 'incomplete' ? (
                          <div className={styles.permissionBox} role="status">
                            <Badge tone="neutral">授权历史</Badge>
                            {legacyPermissions.map((permission) => (
                              <span key={permission.id}>
                                {`操作：${ACTION_LABEL[permission.action] ?? ACTION_LABEL.unknown}`}
                              </span>
                            ))}
                            <small>本轮已有明确终态，不再显示等待授权提示。</small>
                          </div>
                        ) : (
                          legacyPermissions.map((permission) => (
                            <div key={permission.id} className={styles.permissionBox} role="status">
                              <strong className={styles.warning}>
                                <ShieldAlert aria-hidden />
                                等待授权
                              </strong>
                              <span>
                                {`操作：${ACTION_LABEL[permission.action] ?? ACTION_LABEL.unknown}`}
                              </span>
                              <small>请求已保留，本轮不会自动批准。</small>
                            </div>
                          ))
                        ))}
                      {!view.sawEvent && request.state === 'accepted' && (
                        <p className={styles.note}>已提交，等待上游输出。</p>
                      )}
                      {view.sawEvent && !view.terminal && request.state === 'accepted' && (
                        <p className={styles.note}>正在等待执行结果。</p>
                      )}
                    </div>
                  </article>
                )
              })
            ) : detailError || (showSetup && (botMode ? Boolean(botPanel) : Boolean(targetPanel))) ? null : (
              <div className={styles.emptyChat}>
                <MessagesSquare aria-hidden />
                {!activeSessionId && (sending || activeError) ? (
                  <>
                    <strong>
                      {sending
                        ? '正在提交第一条消息'
                        : activeRetry
                          ? '等待确认提交结果'
                          : '请检查发送提示'}
                    </strong>
                    <span>{sending ? '收到确认后将显示会话。' : '草稿已保留。'}</span>
                  </>
                ) : (
                  <>
                    <strong>{activeSessionId ? '该会话还没有消息。' : '发送第一条消息'}</strong>
                    <span>
                      {activeSessionId
                        ? '在下方输入消息。'
                        : botMode
                          ? '选择 Bot 会话后，在下方输入消息。'
                          : '核对上方目标后，在下方输入消息。'}
                    </span>
                  </>
                )}
              </div>
            )}
          </div>
        </div>
        {!nav.narrow && reading && <div className={styles.jump}>{jumpButton}</div>}
        <div ref={composerRef} className={styles.composer}>
          <Textarea
            label="消息"
            aria-describedby={activeError ? `${hintId} ${errorId}` : hintId}
            disabled={continuationUnavailable}
            rows={3}
            placeholder="输入消息…"
            onFocus={() => {
              if (!activeSessionId && !botMode && target) setCollapsed(true)
            }}
            value={draft}
            onChange={(event) => {
              const value = event.target.value
              draftVersionSeq.current += 1
              const version = draftVersionSeq.current
              const ownerKey = activeSessionId ?? bindingKey
              setDrafts((current) => ({
                ...current,
                [draftKey]: {
                  text: value,
                  version,
                  targetKey: ownerKey,
                  references: current[draftKey]?.references ?? [],
                },
              }))
              setNotice('')
            }}
            onCompositionStart={() => {
              composing.current = true
            }}
            onCompositionEnd={() => {
              composing.current = false
            }}
            onKeyDown={handleKeyDown}
          />
          {draftReferenceStates.length > 0 && (
            <ul className={styles.toolList} aria-label="草稿引用">
              {draftReferenceStates.map(({ reference, staleness }, index) => {
                const staleDetailId = `${staleReasonId}-${index}`
                return (
                  <li key={referenceTargetKey(reference)} data-stale={staleness.stale || undefined}>
                    {reference.kind === 'file' ? <FileText aria-hidden /> : <GitCompare aria-hidden />}
                    <span>{referenceLabel(reference)}</span>
                    {staleness.stale ? (
                      <>
                        <span title={staleness.detail} aria-describedby={staleDetailId}>
                          <Badge tone="warning">
                            {`已失效 · ${REFERENCE_STALE_LABEL[staleness.reason]}`}
                          </Badge>
                        </span>
                        {/* The concrete reason is text for assistive technology, not only a tooltip. */}
                        <span id={staleDetailId} className={styles.visuallyHidden}>
                          {staleness.detail}
                        </span>
                      </>
                    ) : (
                      <Badge tone="neutral">随消息提交</Badge>
                    )}
                    <span className={styles.state}>
                      <Button
                        variant="quiet"
                        aria-label={`移除引用 ${referencePathLabel(reference)}`}
                        onClick={() => removeDraftReference(referenceTargetKey(reference))}
                      >
                        移除
                      </Button>
                    </span>
                  </li>
                )
              })}
            </ul>
          )}
          {activeError && (
            <p id={errorId} role="alert" className={styles.error}>
              {`上一次提交：${activeError}`}
            </p>
          )}
          {notice && (
            <p role="status" className={styles.notice}>
              {notice}
            </p>
          )}
          {retryForDraft && (
            <span role="status" className={styles.notice}>
              {`草稿未变，重试将复用请求 ID ${retryForDraft.requestId}。`}
            </span>
          )}
          {staleRetry && (
            <div role="status" className={styles.notice}>
              <span>
                {staleRetry.excerpt
                  ? `上一次片段提交（请求 ID ${staleRetry.requestId}）尚未确认。相同正文和引用将复用原请求 ID。`
                  : `上一次提交（请求 ID ${staleRetry.requestId}）${staleRetry.kind === 'uncertain' ? '结果不确定' : '仍在提交中'}；当前草稿已修改，再次发送会使用新的请求 ID。`}
              </span>{' '}
              <Button
                onClick={() => {
                  // Restore the whole previous submission (text + references)
                  // so the retry promise can match it again.
                  draftVersionSeq.current += 1
                  const version = draftVersionSeq.current
                  const ownerKey = activeSessionId ?? bindingKey
                  setDrafts((current) => ({
                    ...current,
                    [draftKey]: {
                      text: staleRetry.text,
                      version,
                      targetKey: ownerKey,
                      references: staleRetry.references,
                    },
                  }))
                }}
              >
                恢复上次提交文本
              </Button>
            </div>
          )}
          <div className={styles.composerActions}>
            <span id={hintId} className={styles.note}>
              {sendHint()}
            </span>
            <Button
              variant="primary"
              busy={sending}
              aria-describedby={hintId}
              disabled={!canSend}
              onClick={() => {
                void submitMessage()
              }}
            >
              {!sending && <ArrowUp aria-hidden />}
              {buttonLabel}
            </Button>
          </div>
        </div>
      </div>
      {filesPanelOpen && activeSessionId && (
        <SessionFiles
          key={activeSessionId}
          rootSession={visibleDetail?.isRootSession ? visibleDetail.session : undefined}
          draftGuard={guard}
          sessionId={activeSessionId}
          environmentId={activeSession?.environment_id ?? activeEnvironment?.id ?? ''}
          directory={activeSession?.canonical_directory ?? activeSession?.directory ?? ''}
          environmentStatus={activeEnvironment?.status ?? null}
          connectionGeneration={activeEnvironment?.connection_generation ?? null}
          connection={connection}
          onSessionExpired={onSessionExpired}
          renderExcerpt={renderExcerpt}
          onAddReference={addDraftReference}
          referenceStatus={draftReferenceStatus}
          onReferenceObserved={observeReference}
          beginReferenceRead={beginReferenceRead}
          onReferenceCandidateChange={noteFileCandidate}
        />
      )}
      {diffPanelOpen && activeSessionId && (
        <SessionDiff
          key={activeSessionId}
          sessionId={activeSessionId}
          environmentId={activeSession?.environment_id ?? activeEnvironment?.id ?? ''}
          directory={activeSession?.canonical_directory ?? activeSession?.directory ?? ''}
          environmentStatus={activeEnvironment?.status ?? null}
          connectionGeneration={activeEnvironment?.connection_generation ?? null}
          connection={connection}
          onSessionExpired={onSessionExpired}
          onAddReference={addDraftReference}
          referenceStatus={draftReferenceStatus}
          onReferenceObserved={observeReference}
          beginReferenceRead={beginReferenceRead}
          onReferenceCandidateChange={noteDiffCandidate}
          renderExcerpt={renderExcerpt}
        />
      )}
      {delegationsPanelOpen && activeSessionId && (
        <DelegationTree
          key={activeSessionId}
          locate={locate?.parent === activeSessionId ? locate : undefined}
          parentResults={delegationResults}
          sessionId={activeSessionId}
          connection={connection}
          environmentStatus={activeEnvironment?.status ?? null}
          environmentStatuses={Object.fromEntries((environments ?? []).map((environment) => [environment.id, environment.status]))}
          csrfToken={csrfToken}
          suspended={revalidate ? checking : undefined}
          refreshNonce={delegationRefreshNonce}
          renderChild={(node, status, refreshing) => {
            const environment = environments?.find(item => item.id === node.target_snapshot.environment_id)
            if (!environment || environment.status === 'revoked' ||
                environment.system_account !== node.target_snapshot.system_account) {
              return <span>子会话环境不可用。</span>
            }
            return (
              <ChildSession
                key={JSON.stringify([
                  node.delegation_id, node.parent_session_id, node.parent_delegation_id, node.child_session_id,
                  node.target_snapshot, node.controller_kind, node.controller_id, node.controller_epoch,
                  environment.device_name, environment.status, environment.connection_generation, connection,
                  activeEnvironment?.status, activeEnvironment?.connection_generation,
                ])}
                node={node}
                environment={environment}
                status={status}
                connection={connection}
                refreshing={refreshing}
                renderCopy={renderChildCopy}
                readHistory={readChildHistory}
                onSessionExpired={expireSession}
              />
            )
          }}
          onSnapshotUpdate={handleDelegationSnapshot}
          controllerSnapshots={Object.fromEntries(epochStore.current.snapshots)}
          tombstonedChildSessionIds={Array.from(epochStore.current.tombstones.keys())}
          onTakeoverRefresh={() => { activity.refresh(); setDetailReload((value) => value + 1) }}
          onSessionExpired={expireSession}
        />
      )}
    </section>
  )
}
