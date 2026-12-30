import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Props = {
  repo: string
  number: number
  task: string
  revision: string
  bound: string
  check: { request_id: string; head: string; tree: string; manifest: string }
  canReview: boolean
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

type View = {
  operation: string
  check_request: string
  current_check?: string
  target: { instance_id: string; environment_id: string; system_account: string }
  confirmation?: string
  prompt?: string
  completed?: boolean
}

export function ReviewRequest({ repo, number, task, revision, bound, check, canReview, csrfToken, revalidate }: Props) {
  const [view, setView] = useState<View>()
  const [original, setOriginal] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [selected, setSelected] = useState(false)
  const [approved, setApproved] = useState(false)
  const pending = useRef<AbortController | null>(null)
  const result = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (view || error) result.current?.focus() }, [view, error])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    const confirm = action === 'confirm'
    const inspect = action === 'inspect'
    if (pending.current || (confirm && (!selected || !approved || !view?.confirmation))) return
    const request = confirm ? view!.operation : newRequestId()
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(45_000)])
    if (confirm) setOriginal(request)
    setError('')
    setView(undefined)
    setApproved(false)
    setSelected(false)
    setBusy(true)
    try {
      const response = await fetch('/api/github/review', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, number, task_id: task, revision, request_id: request, action,
          confirmation: confirm ? view?.confirmation : undefined,
          review: { bound_request: bound, check_request: check.request_id,
            instance_id: confirm ? view?.target.instance_id : undefined, original: original || undefined } }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      const target = data.target
      if (data.repo !== repo || data.number !== number || data.revision !== revision || data.task_id !== task ||
        data.bound_request !== bound || data.request_id !== request ||
        typeof data.check_request !== 'string' || !data.check_request ||
        (action === 'history' ? data.current_check : data.check_request) !== check.request_id ||
        data.head !== check.head || data.tree !== check.tree || data.manifest !== check.manifest ||
        !target?.instance_id || !target.system_account || !target.environment_id || !data.operation ||
        (action === 'history' ? original && data.operation !== original : data.operation !== request) ||
        (confirm && JSON.stringify(target) !== JSON.stringify(view!.target)) ||
        (inspect ? !data.confirmation || !data.prompt : data.confirmation || typeof data.completed !== 'boolean') ||
        !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (!inspect) setOriginal(data.operation)
      setView(data)
    } catch {
      if (!controller.signal.aborted) setError(inspect
        ? '无法核实只读实例、同版副本或完整证据。请检查候选和发布记录，已发起的审核请查询原请求。'
        : '无法核实审核请求。请查询原号，不要补发。若确认未派发，请查询检查记录后重新核对。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.approvals + ' ' + css.proof} aria-label="独立审核">
    <h2>独立审核</h2>
    <p className={styles.note}>在同一提交的只读副本中新开一次离线委派。不会沿用实现会话或批准权限。</p>
    <div className={css.actions}>
      {canReview && !original && <Button disabled={busy} onClick={() => void send('inspect')}>探测只读审核实例</Button>}
      <Button disabled={busy} onClick={() => void send('history')}>查询审核请求</Button>
    </div>
    <div className={css.patch} ref={result} tabIndex={-1}>
      {busy && <p role="status">正在核对审核请求…</p>}
      {original && <div>审核请求 {original}</div>}
      {error && <p role="alert" className={styles.error}>{error}</p>}
      {view && <>
        {view.current_check && <>
          <div>原审核检查 {view.check_request}</div>
          {view.check_request !== view.current_check && <>
            <div>当前检查 {view.current_check}</div>
            <div>历史审核 · 检查已重跑，原回复不适用于当前检查。</div>
          </>}
        </>}
        <strong>提交 {check.head}</strong>
        <div>代码树 {check.tree}</div>
        <label>{view.confirmation && <input type="radio" checked={selected} onChange={() => setSelected(true)} />}
          {view.target.instance_id} · {view.target.system_account} · {view.target.environment_id} · Codex 只读</label>
        {view.confirmation ? <>
          <pre>{view.prompt}</pre>
          <label><input type="checkbox" disabled={!selected} checked={approved} onChange={e => setApproved(e.target.checked)} />
            已核对审核输入、目标实例与同版副本</label>
          <Button variant="primary" disabled={!selected || !approved} onClick={() => void send('confirm')}>确认发起一次审核</Button>
        </> : <p role="status">{view.completed ? '已收到本次审核回复，尚未判定结论。' : '审核结果待核对。请查询原请求，不要重复发起。'}</p>}
      </>}
    </div>
  </section>
}
