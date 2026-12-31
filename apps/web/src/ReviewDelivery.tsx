import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { newRequestId } from './requestId'
import type { Binding } from './TicketPreview'
import css from './TicketPreview.module.css'
import styles from './App.module.css'

export type Implementation = Pick<Binding, 'environment_id' | 'instance_id' | 'session_id' | 'attempt_id'>

type Delivery = Implementation & { operation: string; selected: number[]; text: string }
type Preview = { delivery: Delivery; confirmation: string }

interface Props {
  repo: string
  number: number
  task: string
  revision: string
  bound: string
  check: { request_id: string; head: string; tree: string; manifest: string }
  implementation: Implementation
  review: { operation: string; status?: string; current_check?: string; round?: number; proof_request?: string; publication?: string; delivery_operation?: string }
  findings: { position: string; problem: string }[]
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

export function ReviewDelivery({ repo, number, task, revision, bound, check, implementation, review, findings,
  csrfToken, revalidate }: Props) {
  const [selected, setSelected] = useState<number[]>([])
  const [preview, setPreview] = useState<Preview>()
  const [approved, setApproved] = useState(false)
  const [original, setOriginal] = useState(review.delivery_operation)
  const [delivered, setDelivered] = useState<Delivery>()
  const [error, setError] = useState(false)
  const [busy, setBusy] = useState(false)
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    const lookup = action === 'history'
    const confirm = action === 'confirm'
    if (pending.current || (lookup ? !original : original || !selected.length) ||
        (confirm && (!approved || !preview))) return
    const request = confirm ? preview!.delivery.operation : newRequestId()
    const controller = new AbortController()
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(45_000)])
    pending.current = controller
    if (confirm) setOriginal(request)
    setApproved(false)
    setBusy(true)
    setError(false)
    try {
      const response = await fetch('/api/github/review', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, number, task_id: task, revision, request_id: request, action,
          confirmation: confirm ? preview?.confirmation : undefined,
          review: { bound_request: bound, check_request: check.request_id, original: review.operation,
            delivery: lookup ? { original } : { selected } } }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      const d = data.delivery
      if (data.repo !== repo || data.number !== number || data.task_id !== task || data.revision !== revision ||
          data.request_id !== request || data.bound_request !== bound || data.operation !== review.operation ||
          data.round !== review.round || data.publication !== review.publication || data.proof_request !== review.proof_request ||
          data.check_request !== check.request_id || data.head !== check.head || data.tree !== check.tree ||
          data.manifest !== check.manifest || !data.completed || d?.operation !== (lookup ? original : request) ||
          d.session_id !== implementation.session_id || d.environment_id !== implementation.environment_id ||
          d.instance_id !== implementation.instance_id || !d.attempt_id || d.attempt_id !== implementation.attempt_id ||
          !d.text || !Array.isArray(d.selected) || !d.selected.length ||
          data.current_check !== (lookup ? review.current_check : check.request_id) ||
          (!lookup && JSON.stringify(d.selected) !== JSON.stringify(selected)) ||
          (preview && JSON.stringify(preview.delivery) !== JSON.stringify(d)) ||
          (action === 'inspect' ? data.status !== 'preview' || !data.confirmation
            : data.confirmation || !['delivered', 'unknown'].includes(data.status)) ||
          !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'inspect') setPreview({ delivery: d, confirmation: data.confirmation })
      if (data.status === 'delivered') setDelivered(d)
    } catch {
      if (!controller.signal.aborted) setError(true)
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  const message = delivered ?? preview?.delivery
  return <section className={css.approvals} aria-label="送回审核发现">
    <h3>送回审核发现</h3>
    {busy && <p role="status">正在核对原实现会话…</p>}
    {!original && !preview && <>
      <p className={styles.note}>本轮只能送回一次。请选择要交给原实现会话的发现。</p>
      {findings.map((finding, i) => <label key={i}>
        <input type="checkbox" disabled={busy} checked={selected.includes(i + 1)} onChange={event =>
          setSelected(event.target.checked ? [...selected, i + 1].sort((a, b) => a - b) : selected.filter(n => n !== i + 1))} />
        送回发现 {i + 1} · {finding.position} · {finding.problem}
      </label>)}
      {error && <p role="alert" className={styles.error}>未能核实原会话或本轮证据。请查询审核请求，核对连接与投递记录。</p>}
      <Button disabled={busy || !selected.length} onClick={() => void send('inspect')}>预览送回内容</Button>
    </>}
    {message && <>
      <strong>{repo} #{number} · 第 {review.round} 轮 · 发现 {message.selected.join('、')}</strong>
      <div>提交 {check.head}</div>
      <div>尝试 {message.attempt_id}</div>
      <div>原实现会话 {message.session_id} · {message.instance_id} · {message.environment_id}</div>
      <pre>{message.text}</pre>
    </>}
    {(original || message) && <div>投递号 {original ?? message?.operation}</div>}
    {preview && !original && <>
      <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
        已核对原实现会话、提交和完整消息。只读送回，不批准命令或文件改动。</label>
      <div className={css.actions}>
        <Button onClick={() => { setPreview(undefined); setApproved(false) }}>重新选择</Button>
        <Button variant="primary" disabled={!approved || busy} onClick={() => void send('confirm')}>确认送回原实现会话</Button>
      </div>
    </>}
    {original && !busy && !delivered && <>
      <p role="status">投递结果待核对。只查原号，请勿重发。</p>
      <Button onClick={() => void send('history')}>查询原投递</Button>
    </>}
    {delivered && <p role="status">{review.status === 'historical'
      ? '历史投递 · 已送达原实现会话。保留本轮原文，仅供核对。'
      : '已送达原实现会话。请在原工作树修订并确认提交和推送，再检查新版本、发布证据，重新探测只读审核实例发起复审。'}</p>}
  </section>
}
