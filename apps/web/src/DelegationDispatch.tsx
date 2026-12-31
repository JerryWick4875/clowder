import { newRequestId } from './requestId'
import { Button } from '@clowder/ui'
import { useRef, useState, type ComponentProps } from 'react'
import { DelegationPreview, type DelegationPreviewSnapshot } from './DelegationPreview'
import { TERMINAL_LABEL } from './DelegationProgress'
import { isLifecycleState, LIFECYCLE_LABEL } from './DelegationTree'

type Props = Pick<ComponentProps<typeof DelegationPreview>,
  'connection' | 'environments' | 'csrfToken' | 'onSessionExpired'> & {
  parentSessionId: string | null
  onLocate: (id: string) => void
}

type Dispatch =
  | { kind: 'busy' | 'rejected'; message: string }
  | { kind: 'unknown'; key: string; id?: string; message: string }
  | { kind: 'known'; id: string; key?: string; message: string }

const explicitRejections: Record<number, string[]> = {
  400: ['invalid_request', 'invalid_idempotency_key'],
  403: ['forbidden', 'invalid_csrf', 'cross_origin'],
  404: ['not_found'],
  413: ['frame_too_large'],
  422: ['model_unavailable', 'limit_exceeded'],
}

const conflicts = new Map([
  ['target_handle_expired', '预览已过期，请重新核对目标。'],
  ['environment_offline', '目标环境已离线，请恢复后重新核对。'],
  ['generation_mismatch', '运行环境的连接代次已变化，请重新核对目标。'],
  ['binding_mismatch', '目标绑定已变化，请重新核对目标。'],
  ['execution_account_mismatch', '系统账号不匹配，请重新核对目标。'],
  ['environment_revoked', '目标环境已撤销，请选择其他环境。'],
  ['environment_mismatch', '运行环境不匹配，请重新核对目标。'],
  ['target_unavailable', '目标不可用，请重新选择。'],
  ['stale_controller_epoch', '控制权已变化，请刷新后重新核对。'],
  ['request_conflict', '任务请求冲突，请重新核对目标和任务。'],
])

function rejection(response: Response, error: unknown) {
  if (response.status === 429 && error === 'limit_exceeded') {
    const seconds = Number(response.headers.get('Retry-After'))
    return Number.isSafeInteger(seconds) && seconds > 0
      ? `派发过于频繁，请在 ${seconds} 秒后重新核对。`
      : '派发已达上限，请稍后重新核对。'
  }
  if (response.status === 422 && error === 'capability_unsupported') return '目标不支持委派，请重新选择。'
  if (response.status === 409 && typeof error === 'string') return conflicts.get(error)
  if (typeof error === 'string' && explicitRejections[response.status]?.includes(error)) {
    return '派发被拒绝，请检查权限并重新核对目标。'
  }
  return null
}

export function DelegationDispatch({ parentSessionId, onLocate, ...props }: Props) {
  // Keep receipts across parent changes within this login. Workbench remounts on logout.
  const inFlight = useRef(new Set<string>())
  const [entries, setEntries] = useState(new Map<string, Dispatch>())

  async function submit(parent: string, key: string, task?: { target_handle: string; task_text: string }) {
    if (inFlight.current.has(parent)) return
    const prior = entries.get(parent)
    const expected = !task && prior && 'id' in prior ? prior.id : undefined
    inFlight.current.add(parent)
    const update = (entry: Dispatch) => setEntries(previous => new Map(previous).set(parent, entry))
    update({ kind: 'busy', message: task ? '正在派发…' : '正在核对派发结果…' })
    try {
      const response = await fetch(task ? '/api/delegations' : '/api/delegations/lookup', {
        method: 'POST', credentials: 'same-origin', cache: 'no-store', redirect: 'error',
        signal: AbortSignal.timeout(30_000),
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': props.csrfToken, 'Idempotency-Key': key },
        body: JSON.stringify({ parent_session_id: parent, ...task, wait_timeout_secs: task ? 0 : undefined }),
      })
      if (response.status === 401) return props.onSessionExpired()
      if (!task && response.status === 404) {
        return update({ kind: 'unknown', key, id: expected, message: '暂未查到委派，结果仍待核对。' })
      }
      const data: Record<string, unknown> = await response.json()
      const { state, delegation_id: id, error } = data
      if (response.status === 409 && error === 'idempotency_conflict') {
        return update({ kind: 'rejected', message: '幂等键冲突，已有委派参数不同。请重新核对目标和任务。' })
      }
      const reason = task && state === undefined && id === undefined && rejection(response, error)
      if (reason) return update({ kind: 'rejected', message: reason })
      const matchesRequest = task
        ? data.parent_session_id === parent && data.caller_kind === 'http_browser' &&
          data.depth === 1 && data.parent_delegation_id === null && data.root_delegation_id === id
        : Object.keys(data).length === 2 && (!expected || expected === id)
      if (matchesRequest && isLifecycleState(state) && typeof id === 'string' && /^[a-zA-Z0-9_-]{16,64}$/.test(id) &&
          error === undefined && response.status === (task && !Object.hasOwn(TERMINAL_LABEL, state) ? 202 : 200)) {
        const label = state === 'uncertain' ? '待核对，请勿重复派发。' : LIFECYCLE_LABEL[state]
        return update({ kind: 'known', id, key: Object.hasOwn(TERMINAL_LABEL, state) ? undefined : key,
          message: (task ? '派发时状态：' : '核对时状态：') + label })
      }
      update({ kind: 'unknown', key, id: expected, message: '派发结果待核对，请勿重复派发。' })
    } catch {
      update({ kind: 'unknown', key, id: expected, message: '连接中断或响应异常，派发结果待核对。' })
    } finally {
      inFlight.current.delete(parent)
    }
  }

  if (!parentSessionId) return null
  const parent = parentSessionId
  const entry = entries.get(parent)
  const lookup = entry && 'key' in entry ? entry.key : undefined
  function confirm({ targetHandle }: DelegationPreviewSnapshot, task: string) {
    if (inFlight.current.has(parent)) return
    void submit(parent, newRequestId(), { target_handle: targetHandle, task_text: task })
  }

  return (
    <>
      {entry && <span role="status">{entry.message}</span>}
      {lookup &&
        <Button onClick={() => void submit(parent, lookup)}>核对派发结果</Button>}
      {entry?.kind === 'known' &&
        <Button onClick={() => onLocate(entry.id)}>定位本次委派</Button>}
      {(!entry || entry.kind === 'known' || entry.kind === 'rejected') &&
        <DelegationPreview {...props} parentSessionId={parent} onConfirm={confirm} />}
    </>
  )
}
