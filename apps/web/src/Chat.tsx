import { Badge, Button, Empty, Textarea } from '@clowder/ui'
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from 'react'
import {
  ArrowDown,
  ArrowUp,
  Bot,
  Check,
  ChevronDown,
  ChevronUp,
  Cpu,
  Folder,
  MessageSquare,
  MessagesSquare,
  Monitor,
  Plus,
  ShieldAlert,
  Wrench,
} from 'lucide-react'
import type { ChatTarget, TargetEnvironment } from './TargetSelection'
import styles from './App.module.css'

const MAX_ACTIVE_PENDING_EVENTS = 100
const MAX_ACTIVE_PENDING_BYTES = 32 * 1024

export interface ChatEventMessage {
  nonce: number
  data: unknown
}

interface ChatSession {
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
}

interface ChatRequest {
  request_id: string
  session_id: string
  text: string
  state: string
  error: string | null
  created_at?: number
  updated_at?: number
}

interface ChatHistoryEvent {
  request_id: string
  seq: number
  event: unknown
  created_at?: number
}

interface ChatDetail {
  session: ChatSession
  requests: ChatRequest[]
  events: ChatHistoryEvent[]
}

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
}

interface RetryRecord {
  requestId: string
  text: string
  kind: 'uncertain' | 'submitting'
  bindingKey: string
}

interface PendingSubmission {
  requestId: string
  sessionId: string | null
  submissionKey: string
  bindingKey: string
  text: string
  version: number
  epoch: number
}

interface SubmissionFeedback {
  requestId: string
  message: string
  retry?: RetryRecord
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

function parseSession(value: unknown): ChatSession | null {
  if (!isRecord(value)) return null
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
  return {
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
  }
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
  }
}

function parseDetail(value: unknown): ChatDetail | null {
  if (!isRecord(value)) return null
  const session = parseSession(value.session)
  if (!session || !Array.isArray(value.requests) || !Array.isArray(value.events)) return null
  const requests = value.requests.flatMap((item) => {
    const parsed = parseRequest(item)
    return parsed ? [parsed] : []
  })
  const events: ChatHistoryEvent[] = []
  for (const item of value.events) {
    if (!isRecord(item) || typeof item.request_id !== 'string' || typeof item.seq !== 'number')
      continue
    events.push({
      request_id: item.request_id,
      seq: item.seq,
      event: item.event,
      created_at: typeof item.created_at === 'number' ? item.created_at : undefined,
    })
  }
  events.sort((a, b) => a.seq - b.seq)
  return { session, requests, events }
}

function sessionSummaryFromJson(value: unknown): ChatSession[] {
  if (!isRecord(value) || !Array.isArray(value.sessions)) return []
  return value.sessions.flatMap((item) => {
    const parsed = parseSession(item)
    return parsed ? [parsed] : []
  })
}

function mergeEvents(
  base: ChatHistoryEvent[],
  incoming: ChatHistoryEvent[],
): ChatHistoryEvent[] {
  const bySeq = new Map<number, ChatHistoryEvent>()
  for (const item of base) bySeq.set(item.seq, item)
  for (const item of incoming) bySeq.set(item.seq, item)
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq)
}

function requestStateRank(state: string): number {
  if (state === 'accepted') return 3
  if (state === 'failed') return 2
  return 1
}

function mergeRequestState(existing: ChatRequest, fresh: ChatRequest): ChatRequest {
  const existingRank = requestStateRank(existing.state)
  const freshRank = requestStateRank(fresh.state)
  if (existingRank > freshRank) return existing
  if (freshRank > existingRank) return fresh
  return fresh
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

function mergeSessionLists(
  current: ChatSession[] | null,
  snapshot: ChatSession[],
  startedSeq: number,
  locallyConfirmed: Map<string, number>,
): ChatSession[] {
  if (!current) return snapshot
  const snapshotById = new Map(snapshot.map((item) => [item.id, item]))
  const ordered: ChatSession[] = []
  const seen = new Set<string>()
  for (const existing of current) {
    if (seen.has(existing.id)) continue
    const fresh = snapshotById.get(existing.id)
    if (fresh) {
      ordered.push({
        ...existing,
        ...fresh,
        first_message: fresh.first_message ?? existing.first_message,
      })
      seen.add(existing.id)
      continue
    }
    // The authoritative list no longer contains this session (for example a
    // first request that failed and hid the ghost session). Keep it only when
    // a local POST confirmed it after this list request started.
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

function classifyErrorState(
  response: Response,
  code: string,
  state: string | null,
): 'failed' | 'uncertain' | 'submitting' {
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

function chatErrorReason(code: string): string {
  switch (code) {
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
      return '运行环境连接已变化，旧选择已作废，请重新校验目标。'
    case 'login_unavailable':
      return 'Agent 工具未登录或上游凭据不可用。'
    case 'rate_limited':
      return '上游暂时限流。'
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
      return '提交请求失败。'
  }
}

function newRequestId(): string {
  const cryptoApi = globalThis.crypto as Crypto | undefined
  if (cryptoApi && typeof cryptoApi.randomUUID === 'function') {
    return cryptoApi.randomUUID()
  }
  const bytes = new Uint8Array(16)
  if (cryptoApi && typeof cryptoApi.getRandomValues === 'function') {
    cryptoApi.getRandomValues(bytes)
  } else {
    for (let index = 0; index < bytes.length; index += 1) {
      bytes[index] = Math.floor(Math.random() * 256)
    }
  }
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('')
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

function normalizedTerminal(status: string, error: string | null): { status: string; error: string | null } {
  // A success marker carrying an error category is contradictory; fail safe.
  if (status === 'succeeded' && error) {
    return { status: 'incomplete', error }
  }
  return { status, error }
}

function mergeTerminal(
  existing: { status: string; error: string | null } | null,
  next: { status: string; error: string | null },
): { status: string; error: string | null } {
  if (!existing) return next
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

function terminalLabel(
  status: string,
  error: string | null,
): { label: string; tone: 'success' | 'danger' | 'warning' } {
  switch (status) {
    case 'succeeded':
      if (error) return { label: '流已中断，未确认完成', tone: 'warning' }
      return { label: '已完成', tone: 'success' }
    case 'failed':
      return { label: error ? `执行失败（${error}）` : '执行失败', tone: 'danger' }
    case 'interrupted':
      return { label: error ? `已中断（${error}）` : '已中断', tone: 'warning' }
    default:
      return { label: '流已中断，未确认完成', tone: 'warning' }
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

function TargetHeader({
  session,
  target,
  children,
  pending,
}: {
  session: ChatSession | null
  target: ChatTarget | null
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
  return (
    <header className={styles.chatHeader} tabIndex={0} aria-label="当前目标">
      <div className={styles.targetInfo}>
        <h1>
          {device ? <Monitor aria-hidden /> : <MessagesSquare aria-hidden />}
          {device
            ? `${device} · ${account} · ${instance}`
            : pending
              ? '正在核对会话目标…'
              : '新会话'}
        </h1>
        {directory && (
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
        )}
        {session && (
          <details key={session.id} className={styles.identifiers}>
            <summary>会话详情</summary>
            <code>会话　{session.id}</code>
            <code>环境　{session.environment_id}</code>
            <span>{`模型：${session.provider_id} / ${session.model_id} / ${session.variant}`}</span>
          </details>
        )}
      </div>
      {children}
    </header>
  )
}

export function Chat({
  environments,
  csrfToken,
  connection,
  target,
  targetPanel,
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
  chatEvents: ChatEventMessage[]
  chatResync: number
  onChatEventsConsumed?: (throughNonce: number) => void
  onSessionExpired: () => void
}) {
  const [sessions, setSessions] = useState<ChatSession[] | null>(null)
  const [sessionsError, setSessionsError] = useState('')
  const [reloadSessions, setReloadSessions] = useState(0)
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null)
  const [detail, setDetail] = useState<ChatDetail | null>(null)
  const [detailReload, setDetailReload] = useState(0)
  const [detailError, setDetailError] = useState('')
  const [detailLoading, setDetailLoading] = useState(false)
  const [drafts, setDrafts] = useState<Record<string, DraftEntry>>({})
  const [sendingKeys, setSendingKeys] = useState<Record<string, boolean>>({})
  const [feedback, setFeedback] = useState<Record<string, SubmissionFeedback>>({})
  const pendingSubmissions = useRef(new Map<string, PendingSubmission>())
  const [notice, setNotice] = useState('')
  const composing = useRef(false)
  const draftVersionSeq = useRef(0)
  const detailEpoch = useRef(0)
  const selectionEpoch = useRef(0)
  const processedEventNonce = useRef(0)
  const activePending = useRef<{ sessionId: string; events: ChatHistoryEvent[] } | null>(null)
  const activeOverflow = useRef<{ sessionId: string; seq: number } | null>(null)
  const requestRefresh = useRef<{ sessionId: string; seq: number } | null>(null)
  const listRequestSeq = useRef(0)
  const locallyConfirmedSessions = useRef<Map<string, number>>(new Map())
  const previousResync = useRef(chatResync)
  const previousConnection = useRef(connection)
  const activeSessionIdRef = useRef<string | null>(null)
  activeSessionIdRef.current = activeSessionId
  const detailRef = useRef<ChatDetail | null>(null)
  detailRef.current = detail

  const hasEnvironments = environments !== null && environments.length > 0
  const bindingKey = targetBindingKey(target)
  const draftKey = activeSessionId ?? 'new'
  const submissionKey = activeSessionId
    ? `session:${activeSessionId}`
    : `new:${bindingKey}`
  const currentSubmissionKey = useRef(submissionKey)
  currentSubmissionKey.current = submissionKey
  const draft = drafts[draftKey]?.text ?? ''
  const activeError = feedback[submissionKey]?.message ?? ''
  const activeRetry = feedback[submissionKey]?.retry
  const currentRetryBinding = activeSessionId ?? bindingKey
  const retryForDraft =
    activeRetry && activeRetry.text === draft && activeRetry.bindingKey === currentRetryBinding
      ? activeRetry
      : null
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

  const previousBindingKey = useRef(bindingKey)
  useEffect(() => {
    if (bindingKey === previousBindingKey.current) return
    previousBindingKey.current = bindingKey
    // Top target selection only affects the new-session composer. Existing
    // conversations stay bound to their own session id and persisted target.
    if (activeSessionIdRef.current === null) selectionEpoch.current += 1
  }, [bindingKey])

  // A POST, the persisted snapshot and a WSS event can arrive in any order.
  // Only the attempt still owning this request can settle its composer.
  const confirmSubmission = useCallback(
    (requestId: string, sessionId: string, text?: string) => {
      const pending = pendingSubmissions.current.get(requestId)
      if (
        !pending ||
        (pending.sessionId && pending.sessionId !== sessionId) ||
        (text !== undefined && pending.text !== text)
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
      setFeedback((current) => {
        if (current[key]?.requestId !== requestId) return current
        const next = { ...current }
        delete next[key]
        return next
      })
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
    [],
  )

  const loadSessionDetail = useCallback(
    async (sessionId: string) => {
      const epoch = ++detailEpoch.current
      setDetailLoading(true)
      setDetailError('')
      try {
        const response = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}`, {
          credentials: 'same-origin',
        })
        if (epoch !== detailEpoch.current) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (!response.ok) {
          setDetailError('无法加载会话历史，请稍后重试。')
          return
        }
        const data: unknown = await response.json()
        if (epoch !== detailEpoch.current) return
        const parsed = parseDetail(data)
        if (!parsed || parsed.session.id !== sessionId) {
          setDetailError('会话历史格式无效，已停止使用该响应。')
          return
        }
        for (const request of parsed.requests) {
          if (request.state === 'accepted' && request.session_id === sessionId) {
            confirmSubmission(request.request_id, sessionId, request.text)
          }
        }
        setDetail((current) => {
          if (current && current.session.id === parsed.session.id) {
            return {
              ...current,
              session: parsed.session,
              requests: mergeRequests(current.requests, parsed.requests),
              events: mergeEvents(current.events, parsed.events),
            }
          }
          return parsed
        })
      } catch {
        if (epoch === detailEpoch.current) {
          setDetailError('无法连接服务器，加载会话历史失败，请稍后重试。')
        }
      } finally {
        if (epoch === detailEpoch.current) setDetailLoading(false)
      }
    },
    [onSessionExpired, confirmSubmission],
  )

  const startNewSession = useCallback(() => {
    selectionEpoch.current += 1
    setNotice('')
    setActiveSessionId(null)
    setDetail(null)
    setDetailError('')
    setDetailReload((value) => value + 1)
  }, [])

  useEffect(() => {
    if (!hasEnvironments) {
      setSessions([])
      return
    }
    let cancelled = false
    const startedSeq = ++listRequestSeq.current
    setSessionsError('')
    async function loadSessions() {
      try {
        const response = await fetch('/api/sessions', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (!response.ok) {
          setSessionsError('无法加载会话列表，请稍后重试。')
          return
        }
        const data: unknown = await response.json()
        if (cancelled) return
        const snapshot = sessionSummaryFromJson(data)
        if (
          !isRecord(data) ||
          !Array.isArray(data.sessions) ||
          snapshot.length !== data.sessions.length
        ) {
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
          startNewSession()
        }
        setSessions((current) =>
          mergeSessionLists(current, snapshot, startedSeq, locallyConfirmedSessions.current),
        )
      } catch {
        if (!cancelled) setSessionsError('无法连接服务器，加载会话列表失败，请稍后重试。')
      }
    }
    void loadSessions()
    return () => {
      cancelled = true
    }
  }, [hasEnvironments, reloadSessions, onSessionExpired, startNewSession])

  // Register every queued WSS event in order; a render batch can contain more
  // than one delta/tool/terminal frame and none may be dropped. Only the active
  // session keeps event payloads; unopened sessions reload from history when opened.
  useEffect(() => {
    if (chatEvents.length === 0) return
    let progressed = false
    let activeId = activeSessionIdRef.current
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
      const entry: ChatHistoryEvent = { request_id: requestId, seq, event: data.event }
      if (sessionId === activeId) {
        const batch = activeBatches.get(sessionId) ?? []
        if (!batch.some((item) => item.seq === seq)) batch.push(entry)
        activeBatches.set(sessionId, batch)
      }
    }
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
    if (progressed) onChatEventsConsumed?.(processedEventNonce.current)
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
        confirmSubmission(event.request_id, activeSessionId, request.text)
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
    if (activeSessionIdRef.current) {
      setDetailReload((value) => value + 1)
      setNotice('实时事件存在缺口，已重新加载当前会话历史。')
    }
  }, [chatResync])

  useEffect(() => {
    const previous = previousConnection.current
    previousConnection.current = connection
    if (connection === 'connected' && previous !== 'connected' && activeSessionIdRef.current) {
      setDetailReload((value) => value + 1)
    }
  }, [connection])

  useEffect(() => {
    if (!activeSessionId) {
      detailEpoch.current += 1
      setDetail(null)
      activePending.current = null
      setDetailError('')
      setDetailLoading(false)
      return
    }
    if (activePending.current && activePending.current.sessionId !== activeSessionId) {
      activePending.current = null
    }
    if (activeOverflow.current && activeOverflow.current.sessionId !== activeSessionId) {
      activeOverflow.current = null
    }
    setDetail((current) => (current && current.session.id === activeSessionId ? current : null))
    void loadSessionDetail(activeSessionId)
  }, [activeSessionId, detailReload, loadSessionDetail])

  const selectSession = (sessionId: string) => {
    selectionEpoch.current += 1
    setNotice('')
    setActiveSessionId(sessionId)
    setDetailReload((value) => value + 1)
  }

  const canSend =
    !sending &&
    draft.trim().length > 0 &&
    connection === 'connected' &&
    (activeSessionId
      ? Boolean(
          visibleDetail?.requests[0]?.state !== 'failed' &&
          activeEnvironment &&
          activeEnvironment.status === 'online' &&
          typeof activeEnvironment.connection_generation === 'number' &&
          activeEnvironment.connection_generation > 0,
        )
      : Boolean(target))

  async function submitMessage() {
    if (!canSend || composing.current) return
    const startSessionId = activeSessionId
    const startDraftKey = draftKey
    const startDraftVersion = drafts[startDraftKey]?.version ?? 0
    const startSubmissionKey = submissionKey
    const startBindingKey = startSessionId ?? bindingKey
    // A newer first send supersedes the previous auto-open intent, even on
    // the same target. Both requests can still appear in the list.
    if (!startSessionId) selectionEpoch.current += 1
    const startEpoch = selectionEpoch.current
    const text = draft
    if (!text.trim()) return
    const requestId = retryForDraft?.requestId ?? newRequestId()
    const pending = {
      requestId,
      text,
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
      const retry = kind ? { requestId, text, kind, bindingKey: startBindingKey } : undefined
      setFeedback((current) => ({
        ...current,
        [startSubmissionKey]: { requestId, message, retry },
      }))
    }
    setSendingKeys((current) => ({ ...current, [startSubmissionKey]: true }))
    setFeedback((current) => {
      if (!current[startSubmissionKey]) return current
      const next = { ...current }
      delete next[startSubmissionKey]
      return next
    })
    if (startEpoch === selectionEpoch.current) setNotice('')
    // Mark the draft as owned by this submission target without changing its
    // edit version. A later edit bumps the version and cannot be cleared by
    // this response; a concurrent submission on another target takes ownership.
    setDrafts((current) => {
      const entry = current[startDraftKey]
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
        }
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
      const response = await fetch('/api/sessions', {
        method: 'POST',
        credentials: 'same-origin',
        headers: {
          'Content-Type': 'application/json',
          'X-CSRF-Token': csrfToken,
        },
        body: JSON.stringify(body),
      })
      if (response.status === 401) {
        onSessionExpired()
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
        locallyConfirmedSessions.current.set(session.id, listRequestSeq.current)
        setSessions((current) => {
          const list = current ?? []
          const existing = list.findIndex((item) => item.id === session.id)
          const next = [...list]
          if (existing >= 0) {
            const previous = list[existing]!
            next[existing] = {
              ...previous,
              ...session,
              first_message: session.first_message ?? previous.first_message,
            }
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
      const reason = chatErrorReason(info.code)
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
        report(`${reason} 消息未提交，请保留输入后重试。`)
      } else if (outcome === 'submitting') {
        report(`${reason} 请求仍在提交中。`, 'submitting')
      } else {
        report(`${reason} 提交结果不确定，消息可能已提交。`, 'uncertain')
      }
    } catch {
      report('提交结果不确定：无法连接服务器，消息可能已提交。', 'uncertain')
    } finally {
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
  const [collapsed, setCollapsed] = useState(false)
  useEffect(() => {
    if (!target) setCollapsed(false)
  }, [target])
  const showSetup = !activeSessionId && (!target || !collapsed)
  const hintId = useId()
  const errorId = useId()
  function sendHint() {
    if (connection === 'connecting') return '实时连接建立中，请稍候再发送；历史与草稿会保留。'
    if (connection === 'reconnecting') return '实时连接已断开，恢复后再发送；历史与草稿会保留。'
    if (!activeSessionId && !target) return '可以先写草稿，选好目标并校验目录后再发送。'
    if (activeSessionId && activeEnvironment && activeEnvironment.status !== 'online')
      return `运行环境当前${ENVIRONMENT_STATUS_LABEL[activeEnvironment.status]}，不能发送新消息，历史仍可查看。`
    if (activeSessionId && visibleDetail?.requests[0]?.state === 'failed')
      return '首条消息未提交，请新建会话后重试。'
    if (activeSessionId && !activeEnvironment?.connection_generation)
      return '暂时无法确认运行环境，请等待连接恢复。'
    if (sending) return '正在提交，请稍候。'
    return draft.trim() ? 'Enter 发送，Shift + Enter 换行' : '输入消息后可发送，Shift + Enter 换行'
  }

  const buttonLabel = sending
    ? '正在发送…'
    : retryForDraft?.kind === 'uncertain'
      ? '重试提交'
      : retryForDraft?.kind === 'submitting'
        ? '继续提交'
        : '发送'

  return (
    <section className={styles.chatGrid} aria-label="对话">
      <aside className={styles.sessionList} aria-label="会话导航">
        <div className={styles.statusRow}>
          <h2>会话列表</h2>
          <Button onClick={startNewSession}>
            <Plus aria-hidden />
            新会话
          </Button>
        </div>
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
        ) : sessions.length === 0 ? (
          <Empty title="暂无会话">
            <span>选好目标并发送第一条消息后会创建一条 Clowder 会话。</span>
          </Empty>
        ) : (
          <ul className={styles.sessionItems}>
            {sessions.map((session) => (
              <li key={session.id}>
                <button
                  type="button"
                  className={styles.sessionButton}
                  title={`${session.first_message ?? ''} · ${session.device_name} · ${session.system_account} · ${session.instance_id} · ${session.id}`}
                  aria-current={session.id === activeSessionId ? 'page' : undefined}
                  onClick={() => selectSession(session.id)}
                >
                  {session.id === activeSessionId ? (
                    <Check aria-hidden />
                  ) : (
                    <MessageSquare aria-hidden />
                  )}
                  <span className={styles.sessionText}>
                    <strong>{session.first_message?.trim() || '尚无消息'}</strong>
                    <small>
                      {session.device_name} · {session.system_account} · {session.instance_id}
                    </small>
                    <span className={styles.visuallyHidden}>{session.id}</span>
                  </span>
                  {drafts[session.id]?.text && <small>草稿</small>}
                </button>
              </li>
            ))}
          </ul>
        )}
      </aside>
      <div className={styles.conversation}>
        <TargetHeader
          pending={Boolean(activeSessionId)}
          session={activeSession}
          target={activeSessionId ? null : target}
        >
          {activeEnvironment && (
            <span className={styles.presence} data-state={activeEnvironment.status}>
              {ENVIRONMENT_STATUS_LABEL[activeEnvironment.status]}
            </span>
          )}
          {!activeSessionId && target && targetPanel && (
            <Button aria-expanded={showSetup} onClick={() => setCollapsed(!collapsed)}>
              {showSetup ? <ChevronUp aria-hidden /> : <ChevronDown aria-hidden />}
              {showSetup ? '收起设置' : '修改目标'}
            </Button>
          )}
        </TargetHeader>
        {activeSessionId && detailError && (
          <div className={styles.environmentError}>
            <p role="alert" className={styles.error}>
              {detailError}
            </p>
            <Button onClick={() => setDetailReload((value) => value + 1)}>重试</Button>
          </div>
        )}
        <div
          className={styles.messageHistory}
          ref={viewport}
          role="region"
          aria-label="消息历史"
          tabIndex={0}
        >
          <div ref={thread} className={styles.thread}>
            <div hidden={!showSetup}>{targetPanel}</div>
            {activeSessionId && detailLoading && !visibleDetail ? (
              <p role="status" className={styles.note}>
                正在加载会话历史…
              </p>
            ) : visibleDetail && visibleDetail.requests.length > 0 ? (
              visibleDetail.requests.map((request) => {
                const stateInfo = requestStateLabel(request.state)
                const events = visibleDetail.events.filter(
                  (item) => item.request_id === request.request_id,
                )
                const view = assistantView(events)
                const result = view.terminal
                  ? terminalLabel(view.terminal.status, view.terminal.error)
                  : null
                return (
                  <article key={request.request_id} className={styles.turn} aria-label="一轮对话">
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
                    </div>
                    <div className={styles.assistantMessage}>
                      <div className={styles.lineHeader}>
                        <Bot aria-hidden />
                        <strong>Agent</strong>
                        <span className={styles.state} aria-live="polite" aria-atomic="true">
                          {result ? (
                            <span data-tone={result.tone}>
                              {result.tone === 'success' && <Check aria-hidden />}
                              {result.label}
                            </span>
                          ) : request.state === 'accepted' ? (
                            <span>{view.started ? '运行中' : '已提交，等待执行'}</span>
                          ) : null}
                        </span>
                      </div>
                      {request.state !== 'accepted' && !view.sawEvent && (
                        <p className={styles.note}>
                          {request.state === 'failed'
                            ? `消息未提交：${chatErrorReason(request.error ?? 'query_failed')}`
                            : request.state === 'uncertain'
                              ? '提交结果不确定：消息可能已被接受，尚未收到执行确认。'
                              : '正在提交，尚未收到接受确认。'}
                        </p>
                      )}
                      {view.texts.map((text) => (
                        <div key={text.id} className={styles.messageText}>
                          {text.text}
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
                      {view.permissions.length > 0 &&
                        (view.terminal && view.terminal.status !== 'incomplete' ? (
                          <div className={styles.permissionBox} role="status">
                            <Badge tone="neutral">授权历史</Badge>
                            {view.permissions.map((permission) => (
                              <span key={permission.id}>
                                {`操作：${ACTION_LABEL[permission.action] ?? ACTION_LABEL.unknown}`}
                              </span>
                            ))}
                            <small>本轮已有明确终态，不再显示等待授权提示。</small>
                          </div>
                        ) : (
                          view.permissions.map((permission) => (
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
            ) : detailError || (showSetup && targetPanel) ? null : (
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
                      {activeSessionId ? '在下方输入消息。' : '核对上方目标后，在下方输入消息。'}
                    </span>
                  </>
                )}
              </div>
            )}
          </div>
        </div>
        {reading && (
          <div className={styles.jump}>
            <Button onClick={jumpToEnd}>
              <ArrowDown aria-hidden />
              回到底部
            </Button>
          </div>
        )}
        <div className={styles.composer}>
          <Textarea
            label="消息"
            aria-describedby={activeError ? `${hintId} ${errorId}` : hintId}
            rows={3}
            placeholder="输入消息…"
            onFocus={() => {
              if (!activeSessionId && target) setCollapsed(true)
            }}
            value={draft}
            onChange={(event) => {
              const value = event.target.value
              draftVersionSeq.current += 1
              const version = draftVersionSeq.current
              const ownerKey = activeSessionId ?? bindingKey
              setDrafts((current) => ({
                ...current,
                [draftKey]: { text: value, version, targetKey: ownerKey },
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
                {`上一次提交（请求 ID ${staleRetry.requestId}）${staleRetry.kind === 'uncertain' ? '结果不确定' : '仍在提交中'}；当前草稿已修改，再次发送会使用新的请求 ID。`}
              </span>{' '}
              <Button
                onClick={() => {
                  draftVersionSeq.current += 1
                  const version = draftVersionSeq.current
                  const ownerKey = activeSessionId ?? bindingKey
                  setDrafts((current) => ({
                    ...current,
                    [draftKey]: {
                      text: staleRetry.text,
                      version,
                      targetKey: ownerKey,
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
    </section>
  )
}
