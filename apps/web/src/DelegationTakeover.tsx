import { Button } from '@clowder/ui'
import { ShieldAlert } from 'lucide-react'
import * as React from 'react'
import styles from './DelegationTakeover.module.css'

export interface TakeoverNode {
  delegation_id: string
  controller_kind: string
  controller_id: string
  controller_epoch: number
  state: string
}

type TargetStatus = 'online' | 'offline' | 'revoked' | null | undefined

export interface DelegationTakeoverProps {
  node: TakeoverNode
  childSessionId?: string | null
  csrfToken: string
  checking?: boolean
  connection: 'connecting' | 'connected' | 'reconnecting'
  targetStatus: TargetStatus
  unsupported?: boolean
  pageDisabledBy404?: boolean
  onUnavailable?: () => void
  onSessionExpired?: () => void
  onRefresh?: () => void
  onConflict?: (reason: string) => void
  broadcastSource?: string
}

const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'incomplete'])
const DEFINITIVE = new Set([
  'stale_controller_epoch',
  'already_terminal',
  'binding_mismatch',
  'execution_account_mismatch',
  'generation_mismatch',
  'environment_revoked',
  'invalid_state_transition',
])

type TakeoverPhase = 'ready' | 'submitting' | 'submitted-unverified' | 'stale' | 'unverified'

function validEpoch(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 1
}

function validNonNegativeInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
}

function errorCode(body: unknown): string {
  return body && typeof body === 'object' && !Array.isArray(body) && typeof (body as Record<string, unknown>).error === 'string'
    ? String((body as Record<string, unknown>).error)
    : ''
}

async function readBody(response: Response): Promise<unknown> {
  try { return await response.json() } catch { return null }
}

export function DelegationTakeover({
  node,
  csrfToken,
  checking,
  connection,
  targetStatus,
  unsupported = false,
  pageDisabledBy404 = false,
  onUnavailable,
  onSessionExpired,
  onRefresh,
  onConflict,
  broadcastSource,
}: DelegationTakeoverProps) {
  const [phase, setPhase] = React.useState<TakeoverPhase>('ready')
  const [disabledBy404, setDisabledBy404] = React.useState(false)
  const [message, setMessage] = React.useState('')
  const mounted = React.useRef(true)
  const requestRef = React.useRef<AbortController | null>(null)
  const busyRef = React.useRef(false)
  const submittedRef = React.useRef<{ epoch: number; state: string } | null>(null)

  React.useEffect(() => () => { mounted.current = false; requestRef.current?.abort() }, [])

  React.useEffect(() => {
    if (!submittedRef.current) return
    if (phase !== 'submitted-unverified' && phase !== 'stale' && phase !== 'unverified') return
    const submitted = submittedRef.current
    if (node.controller_epoch === submitted.epoch && node.state === submitted.state) return
    submittedRef.current = null
    busyRef.current = false
    setPhase('ready')
    if (TERMINAL.has(node.state)) setMessage('会话已结束，不能继续操作。')
    else setMessage('')
  }, [node.controller_epoch, node.state, phase])

  const pageDisabled = unsupported || disabledBy404 || pageDisabledBy404
  const eligible = !TERMINAL.has(node.state) && validEpoch(node.controller_epoch)
  let reason = ''
  if (pageDisabled) reason = '当前接管接口不可用或委派不存在。'
  else if (!validEpoch(node.controller_epoch)) reason = '调用树中的控制权代次无效，请重新核对调用树。'
  else if (TERMINAL.has(node.state)) reason = '会话已结束，不能继续操作。'
  else if (targetStatus === 'offline') reason = '目标运行环境当前离线，恢复在线后才能从 Web 接管。'
  else if (targetStatus === 'revoked') reason = '目标运行环境已撤销，无法从 Web 接管。'
  else if (targetStatus !== 'online') reason = '目标运行环境未在当前环境目录中确认，无法接管。'
  else if (checking) reason = '请等调用树核对完成后再接管。'
  else if (connection !== 'connected') reason = '实时连接未就绪，暂时无法接管。'

  const canTakeover = !checking && eligible && !pageDisabled && targetStatus === 'online' && connection === 'connected' && phase === 'ready' && !busyRef.current

  async function takeover() {
    if (!canTakeover || busyRef.current) return
    busyRef.current = true
    submittedRef.current = { epoch: node.controller_epoch, state: node.state }
    setPhase('submitting')
    setMessage('')
    const controller = new AbortController()
    requestRef.current = controller
    try {
      const response = await fetch(`/api/delegations/${encodeURIComponent(node.delegation_id)}/takeover`, {
        method: 'POST',
        credentials: 'same-origin',
        signal: controller.signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ expected_controller_epoch: node.controller_epoch }),
      })
      const body = await readBody(response)
      if (!mounted.current) return
      if (response.status === 401) { setPhase('unverified'); setMessage('登录已失效，请重新登录。'); onSessionExpired?.(); return }
      if (response.status === 404) {
        setDisabledBy404(true)
        onUnavailable?.()
        setPhase('stale')
        setMessage('当前接管接口不可用或委派不存在。')
        return
      }
      if (response.status === 403) { setPhase('unverified'); setMessage(errorCode(body) === 'invalid_csrf' ? '请求校验失败，请刷新页面后重试。' : errorCode(body) === 'cross_origin' ? '浏览器安全校验失败，请刷新页面后重试。' : '无权接管当前委派。'); return }
      if (response.status === 400) { setPhase('unverified'); setMessage('接管请求无效，请重新核对调用树。'); return }
      if (response.status === 409) {
        const code = errorCode(body)
        onConflict?.(code || 'conflict')
        if (DEFINITIVE.has(code)) {
          setPhase('stale')
          setMessage(code === 'already_terminal' ? '会话已结束，不能继续操作。' : code === 'stale_controller_epoch' ? '控制权已被其他客户端更新，请重新核对调用树。' : '控制权或目标绑定已变化，请重新核对调用树。')
        } else { setPhase('unverified'); setMessage('控制权状态发生冲突，请重新核对调用树。') }
        onRefresh?.()
        return
      }
      if (response.status === 413) { setPhase('unverified'); setMessage('接管请求过大，未提交。'); return }
      if (response.status === 410) { setPhase('stale'); setMessage('接管核对窗口已过期，请刷新调用树确认。'); onRefresh?.(); return }
      if (response.status >= 500) { setPhase('unverified'); setMessage('服务器暂时无法接管，请稍后重试。'); return }
      if (!response.ok) { setPhase('unverified'); setMessage('接管请求未被接受，请重新核对调用树。'); return }
      if (!body || typeof body !== 'object' || Array.isArray(body)) { setPhase('submitted-unverified'); setMessage('控制权未核实，请刷新调用树确认。'); onRefresh?.(); return }
      const data = body as Record<string, unknown>
      const valid = typeof data.delegation_id === 'string' && typeof data.controller_kind === 'string' && typeof data.controller_id === 'string' && validEpoch(data.controller_epoch) && typeof data.previous_controller_kind === 'string' && typeof data.previous_controller_id === 'string' && validNonNegativeInteger(data.previous_epoch) && typeof data.changed === 'boolean' && validNonNegativeInteger(data.event_seq) && validNonNegativeInteger(data.updated_at)
      if (!valid) { setPhase('submitted-unverified'); setMessage('控制权未核实，请刷新调用树确认。'); onRefresh?.(); return }
      setPhase('submitted-unverified')
      setMessage('接管已提交，正在核对控制权。')
      if (typeof BroadcastChannel !== 'undefined') {
        const channel = new BroadcastChannel('clowder-delegations')
        channel.postMessage({ delegation_id: node.delegation_id, controller_epoch: data.controller_epoch, source: broadcastSource })
        channel.close()
      }
      onRefresh?.()
    } catch (error) {
      if (!mounted.current || (error instanceof Error && error.name === 'AbortError')) return
      setPhase('unverified')
      setMessage('无法连接服务器，控制权未核实。')
    } finally {
      if (requestRef.current === controller) requestRef.current = null
      if (mounted.current) busyRef.current = false
    }
  }

  if (TERMINAL.has(node.state) && !message) return null
  const retryVerification = () => {
    if (phase !== 'submitted-unverified' && phase !== 'unverified') return
    setMessage('正在重新核实控制权。')
    onRefresh?.()
  }
  return (
    <div className={styles.root} role="group" aria-label="接管控制权">
      <Button
        type="button"
        variant="secondary"
        busy={phase === 'submitting'}
        disabled={!canTakeover}
        aria-describedby="delegation-takeover-status"
        onClick={() => void takeover()}
      >
        <ShieldAlert aria-hidden />
        接管控制权
      </Button>
      {(phase === 'submitted-unverified' || phase === 'unverified') && (
        <Button type="button" variant="quiet" onClick={retryVerification}>
          仅重新核实控制权
        </Button>
      )}
      <p id="delegation-takeover-status" className={styles.status} role={message && (phase === 'stale' || phase === 'unverified') ? 'alert' : message ? 'status' : undefined}>
        {message || reason}
      </p>
    </div>
  )
}

