import { Button } from '@clowder/ui'
import { AlertTriangle, Ban } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import styles from './DelegationCancel.module.css'

export type CancelScope = 'current_turn' | 'child' | 'tree'
export type CancelPhase = 'ready' | 'submitting' | 'awaiting_projection' | 'result' | 'error' | 'blocked'
export interface ControllerIdentity { controllerKind: string; controllerId: string; controllerEpoch: number }
export interface ChildSnapshot extends ControllerIdentity { childSessionId: string }
export interface DelegationCancelNode { delegation_id: string; root_delegation_id: string; child_session_id: string | null; child_request_id: string | null; state: string; controller_kind: string; controller_id: string; controller_epoch: number; parent_delegation_id: string | null }
export interface DelegationCancelProps {
  node: DelegationCancelNode
  isRoot: boolean
  targetStatus: 'online' | 'offline' | 'revoked' | null
  checking?: boolean
  connection: 'connecting' | 'connected' | 'reconnecting'
  csrfToken: string
  childSnapshot?: ChildSnapshot | null
  snapshotBlockedReason?: string
  unsettledScopes: Record<CancelScope, boolean>
  onRefresh: () => void | Promise<void>
  onSessionExpired: () => void
  onControllerConflict?: (event: { reason: string; child_session_id?: string; invalidateChildSessionIds?: string[] }) => void | Promise<void>
  broadcastSource: string
}

const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'incomplete'])
const SCOPES: CancelScope[] = ['current_turn', 'child', 'tree']
const SCOPE_LABEL: Record<CancelScope, string> = { current_turn: '当前轮次', child: '单个子会话', tree: '整棵树' }
const OK_STATUSES = new Set(['confirmed', 'failed'])
const ACCEPTED_STATUSES = new Set(['accepted', 'partially_confirmed', 'unconfirmed'])
const TARGET_OUTCOMES = new Set(['pending', 'cancelling', 'cancelled', 'already_terminal', 'epoch_fenced', 'unconfirmed', 'failed'])
const TARGET_CODES = new Set(['environment_offline', 'environment_revoked', 'epoch_fenced', 'already_terminal', 'generation_mismatch', 'target_unavailable', 'binding_mismatch', 'query_failed', 'invalid_state_transition', 'not_found', 'cancel_unconfirmed', 'delegation_uncertain'])

function validEpoch(value: unknown): value is number { return typeof value === 'number' && Number.isSafeInteger(value) && value >= 1 }
function isBrowserController(node: DelegationCancelNode): boolean { return node.controller_kind === 'http_browser' && /^account:[1-9][0-9]*$/.test(node.controller_id) }
function safeBody(body: unknown): Record<string, unknown> | null { return body && typeof body === 'object' && !Array.isArray(body) ? body as Record<string, unknown> : null }
function errorCode(body: unknown): string { const value = safeBody(body)?.error; return typeof value === 'string' ? value : '' }
function nodeKey(node: DelegationCancelNode): string { return [node.delegation_id, node.root_delegation_id, node.parent_delegation_id ?? '', node.child_session_id ?? '', node.child_request_id ?? '', node.controller_kind, node.controller_id, node.controller_epoch].join('|') }
function isPromiseLike(value: unknown): value is PromiseLike<void> { return Boolean(value && typeof (value as PromiseLike<unknown>).then === 'function') }
function isValidOperationStatus(httpStatus: number, opStatus: string): boolean { return (httpStatus === 200 && OK_STATUSES.has(opStatus)) || (httpStatus === 202 && ACCEPTED_STATUSES.has(opStatus)) }
function requiresSnapshot(node: DelegationCancelNode, candidate: CancelScope): boolean { return (node.state === 'running' || node.state === 'waiting') && node.child_session_id !== null && (candidate === 'child' || candidate === 'tree') }
function hasCompleteValidSnapshot(node: DelegationCancelNode, childSnapshot: ChildSnapshot | null): boolean { return Boolean(childSnapshot && node.child_session_id !== null && childSnapshot.childSessionId === node.child_session_id && childSnapshot.controllerKind === node.controller_kind && childSnapshot.controllerId === node.controller_id && childSnapshot.controllerEpoch === node.controller_epoch) }

function targetMessage(outcome: string, errorCodeValue?: string): string {
  if (outcome === 'cancelled') return '已确认'
  if (outcome === 'pending' || outcome === 'cancelling') return '等待权威树确认'
  if (errorCodeValue !== undefined && errorCodeValue !== '') {
    if (!TARGET_CODES.has(errorCodeValue)) return '目标未能完成取消，请以最新树状态为准'
    switch (errorCodeValue) {
      case 'cancel_unconfirmed': return '取消仍未得到确认'
      case 'delegation_uncertain': return '结果未确认，委派状态不确定'
      case 'already_terminal': return '已封口：目标已处于终态'
      case 'epoch_fenced': return '已封口：控制权代次已变化'
      case 'environment_offline': return '已封口：目标运行环境离线'
      case 'environment_revoked': return '已封口：目标运行环境已撤销'
      case 'generation_mismatch': return '已封口：连接代次已变化'
      case 'target_unavailable': return '已封口：目标当前不可用'
      default: return '目标未能完成取消，请以最新树状态为准'
    }
  }
  switch (outcome) {
    case 'already_terminal': return '已封口：目标已处于终态'
    case 'epoch_fenced': return '已封口：控制权代次已变化'
    case 'unconfirmed': return '结果未确认，委派状态不确定'
    default: return '目标未能完成取消，请以最新树状态为准'
  }
}

function operationMessage(status: number, code: string): string {
  if (status === 401) return '登录已失效，请重新登录。'
  if (status === 403) return code === 'invalid_csrf' || code === 'cross_origin' ? '请求校验失败，请刷新页面后重试。' : '无权取消当前委派。'
  if (status === 404) return '委派不存在或不可见，请以最新调用树为准。'
  if (status === 409 && code === 'invalid_state_transition') return '当前状态不允许此范围的取消。'
  if (status === 409 && code === 'already_terminal') return '委派已结束，请以最新调用树为准。'
  if (status === 409 && (code === 'request_key_conflict' || code === 'idempotency_conflict')) return '该操作标识已用于其他取消操作，请重新发起。'
  if (status === 409 && code === 'stale_controller_epoch') return '控制权代次已变化，请以最新调用树为准。'
  if (status === 409) return '控制权或目标绑定已变化，请以最新调用树为准。'
  if (status === 422) return '当前能力不支持取消。'
  if (status === 413) return '取消请求过大，未提交。'
  if (status === 429) return code === 'limit_exceeded' ? '取消操作受到服务端限制，请稍后手动刷新核对。' : '取消请求过于频繁，请稍后重试。'
  if (status >= 500) return '服务器暂时无法确认取消，请手动刷新核对。'
  if (status >= 400) return '取消请求无效，请以最新调用树为准。'
  return ''
}

export function DelegationCancel({ node, isRoot, targetStatus, checking, connection, csrfToken, childSnapshot = null, snapshotBlockedReason, unsettledScopes, onRefresh, onSessionExpired, onControllerConflict, broadcastSource }: DelegationCancelProps) {
  const [scope, setScope] = useState<CancelScope>(isRoot ? 'tree' : 'child')
  const [phase, setPhase] = useState<CancelPhase>('ready')
  const [message, setMessage] = useState('')
  const [targets, setTargets] = useState<Array<{ delegation_id: string; outcome: string; error_code?: string }>>([])
  const [cancelId, setCancelId] = useState('')
  const [unavailable, setUnavailable] = useState(false)
  const [inFlight, setInFlight] = useState(false)
  const [staleBlockedKey, setStaleBlockedKey] = useState<string | null>(null)
  const mounted = useRef(false)
  const busy = useRef(false)
  const requestRef = useRef<AbortController | null>(null)
  const generation = useRef(0)
  const previousNodeKey = useRef(nodeKey(node))
  const previousConnection = useRef(connection)
  const previousDelegationId = useRef(node.delegation_id)
  const identityKey = nodeKey(node)
  const selectedScope = scope

  useEffect(() => {
    mounted.current = true
    return () => { mounted.current = false; generation.current += 1; requestRef.current?.abort(); requestRef.current = null; busy.current = false }
  }, [])

  useEffect(() => {
    const changed = previousNodeKey.current !== identityKey || previousConnection.current !== connection
    const delegationChanged = previousDelegationId.current !== node.delegation_id
    previousNodeKey.current = identityKey
    previousConnection.current = connection
    previousDelegationId.current = node.delegation_id
    if (!changed) return
    generation.current += 1
    requestRef.current?.abort(); requestRef.current = null; busy.current = false
    setInFlight(false)
    setStaleBlockedKey(null)
    if (delegationChanged) setScope(isRoot ? 'tree' : 'child')
    setPhase('ready'); setMessage(''); setTargets([]); setCancelId(''); setUnavailable(false)
  }, [connection, identityKey, isRoot, node.delegation_id])

  const browser = isBrowserController(node)
  const snapshotValidFor = (candidate: CancelScope): boolean => !requiresSnapshot(node, candidate) || hasCompleteValidSnapshot(node, childSnapshot)
  const scopeReason = (candidate: CancelScope): string => {
    if (!browser) return '请先接管控制权'
    if (TERMINAL.has(node.state)) return '会话已结束，不能继续操作。'
    if (staleBlockedKey === identityKey) return '请先接管控制权'
    if (candidate === 'tree' && !isRoot) return '只有根节点支持整棵树取消。'
    if (candidate === 'current_turn' && node.state === 'submitting') return '当前轮次正在提交，暂时不能取消。'
    if (candidate === 'current_turn' && (node.state === 'running' || node.state === 'waiting') && (!node.child_session_id || !node.child_request_id)) return '当前轮次绑定尚未确认，请刷新调用树。'
    if (!validEpoch(node.controller_epoch)) return '调用树中的控制权代次无效，请刷新调用树。'
    if (targetStatus !== 'online') return targetStatus === 'revoked' ? '目标运行环境已撤销，无法取消。' : '目标运行环境当前不可用，无法取消。'
    if (checking) return '请等调用树核对完成后再取消。'
    if (connection !== 'connected') return '实时连接未就绪，暂时无法取消。'
    if (candidate === 'current_turn' && unsettledScopes.current_turn) return '当前状态不允许此范围的取消。'
    if (candidate !== 'current_turn' && unsettledScopes[candidate]) return '该范围已有未决取消操作。'
    if (requiresSnapshot(node, candidate)) {
      if (snapshotBlockedReason) return snapshotBlockedReason
      if (!snapshotValidFor(candidate)) return '子会话控制权快照缺失或已变化，请刷新调用树。'
    }
    return ''
  }

  const blockedReason = scopeReason(selectedScope)
  const phaseBusy = phase === 'submitting' || phase === 'awaiting_projection'
  const canSubmit = !blockedReason && !phaseBusy && !inFlight && !busy.current

  async function submit() {
    if (!canSubmit || busy.current) return
    busy.current = true
    setInFlight(true)
    const controller = new AbortController(); requestRef.current = controller
    const key = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function' ? crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`
    const requestGeneration = ++generation.current
    const submittedScope = selectedScope
    const submittedIdentityKey = identityKey
    const attachHeader = node.state !== 'submitting' && !snapshotBlockedReason && hasCompleteValidSnapshot(node, childSnapshot)
    setPhase('submitting'); setMessage('')
    try {
      const headers: Record<string, string> = { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken, 'Idempotency-Key': key }
      if (attachHeader && childSnapshot) headers['X-Controller-Epoch'] = String(childSnapshot.controllerEpoch)
      const response = await fetch(`/api/delegations/${encodeURIComponent(node.delegation_id)}/cancel`, { method: 'POST', credentials: 'same-origin', signal: controller.signal, headers, body: JSON.stringify({ scope: submittedScope, expected_controller_epoch: node.controller_epoch }) })
      const body = safeBody(await response.json().catch(() => null))
      if (!mounted.current || requestGeneration !== generation.current) return
      const code = errorCode(body)
      if (response.status === 401) { setPhase('error'); setMessage(operationMessage(401, code)); onSessionExpired(); return }
      if (response.status === 409 && code === 'stale_controller_epoch') {
        setPhase('awaiting_projection'); setMessage(operationMessage(409, code))
        const conflictResult = onControllerConflict?.({ reason: code, child_session_id: node.child_session_id ?? undefined, invalidateChildSessionIds: node.child_session_id ? [node.child_session_id] : undefined })
        if (isPromiseLike(conflictResult)) await conflictResult
        else await onRefresh()
        if (!mounted.current || requestGeneration !== generation.current) return
        setStaleBlockedKey(submittedIdentityKey)
        setPhase('blocked'); setMessage('请先接管控制权')
        return
      }
      if (response.status !== 200 && response.status !== 202) {
        if (response.status === 404 || response.status === 409) {
          setPhase('awaiting_projection'); setMessage(operationMessage(response.status, code))
          await onRefresh()
          if (!mounted.current || requestGeneration !== generation.current) return
          if (response.status === 404) setUnavailable(true)
          setPhase('error'); setMessage(operationMessage(response.status, code))
          return
        }
        setPhase('error'); setMessage(operationMessage(response.status, code))
        return
      }
      if (body === null) throw new Error('malformed')
      const status = body.status
      const rawTargets = body.targets
      if (typeof status !== 'string' || !isValidOperationStatus(response.status, status) || !Array.isArray(rawTargets)) throw new Error('malformed')
      const parsedTargets: Array<{ delegation_id: string; outcome: string; error_code?: string }> = []
      for (const value of rawTargets) {
        if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('malformed')
        const item = value as Record<string, unknown>
        if (typeof item.delegation_id !== 'string' || item.delegation_id.length === 0 || typeof item.outcome !== 'string' || !TARGET_OUTCOMES.has(item.outcome)) throw new Error('malformed')
        parsedTargets.push({ delegation_id: item.delegation_id, outcome: item.outcome, error_code: typeof item.error_code === 'string' ? item.error_code : undefined })
      }
      setTargets(parsedTargets); setCancelId(typeof body.cancel_id === 'string' ? body.cancel_id : ''); setPhase('awaiting_projection')
      setMessage(
        body.idempotent_replay === true
          ? '已复用原取消操作，状态仍以权威树为准。'
          : status === 'failed'
            ? '取消操作失败，委派状态仍以权威树为准。'
            : status === 'partially_confirmed'
              ? '取消部分确认，状态仍以权威树为准。'
              : status === 'unconfirmed'
                ? '取消结果未确认，状态仍以权威树为准。'
                : response.status === 202
                  ? '取消已接受，状态仍以权威树为准。'
                  : '取消操作已确认，状态仍以权威树为准。',
      )
      await onRefresh()
      if (!mounted.current || requestGeneration !== generation.current) return
      setPhase('result')
      if (typeof BroadcastChannel !== 'undefined') { const channel = new BroadcastChannel('clowder-delegations'); channel.postMessage({ delegation_id: node.delegation_id, scope: submittedScope, source: broadcastSource, refresh: true }); channel.close() }
    } catch (error) {
      if (!mounted.current || requestGeneration !== generation.current || (error instanceof Error && error.name === 'AbortError')) return
      setPhase('error'); setMessage(error instanceof Error && error.message === 'malformed' ? '取消响应无效，请以最新树状态为准。' : '无法连接服务器，取消未得到确认，请手动刷新核对。')
    } finally {
      if (requestRef.current === controller) requestRef.current = null
      if (mounted.current && requestGeneration === generation.current) { busy.current = false; setInFlight(false) }
    }
  }

  if (!browser) return <section className={styles.root} aria-label="取消控制"><p className={styles.status} role="status">请先接管控制权</p></section>
  if (TERMINAL.has(node.state)) return <section className={styles.root} aria-label="取消控制"><p className={styles.status} role="status">会话已结束，不能继续操作。</p></section>
  if (unavailable) return <section className={styles.root} aria-label="取消控制"><p className={styles.status} role="alert">委派不存在或不可见，请以最新调用树为准。</p></section>
  return <section className={styles.root} aria-label="取消控制">
    <fieldset className={styles.scopes} disabled={phaseBusy}><legend>取消范围</legend>{SCOPES.map((item) => <label key={item} className={styles.scope}><input type="radio" name={`cancel-scope-${node.delegation_id}`} value={item} checked={selectedScope === item} disabled={Boolean(scopeReason(item))} onChange={() => setScope(item)} />{SCOPE_LABEL[item]}</label>)}</fieldset>
    <Button type="button" variant="secondary" busy={phase === 'submitting'} disabled={!canSubmit} aria-describedby={`cancel-status-${node.delegation_id}`} aria-busy={phaseBusy} onClick={() => void submit()}><Ban aria-hidden />取消控制</Button>
    <p id={`cancel-status-${node.delegation_id}`} className={styles.status} role={phase === 'error' || phase === 'blocked' ? 'alert' : 'status'}>{(blockedReason || message) ? <>{phase === 'error' && <AlertTriangle aria-hidden />} {blockedReason || message}</> : '\u00a0'}</p>
    {cancelId && <p className={styles.meta}>cancel_id <code>{cancelId}</code> 已记录，状态以权威树为准。</p>}
    {targets.length > 0 && <ul className={styles.targets} aria-label="取消目标结果">{targets.map((target, index) => <li key={`${target.delegation_id}-${target.outcome}-${index}`}><code>{target.delegation_id}</code><span>{targetMessage(target.outcome, target.error_code)}</span></li>)}</ul>}
  </section>
}

export { isBrowserController }
