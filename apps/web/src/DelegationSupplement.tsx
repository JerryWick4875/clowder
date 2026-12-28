import { Button } from '@clowder/ui'
import { useEffect, useMemo, useRef, useState } from 'react'
import type { ChildSnapshot } from './DelegationCancel'
import type { DelegationNode, DelegationQueuedSupplement } from './DelegationTree'
import styles from './DelegationSupplement.module.css'

export type SupplementPhase = 'ready' | 'submitting' | 'awaiting_projection' | 'error' | 'blocked'

export type SupplementNode = Pick<
  DelegationNode,
  | 'delegation_id'
  | 'state'
  | 'needs_verification'
  | 'child_session_id'
  | 'controller_kind'
  | 'controller_id'
  | 'controller_epoch'
  | 'queued_supplements'
  | 'cancel_operations'
>

export interface DelegationSupplementProps {
  node: SupplementNode
  technical?: boolean
  targetEnvironmentId: string | null
  environmentStatuses: Readonly<Record<string, 'online' | 'offline' | 'revoked'>>
  /** Defensive unit-test input; Tree never fabricates this from projection. */
  unsupported?: boolean
  checking?: boolean
  connection: 'connecting' | 'connected' | 'reconnecting'
  csrfToken: string
  childSnapshot?: ChildSnapshot | null
  tombstonedChildSessionIds?: readonly string[]
  onRefresh: () => void | Promise<void>
  onSessionExpired: () => void
  onControllerConflict?: (event: {
    reason: string
    child_session_id?: string
    invalidateChildSessionIds?: string[]
  }) => void | Promise<void>
  broadcastSource: string
}

interface ParsedSupplementSuccess {
  delegation_id: string
  child_session_id: string
  queue_id: string
  seq: number
  state: QueueState
  text: string
  controller_epoch: number
  error_code: string | null
  materialized_request_id: string | null
  idempotent_replay: boolean
  created_at: number
  updated_at: number
}

interface StaleBlockState {
  delegationId: string
  controllerKind: string
  controllerId: string
  controllerEpoch: number
}

interface QuotaBlockState {
  delegationId: string
  snapshotRef: DelegationQueuedSupplement[]
}

const MAX_TEXT_UTF8_BYTES = 6000
const MAX_BODY_UTF8_BYTES = 16384
const MAX_ACTIVE_QUEUE_ITEMS = 16

const ACTIVE_QUEUE_STATES = new Set(['queued', 'dispatching', 'uncertain'])
const CONVERGED_QUEUE_STATES = new Set(['materialized', 'cancelled', 'epoch_invalidated', 'failed'])
const TERMINAL_DELEGATION_STATES = new Set(['succeeded', 'failed', 'cancelled', 'incomplete'])

type QueueState =
  | 'queued'
  | 'dispatching'
  | 'uncertain'
  | 'epoch_invalidated'
  | 'cancelled'
  | 'failed'
  | 'materialized'

const QUEUE_STATE_LABEL: Record<QueueState, string> = {
  queued: '排队中',
  dispatching: '派发中',
  uncertain: '结果未确认',
  epoch_invalidated: '控制代次失效',
  cancelled: '已取消',
  failed: '失败',
  materialized: '已物化',
}

const QUEUE_ITEM_ERROR_LABEL: Readonly<Record<string, string>> = {
  invalid_request: '请求无效',
  invalid_delegation: '委派标识无效',
  not_found: '目标不存在或不可见',
  stale_controller_epoch: '控制权代次已变化',
  already_terminal: '委派已结束',
  delegation_uncertain: '结果未确认，委派状态不确定',
  binding_mismatch: '目标绑定不一致',
  execution_account_mismatch: '执行账号不一致',
  environment_revoked: '目标运行环境已撤销',
  environment_offline: '目标运行环境未在线',
  environment_mismatch: '目标运行环境不匹配',
  target_unavailable: '目标当前不可用',
  generation_mismatch: '连接代次已变化',
  invalid_state_transition: '当前状态不允许派发',
  cancel_unconfirmed: '取消结果未确认',
  capability_unsupported: '当前能力不支持补充',
  limit_exceeded: '超出服务端限制',
  frame_too_large: '请求内容过大',
  internal_error: '服务器内部错误',
}

const POST_SUCCESS_KEYS = [
  'delegation_id',
  'child_session_id',
  'queue_id',
  'seq',
  'state',
  'text',
  'controller_epoch',
  'error_code',
  'materialized_request_id',
  'idempotent_replay',
  'created_at',
  'updated_at',
] as const

const BROWSER_ACCOUNT_ID_RE = /^account:[1-9][0-9]*$/
const textEncoder = new TextEncoder()
let fallbackKeyCounter = 0

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function isValidEpoch(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 1
}

function isPositiveInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 1
}

function isNonNegativeInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0
}

function isQueueState(value: unknown): value is QueueState {
  return typeof value === 'string' && Object.prototype.hasOwnProperty.call(QUEUE_STATE_LABEL, value)
}

function isPromiseLike(value: unknown): value is PromiseLike<void> {
  return Boolean(value && typeof (value as PromiseLike<unknown>).then === 'function')
}

function isAbortError(error: unknown): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'name' in error &&
    (error as { name?: unknown }).name === 'AbortError'
  )
}

function hasControlChars(value: string): boolean {
  for (const ch of value) {
    const cp = ch.codePointAt(0) ?? 0
    if (cp <= 31 || cp === 127) return true
  }
  return false
}

export function isBrowserAccountController(node: SupplementNode): boolean {
  return node.controller_kind === 'http_browser' && BROWSER_ACCOUNT_ID_RE.test(node.controller_id)
}

function hasValidCompleteSnapshot(
  node: SupplementNode,
  snapshot: ChildSnapshot | null | undefined,
): snapshot is ChildSnapshot {
  return Boolean(
    snapshot &&
      node.child_session_id !== null &&
      node.child_session_id.length > 0 &&
      snapshot.childSessionId === node.child_session_id &&
      snapshot.controllerKind === node.controller_kind &&
      snapshot.controllerId === node.controller_id &&
      snapshot.controllerEpoch === node.controller_epoch &&
      isValidEpoch(snapshot.controllerEpoch),
  )
}

function hasExactKeys(record: Record<string, unknown>, expected: readonly string[]): boolean {
  const actual = Object.keys(record)
  if (actual.length !== expected.length) return false
  for (const key of expected) {
    if (!Object.prototype.hasOwnProperty.call(record, key)) return false
  }
  return true
}

function safeErrorCode(body: unknown): string {
  if (!isRecord(body) || typeof body.error !== 'string') return ''
  return body.error
}

function generateIdempotencyKey(): string {
  try {
    if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
      const uuid = crypto.randomUUID().trim()
      if (uuid.length >= 1 && uuid.length <= 200 && !hasControlChars(uuid)) {
        return uuid
      }
    }
  } catch {
    // Fall back to a safe local unique key when randomUUID is missing or throws.
  }
  fallbackKeyCounter += 1
  const randomPart = Math.random().toString(36).slice(2, 12)
  const raw = `sup-${Date.now().toString(36)}-${fallbackKeyCounter.toString(36)}-${randomPart}`
  const safe = Array.from(raw)
    .filter((ch) => {
      const cp = ch.codePointAt(0) ?? 0
      return cp > 31 && cp !== 127
    })
    .join('')
    .trim()
    .slice(0, 200)
  return safe.length > 0 ? safe : `sup-fallback-${fallbackKeyCounter}`
}

function parseSupplementSuccess(
  body: unknown,
  httpStatus: number,
  expectedDelegationId: string,
  expectedText: string,
): ParsedSupplementSuccess | null {
  if (httpStatus !== 200 && httpStatus !== 202) return null
  if (!isRecord(body) || !hasExactKeys(body, POST_SUCCESS_KEYS)) return null
  if (
    !isNonEmptyString(body.delegation_id) ||
    body.delegation_id !== expectedDelegationId ||
    !isNonEmptyString(body.child_session_id) ||
    !isNonEmptyString(body.queue_id) ||
    !isPositiveInteger(body.seq) ||
    !isQueueState(body.state) ||
    typeof body.text !== 'string' ||
    body.text !== expectedText ||
    !isValidEpoch(body.controller_epoch) ||
    !(body.error_code === null || typeof body.error_code === 'string') ||
    !(body.materialized_request_id === null || typeof body.materialized_request_id === 'string') ||
    typeof body.idempotent_replay !== 'boolean' ||
    !isNonNegativeInteger(body.created_at) ||
    !isNonNegativeInteger(body.updated_at)
  ) {
    return null
  }
  if (httpStatus === 202 && !ACTIVE_QUEUE_STATES.has(body.state)) return null
  if (httpStatus === 200 && (body.idempotent_replay !== true || !CONVERGED_QUEUE_STATES.has(body.state))) {
    return null
  }
  return {
    delegation_id: body.delegation_id,
    child_session_id: body.child_session_id,
    queue_id: body.queue_id,
    seq: body.seq,
    state: body.state,
    text: body.text,
    controller_epoch: body.controller_epoch,
    error_code: body.error_code,
    materialized_request_id: body.materialized_request_id,
    idempotent_replay: body.idempotent_replay,
    created_at: body.created_at,
    updated_at: body.updated_at,
  }
}

function mapHttpErrorMessage(status: number, code: string): string {
  if (status === 400) {
    switch (code) {
      case 'invalid_query':
        return '请求参数格式错误，未提交，请保留文本后核对。'
      case 'invalid_delegation':
        return '委派标识无效，无法补充。'
      case 'invalid_idempotency_key':
        return '请求幂等标识无效，请重新提交以生成新标识。'
      case 'invalid_request':
        return '补充内容、控制代次或请求体格式无效，请检查后重试。'
      default:
        return '请求无效，请保留文本后手动核对。'
    }
  }
  if (status === 401) {
    return '登录已失效，请重新登录。'
  }
  if (status === 403) {
    if (code === 'cross_origin' || code === 'invalid_csrf') {
      return '请求安全校验失败，请刷新页面后重试。'
    }
    if (code === 'forbidden') {
      return '无权补充当前委派。'
    }
    return '请求权限或安全校验失败，请刷新页面后重试。'
  }
  if (status === 404) {
    return '委派不存在或不可见，请以最新调用树为准。'
  }
  if (status === 409) {
    switch (code) {
      case 'stale_controller_epoch':
        return '控制权代次已变化，请刷新调用树后再操作。'
      case 'idempotency_conflict':
      case 'request_key_conflict':
        return '该请求标识已用于其他内容，请重新提交以生成新标识。'
      case 'already_terminal':
        return '委派已结束，请以最新调用树为准。'
      case 'delegation_uncertain':
        return '结果未确认，委派状态不确定，请以最新调用树为准。'
      case 'binding_mismatch':
        return '子会话绑定尚未确认，请以最新调用树为准。'
      case 'execution_account_mismatch':
      case 'environment_revoked':
      case 'environment_offline':
      case 'environment_mismatch':
      case 'target_unavailable':
      case 'generation_mismatch':
        return '目标运行环境不可用或绑定已变化，请核对最新调用树。'
      case 'invalid_state_transition':
        return '当前状态不允许补充，请以最新调用树为准。'
      default:
        return '当前状态存在冲突，请以最新调用树为准。'
    }
  }
  if (status === 413) {
    return '请求内容过大，请缩短文本后重试'
  }
  if (status === 422) {
    if (code === 'limit_exceeded') return '文本超过 6000 UTF-8 bytes'
    if (code === 'capability_unsupported') return '当前能力不支持补充'
    return '补充请求未被接受，请保留文本后核对。'
  }
  if (status === 429) {
    return '队列已满'
  }
  if (status >= 500) {
    return '服务器未确认，请刷新核对'
  }
  return '未确认，请手动刷新核对'
}

function safeQueueItemErrorCopy(errorCode: string): string {
  if (Object.prototype.hasOwnProperty.call(QUEUE_ITEM_ERROR_LABEL, errorCode)) {
    return QUEUE_ITEM_ERROR_LABEL[errorCode] ?? '队列项失败，错误详情不可用'
  }
  return '队列项失败，错误详情不可用'
}

function queueStateLabel(state: string): string {
  if (isQueueState(state)) {
    return `${QUEUE_STATE_LABEL[state]}（${state}）`
  }
  return '队列项失败，错误详情不可用'
}

function computeIdentityKey(node: SupplementNode): string {
  return [
    node.delegation_id,
    node.child_session_id ?? '',
    node.controller_kind,
    node.controller_id,
    String(node.controller_epoch),
  ].join('|')
}

export function DelegationSupplement({
  node,
  technical = false,
  targetEnvironmentId,
  environmentStatuses,
  unsupported = false,
  checking,
  connection,
  csrfToken,
  childSnapshot = null,
  tombstonedChildSessionIds = [],
  onRefresh,
  onSessionExpired,
  onControllerConflict,
  broadcastSource,
}: DelegationSupplementProps) {
  const [text, setText] = useState('')
  const [phase, setPhase] = useState<SupplementPhase>('ready')
  const [message, setMessage] = useState('')
  const [staleBlocked, setStaleBlocked] = useState<StaleBlockState | null>(null)
  const [quotaFullBlocked, setQuotaFullBlocked] = useState<QuotaBlockState | null>(null)
  const [unavailableBy404, setUnavailableBy404] = useState(false)
  const [pendingAccepted, setPendingAccepted] = useState<{ queueId: string; replay: boolean } | null>(null)
  const [refreshFailedAfterAccept, setRefreshFailedAfterAccept] = useState(false)
  const [manualRefreshing, setManualRefreshing] = useState(false)

  const mountedRef = useRef(false)
  const busyRef = useRef(false)
  const composingRef = useRef(false)
  const controllerRef = useRef<AbortController | null>(null)
  const generationRef = useRef(0)

  const identityKey = computeIdentityKey(node)
  const previousDelegationIdRef = useRef(node.delegation_id)
  const previousResetKeyRef = useRef(`${identityKey}|${connection}|${targetEnvironmentId ?? ''}`)

  const tombstoned =
    node.child_session_id !== null &&
    tombstonedChildSessionIds.includes(node.child_session_id)
  const snapshotValid = hasValidCompleteSnapshot(node, childSnapshot)

  // Mount / StrictMode cleanup / unmount abort.
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      generationRef.current += 1
      controllerRef.current?.abort()
      controllerRef.current = null
      busyRef.current = false
    }
  }, [])

  // Abort in-flight work and discard late responses on delegation / identity / connection / target changes.
  useEffect(() => {
    const resetKey = `${identityKey}|${connection}|${targetEnvironmentId ?? ''}`
    const delegationChanged = previousDelegationIdRef.current !== node.delegation_id
    const contextChanged = previousResetKeyRef.current !== resetKey
    previousDelegationIdRef.current = node.delegation_id
    previousResetKeyRef.current = resetKey
    if (!contextChanged && !delegationChanged) return

    generationRef.current += 1
    controllerRef.current?.abort()
    controllerRef.current = null
    busyRef.current = false

    if (delegationChanged) {
      setText('')
      setStaleBlocked(null)
      setQuotaFullBlocked(null)
      setUnavailableBy404(false)
      setPendingAccepted(null)
      setRefreshFailedAfterAccept(false)
      setPhase('ready')
      setMessage('')
      return
    }

    // Context changed on the same delegation (e.g. connection dropped or epoch updated):
    // preserve text so user input is never lost, and keep staleBlocked managed by its own release effect.
    setPhase((current) => (current === 'submitting' || current === 'awaiting_projection' ? 'ready' : current))
  }, [connection, identityKey, node.delegation_id, targetEnvironmentId])

  // Release staleBlocked ONLY when authoritative projection returns valid matching snapshot,
  // no tombstone, AND controller identity or epoch actually changed relative to the rejected request.
  useEffect(() => {
    if (!staleBlocked) return
    if (staleBlocked.delegationId !== node.delegation_id) {
      setStaleBlocked(null)
      return
    }
    const controllerActuallyChanged =
      node.controller_kind !== staleBlocked.controllerKind ||
      node.controller_id !== staleBlocked.controllerId ||
      node.controller_epoch !== staleBlocked.controllerEpoch
    if (controllerActuallyChanged && snapshotValid && !tombstoned) {
      setStaleBlocked(null)
      setPhase('ready')
      setMessage('')
    }
  }, [
    node.controller_epoch,
    node.controller_id,
    node.controller_kind,
    node.delegation_id,
    snapshotValid,
    staleBlocked,
    tombstoned,
  ])

  // Release local 429 block when the next authoritative projection updates queued_supplements.
  useEffect(() => {
    if (!quotaFullBlocked) return
    if (
      quotaFullBlocked.delegationId !== node.delegation_id ||
      quotaFullBlocked.snapshotRef !== node.queued_supplements
    ) {
      setQuotaFullBlocked(null)
      setPhase((current) => (current === 'blocked' ? 'ready' : current))
      setMessage('')
    }
  }, [node.delegation_id, node.queued_supplements, quotaFullBlocked])

  const textBytes = useMemo(() => textEncoder.encode(text).length, [text])
  const codePoints = useMemo(() => Array.from(text).length, [text])
  const payloadJson = useMemo(
    () => JSON.stringify({ text, expected_controller_epoch: node.controller_epoch }),
    [text, node.controller_epoch],
  )
  const bodyBytes = useMemo(() => textEncoder.encode(payloadJson).length, [payloadJson])

  const sortedSupplements = useMemo(
    () => node.queued_supplements.slice().sort((a, b) => a.seq - b.seq),
    [node.queued_supplements],
  )
  const activeCount = useMemo(
    () => node.queued_supplements.filter((item) => ACTIVE_QUEUE_STATES.has(item.state)).length,
    [node.queued_supplements],
  )

  const hasUnsettledCancel = useMemo(
    () =>
      node.cancel_operations.some(
        (operation) =>
          (operation.scope === 'child' || operation.scope === 'tree') &&
          operation.targets.some(
            (target) => target.outcome === 'pending' || target.outcome === 'cancelling',
          ),
      ),
    [node.cancel_operations],
  )

  const targetEnvOnline =
    typeof targetEnvironmentId === 'string' &&
    targetEnvironmentId.length > 0 &&
    Object.prototype.hasOwnProperty.call(environmentStatuses, targetEnvironmentId) &&
    environmentStatuses[targetEnvironmentId] === 'online'

  const browserController = isBrowserAccountController(node)
  const validEpoch = isValidEpoch(node.controller_epoch)
  const activeLifecycle = node.state === 'running' || node.state === 'waiting'
  const phaseBlocked = phase === 'blocked'
  const isStaleBlocked = staleBlocked !== null && staleBlocked.delegationId === node.delegation_id
  const isQuotaBlocked = quotaFullBlocked !== null && quotaFullBlocked.delegationId === node.delegation_id

  // Entry-level gates (when any fails, composer controls are NOT rendered).
  let entryBlockedReason = ''
  if (!browserController) {
    entryBlockedReason = '请先接管控制权'
  } else if (unavailableBy404) {
    entryBlockedReason = '委派不存在或不可见，请以最新调用树为准。'
  } else if (phaseBlocked && !isStaleBlocked && !isQuotaBlocked) {
    entryBlockedReason = '结果未确认，委派状态不确定，请以最新调用树为准。'
  } else if (!activeLifecycle) {
    if (TERMINAL_DELEGATION_STATES.has(node.state)) {
      entryBlockedReason = '委派已结束，不能继续补充。'
    } else if (node.state === 'submitting') {
      entryBlockedReason = '委派正在提交，尚未就绪，不能补充下一轮。'
    } else if (node.state === 'uncertain') {
      entryBlockedReason = '结果未确认，委派状态不确定，不能补充下一轮。'
    } else {
      entryBlockedReason = '当前状态不能补充下一轮。'
    }
  } else if (node.needs_verification) {
    entryBlockedReason = '当前委派待核对，不能补充下一轮。'
  } else if (!validEpoch) {
    entryBlockedReason = '调用树中的控制权代次无效，请刷新调用树。'
  } else if (!snapshotValid || tombstoned) {
    entryBlockedReason = '子会话控制权快照缺失或已变化，请刷新调用树'
  } else if (hasUnsettledCancel) {
    entryBlockedReason = '已有未决取消操作，请等待权威调用树确认。'
  } else if (activeCount >= MAX_ACTIVE_QUEUE_ITEMS || isQuotaBlocked) {
    entryBlockedReason = '队列已满'
  } else if (connection !== 'connected') {
    entryBlockedReason = '连接尚未就绪，请连接后重试'
  } else if (!targetEnvOnline) {
    entryBlockedReason = '目标运行环境未在线或未在当前环境目录中确认'
  } else if (unsupported) {
    entryBlockedReason = '当前能力不支持补充'
  } else if (isStaleBlocked) {
    entryBlockedReason = '控制权代次已变化，请刷新调用树后再操作。'
  } else if (!csrfToken) {
    entryBlockedReason = '当前页面为只读模式，无法提交补充。'
  }

  const renderComposer = entryBlockedReason === ''

  // Input-level gates (when composer IS rendered).
  let inputValidationError = ''
  if (text.includes('\u0000')) {
    inputValidationError = '文本不能包含 NUL 字符'
  } else if (textBytes > MAX_TEXT_UTF8_BYTES) {
    inputValidationError = '文本超过 6000 UTF-8 bytes'
  } else if (bodyBytes > MAX_BODY_UTF8_BYTES) {
    inputValidationError = '请求内容过大，请缩短文本后重试'
  }

  const textIsBlank = text.trim().length === 0
  const phaseBusy = phase === 'submitting' || phase === 'awaiting_projection'
  const canSubmit =
    !checking &&
    renderComposer &&
    !textIsBlank &&
    inputValidationError === '' &&
    !phaseBusy &&
    !phaseBlocked &&
    !busyRef.current

  async function handleManualRefresh(): Promise<void> {
    if (manualRefreshing || busyRef.current) return
    const requestGeneration = generationRef.current
    setManualRefreshing(true)
    try {
      await onRefresh()
      if (!mountedRef.current || requestGeneration !== generationRef.current) return
      if (isQuotaBlocked) {
        setQuotaFullBlocked(null)
        setPhase('ready')
        setMessage('')
      }
      if (refreshFailedAfterAccept) {
        setRefreshFailedAfterAccept(false)
        setMessage('已刷新权威调用树。')
      }
    } catch {
      if (!mountedRef.current || requestGeneration !== generationRef.current) return
      setMessage('刷新权威队列失败，请稍后重试。')
    } finally {
      if (mountedRef.current) setManualRefreshing(false)
    }
  }

  async function submit(): Promise<void> {
    if (!canSubmit || busyRef.current) return
    busyRef.current = true
    const requestGeneration = ++generationRef.current
    const controller = new AbortController()
    controllerRef.current = controller

    const submittedText = text
    const submittedBody = JSON.stringify({
      text: submittedText,
      expected_controller_epoch: node.controller_epoch,
    })
    const submittedDelegationId = node.delegation_id
    const submittedControllerKind = node.controller_kind
    const submittedControllerId = node.controller_id
    const submittedControllerEpoch = node.controller_epoch
    const submittedSnapshot = hasValidCompleteSnapshot(node, childSnapshot) && !tombstoned ? childSnapshot : null
    const idempotencyKey = generateIdempotencyKey()

    setPendingAccepted(null)
    setRefreshFailedAfterAccept(false)
    setPhase('submitting')
    setMessage('')

    try {
      const headers: Record<string, string> = {
        'Content-Type': 'application/json',
        'X-CSRF-Token': csrfToken,
        'Idempotency-Key': idempotencyKey,
      }
      if (submittedSnapshot) {
        headers['X-Controller-Epoch'] = String(submittedSnapshot.controllerEpoch)
      }

      const response = await fetch(
        `/api/delegations/${encodeURIComponent(submittedDelegationId)}/supplements`,
        {
          method: 'POST',
          credentials: 'same-origin',
          signal: controller.signal,
          headers,
          body: submittedBody,
        },
      )

      let body: unknown = null
      try {
        body = await response.json()
      } catch {
        body = null
      }

      if (!mountedRef.current || requestGeneration !== generationRef.current || controller.signal.aborted) {
        return
      }

      const code = safeErrorCode(body)

      if (response.status === 401) {
        setPhase('error')
        setMessage(mapHttpErrorMessage(401, code))
        onSessionExpired()
        return
      }

      if (response.status === 409 && code === 'stale_controller_epoch') {
        setStaleBlocked({
          delegationId: submittedDelegationId,
          controllerKind: submittedControllerKind,
          controllerId: submittedControllerId,
          controllerEpoch: submittedControllerEpoch,
        })
        setPhase('awaiting_projection')
        setMessage(mapHttpErrorMessage(409, code))
        try {
          const conflictResult = onControllerConflict?.({
            reason: code,
            child_session_id: node.child_session_id ?? undefined,
            invalidateChildSessionIds: node.child_session_id ? [node.child_session_id] : undefined,
          })
          if (isPromiseLike(conflictResult)) {
            await conflictResult
          } else {
            await onRefresh()
          }
        } catch {
          // Stay blocked when refresh fails; never loop or retry.
        }
        if (!mountedRef.current || requestGeneration !== generationRef.current) return
        setPhase('blocked')
        setMessage(mapHttpErrorMessage(409, code))
        return
      }

      if (response.status === 404) {
        setUnavailableBy404(true)
        setPhase('awaiting_projection')
        setMessage(mapHttpErrorMessage(404, code))
        try {
          await onRefresh()
        } catch {
          // Keep unavailable state without retrying.
        }
        if (!mountedRef.current || requestGeneration !== generationRef.current) return
        setPhase('blocked')
        setMessage(mapHttpErrorMessage(404, code))
        return
      }

      if (response.status === 409) {
        setPhase('awaiting_projection')
        setMessage(mapHttpErrorMessage(409, code))
        try {
          await onRefresh()
        } catch {
          // Keep conflict error message without retrying.
        }
        if (!mountedRef.current || requestGeneration !== generationRef.current) return
        setPhase(code === 'delegation_uncertain' ? 'blocked' : 'error')
        setMessage(mapHttpErrorMessage(409, code))
        return
      }

      if (response.status === 429) {
        setQuotaFullBlocked({
          delegationId: submittedDelegationId,
          snapshotRef: node.queued_supplements,
        })
        setPhase('blocked')
        setMessage(mapHttpErrorMessage(429, code))
        return
      }

      if (response.status !== 200 && response.status !== 202) {
        if (response.status === 201) {
          setPhase('error')
          setMessage('服务器响应格式无效，请手动刷新核对。')
          return
        }
        setPhase('error')
        setMessage(mapHttpErrorMessage(response.status, code))
        return
      }

      const parsed = parseSupplementSuccess(
        body,
        response.status,
        submittedDelegationId,
        submittedText,
      )
      if (!parsed) {
        setPhase('error')
        setMessage('服务器响应格式无效，请手动刷新核对。')
        return
      }

      // Valid confirmed 200/202: immediately clear textarea, wait for single shared authoritative GET.
      setText('')
      setPendingAccepted({ queueId: parsed.queue_id, replay: parsed.idempotent_replay })
      setPhase('awaiting_projection')
      setMessage(
        parsed.idempotent_replay
          ? '复用已记录队列项，正在等待权威队列刷新。'
          : '已接受，正在等待权威队列刷新',
      )

      let refreshFailed = false
      try {
        await onRefresh()
      } catch {
        refreshFailed = true
      }

      if (!mountedRef.current || requestGeneration !== generationRef.current) return

      if (refreshFailed) {
        setPendingAccepted(null)
        setRefreshFailedAfterAccept(true)
        setPhase('ready')
        setMessage('已接受，但权威队列刷新失败，请手动刷新核对')
        return
      }

      setPhase('ready')
      try {
        if (typeof BroadcastChannel !== 'undefined') {
          const channel = new BroadcastChannel('clowder-delegations')
          channel.postMessage({
            delegation_id: submittedDelegationId,
            scope: 'supplement',
            source: broadcastSource,
            refresh: true,
          })
          channel.close()
        }
      } catch {
        // BroadcastChannel is best-effort only.
      }
    } catch (error) {
      if (
        !mountedRef.current ||
        requestGeneration !== generationRef.current ||
        controller.signal.aborted ||
        isAbortError(error)
      ) {
        return
      }
      setPhase('error')
      setMessage('未确认，请手动刷新核对')
    } finally {
      if (controllerRef.current === controller) {
        controllerRef.current = null
      }
      if (requestGeneration === generationRef.current) {
        busyRef.current = false
      }
    }
  }

  let derivedStatusMessage = message
  if (phase === 'ready' && pendingAccepted) {
    if (pendingAccepted.replay) {
      derivedStatusMessage = '复用已记录队列项，状态仍以权威队列为准。'
    } else if (sortedSupplements.some((item) => item.queue_id === pendingAccepted.queueId)) {
      derivedStatusMessage = '已接受，权威队列已更新。'
    } else {
      derivedStatusMessage = '已接受，正在等待权威队列刷新'
    }
  }

  const textareaId = `supplement-text-${node.delegation_id}`
  const countId = `supplement-count-${node.delegation_id}`
  const nextRoundId = `supplement-next-round-${node.delegation_id}`
  const validationId = `supplement-validation-${node.delegation_id}`
  const describedBy = [countId, nextRoundId, inputValidationError ? validationId : '']
    .filter(Boolean)
    .join(' ')

  const showManualRefresh =
    isQuotaBlocked || isStaleBlocked || refreshFailedAfterAccept

  return (
    <section
      className={styles.panel}
      aria-label="下一轮补充"
      aria-busy={phaseBusy || manualRefreshing}
      data-phase={renderComposer ? phase : 'blocked'}
    >
      <div className={styles.headerRow}>
        <h4>下一轮补充</h4>
        <span className={styles.quota}>
          活跃队列 {activeCount} / {MAX_ACTIVE_QUEUE_ITEMS}
        </span>
      </div>
      <ol className={styles.queue} aria-label="queued_supplements 列表">
        {sortedSupplements.length === 0 ? (
          <li className={styles.hint}>无排队补充。</li>
        ) : (
          sortedSupplements.map((item) => (
            <li key={item.queue_id} className={styles.item}>
              <div className={styles.itemMeta}>
                <span hidden={!technical}>seq {item.seq}</span>
                <span>{queueStateLabel(item.state)}</span>
                {item.state === 'uncertain' && (
                  <span className={styles.uncertainNote}>阻塞后续队列项，需人工核对</span>
                )}
                <span hidden={!technical}>epoch {item.controller_epoch}</span>
              </div>
              <p className={styles.safeText}>{item.text}</p>
              <div className={styles.itemFoot}>
                <code hidden={!technical}>{item.queue_id}</code>
                {item.error_code !== null && (
                  <span>错误：{safeQueueItemErrorCopy(item.error_code)}</span>
                )}
                {item.materialized_request_id !== null && (
                  <span hidden={!technical}>materialized_request_id：{item.materialized_request_id}</span>
                )}
                <span hidden={!technical}>created_at：{item.created_at}</span>
                <span hidden={!technical}>updated_at：{item.updated_at}</span>
              </div>
            </li>
          ))
        )}
      </ol>
      {!renderComposer && (
        <p
          className={styles.reason}
          role={phaseBlocked || isStaleBlocked || isQuotaBlocked || unavailableBy404 ? 'alert' : 'status'}
        >
          {entryBlockedReason}
        </p>
      )}
      {renderComposer && (
        <fieldset className={styles.fieldset} disabled={phaseBusy} aria-busy={phaseBusy}>
          <legend>补充到下一轮队列</legend>
          <p id={nextRoundId} className={styles.hint}>
            只会进入下一轮，不会打断当前执行轮次，队列状态以权威调用树为准。
          </p>
          <label htmlFor={textareaId} className={styles.label}>
            补充到下一轮
          </label>
          <textarea
            id={textareaId}
            className={styles.textarea}
            value={text}
            onChange={(event) => {
              setText(event.target.value)
              if (pendingAccepted) setPendingAccepted(null)
            }}
            onCompositionStart={() => {
              composingRef.current = true
            }}
            onCompositionEnd={() => {
              composingRef.current = false
            }}
            onKeyDown={(event) => {
              const nativeKeyCode = event.nativeEvent.keyCode
              if (
                event.key === 'Enter' &&
                !event.shiftKey &&
                !event.nativeEvent.isComposing &&
                !composingRef.current &&
                nativeKeyCode !== 229 &&
                event.keyCode !== 229
              ) {
                event.preventDefault()
                void submit()
              }
            }}
            aria-describedby={describedBy}
            disabled={phaseBusy}
          />
          <div id={countId} className={styles.count}>
            UTF-8 bytes：{textBytes} / {MAX_TEXT_UTF8_BYTES} B · 字符（Unicode code point）：
            {codePoints}
          </div>
          {inputValidationError && (
            <p id={validationId} className={styles.reason} role="alert">
              {inputValidationError}
            </p>
          )}
          <div className={styles.actions}>
            <Button
              type="button"
              busy={phaseBusy}
              aria-busy={phaseBusy}
              disabled={!canSubmit}
              onClick={() => void submit()}
            >
              补充到下一轮
            </Button>
          </div>
        </fieldset>
      )}
      {showManualRefresh && (
        <div className={styles.actions}>
          <Button
            type="button"
            variant="secondary"
            busy={manualRefreshing}
            disabled={manualRefreshing || phaseBusy}
            onClick={() => void handleManualRefresh()}
          >
            手动刷新核对
          </Button>
        </div>
      )}
      {derivedStatusMessage && derivedStatusMessage !== entryBlockedReason && (
        <p
          role={phase === 'error' || phase === 'blocked' ? 'alert' : 'status'}
          className={styles.message}
        >
          {derivedStatusMessage}
        </p>
      )}
    </section>
  )
}
