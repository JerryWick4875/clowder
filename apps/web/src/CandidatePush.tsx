import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { ResourceQueue, useResourceStatus } from './ResourceQueue'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Remote = { head: string | null }
type Intent = {
  task_id: string
  operation_id: string
  base: string
  expected: string | null
  version: { head: string; tree: string }
  permit: { number: number; pre_push: string }
}
type Entry = {
  cancelled?: boolean
  intent: Intent
  request_id: string
  phase: string
  report: null | { result: string; git_exit: number | null; hook_exit: number | null; remote: Remote | null }
}
type Preview = { intent: Intent; confirmation: string }

const oid = (v: unknown) => typeof v === 'string' && /^[a-f0-9]{40}$/.test(v)
function valid(intent: Intent, binding: Binding, request: string) {
  return intent.operation_id === request && intent.task_id === binding.task_id && intent.base === binding.base &&
    intent.permit.number === binding.number && /^[a-f0-9]{64}$/.test(intent.permit.pre_push) &&
    oid(intent.version.head) && oid(intent.version.tree) && intent.version.head !== binding.base &&
    (intent.expected === null || (oid(intent.expected) && intent.expected !== intent.version.head))
}
function result({ report, phase, intent, cancelled }: Entry) {
  if (cancelled === true && !report && (phase === 'Waiting' || phase === 'Confirmed')) return '推送已取消，未派发'
  if (phase === 'Sent') return '尚未完成，请查询原请求'
  if (phase === 'Waiting' || phase === 'Confirmed') {
    if (!report) return '未派发，请重新核对推送目标'
    if (report.result === 'pushed' && report.git_exit === 0 && report.hook_exit === 0 &&
      report.remote?.head === intent.version.head) return '推送已核实'
    if (report?.result === 'rejected') return '原 pre-push 钩子未通过，未推送'
    if (report?.result === 'changed') return '现场或远端已变化，未推送'
  }
  return '推送结果待核对，请勿重试'
}

export function CandidatePush({ binding, csrfToken, revalidate, onSubmit }: {
  binding: Binding
  onSubmit: () => void
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}) {
  const [preview, setPreview] = useState<Preview>()
  const [original, setOriginal] = useState('')
  const [resource, setResource] = useResourceStatus()
  const [history, setHistory] = useState<Entry[]>()
  const [observed, setObserved] = useState<Remote>()
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [ready, setReady] = useState(!binding.needs_review)
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function send(action: 'inspect' | 'confirm' | 'history' | 'cancel') {
    if (pending.current || (action === 'confirm' && !preview)) return
    const confirm = action === 'confirm' ? preview : undefined
    const request = action === 'cancel' ? resource?.latest?.request_id : confirm?.intent.operation_id ?? newRequestId()
    if (!request) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
    const { repo, number, task_id, revision, bound_request } = binding
    if (action === 'cancel') setOriginal(request)
    if (confirm) {
      setOriginal(request)
      setReady(false)
      onSubmit()
    }
    setBusy(true)
    setError('')
    setPreview(undefined)
    setObserved(undefined)
    try {
      const response = await fetch('/api/github/push', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ action, request_id: request, repo, number, task_id, revision,
          push: { bound_request, original: action === 'history' && original ? original : undefined },
          confirmation: confirm?.confirmation }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      const keys = ['repo', 'number', 'task_id', 'revision', 'bound_request', 'base', 'branch', 'directory'] as const
      if (data.request_id !== request || keys.some(k => data[k] !== binding[k]) ||
          !Array.isArray(data.history) || !data.history.every((e: Entry) => valid(e.intent, binding, e.request_id)) ||
          !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'inspect') {
        if (!data.confirmation || !data.can_run || !valid(data.intent, binding, request)) throw new Error()
        setPreview(data)
      }
      const missing = action === 'history' && original && !data.history.some((e: Entry) => e.request_id === original)
      if (missing) setError('未查到原推送请求，请保留现场，不要重复推送。')
      const unsettled = data.history.some((e: Entry) => e.phase === 'Sent' || e.phase === 'Unknown')
      setReady(!confirm && data.can_run === true && !missing && !unsettled)
      setHistory(data.history)
      setResource(data.resource, action, data.cancellation, request)
      setObserved(data.observed)
    } catch {
      if (controller.signal.aborted) return
      setResource(undefined, action)
      setError(action === 'cancel' ? '取消结果待核对。请查询推送记录，不要重发。' : action === 'inspect'
        ? '无法核对推送目标。请先核实本次提交、独占分支、原钩子和远端旧值。'
        : '无法确认结果，请查询原推送请求，不要重发。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  const intent = preview?.intent
  return <section className={css.binding} aria-label="推送候选提交">
    <h2>推送候选提交</h2>
    <p className={styles.note}>仅推送到本机隔离裸仓，不连接 GitHub。确认后按设备排队，执行完整的原 pre-push 钩子。</p>
    {intent && <dl>
      <dt>目标仓库</dt><dd>{binding.repo} #{binding.number} · 隔离替身</dd>
      <dt>独占分支</dt><dd>{binding.branch}</dd>
      <dt>原基线</dt><dd>{intent.base}</dd>
      <dt>候选提交</dt><dd>{intent.version.head}</dd>
      <dt>代码树</dt><dd>{intent.version.tree}</dd>
      <dt>预期远端</dt><dd>{intent.expected ?? '首次推送，分支必须不存在'}</dd>
      <dt>原钩子摘要</dt><dd>{intent.permit.pre_push}</dd>
    </dl>}
    {error && <p role="alert" className={styles.error}>{error}</p>}
    {!error && !busy && <ResourceQueue value={resource}
      onCancel={history?.at(-1)?.phase === 'Sent' && history.at(-1)?.request_id === resource?.latest?.request_id
        ? () => void send('cancel') : undefined} />}
    <div className={css.actions}>
      {ready && (intent
        ? <Button variant="primary" disabled={busy} onClick={() => void send('confirm')}>确认推送到隔离裸仓</Button>
        : <Button disabled={busy} onClick={() => void send('inspect')}>核对推送目标</Button>)}
      <Button disabled={busy} onClick={() => void send('history')}>查询推送记录</Button>
    </div>
    <p role="status">{busy && '正在核对…'}{original && `本次推送请求 ${original}`}</p>
    {observed && <p>当前远端提交 · {observed.head ?? '分支不存在'}</p>}
    {history && history.length === 0 && !preview && <p>本次尝试还没有推送记录。</p>}
    {history && history.length > 0 && <h3>本次尝试的推送记录</h3>}
    {history?.slice().reverse().map(entry => <article key={entry.request_id}>
      <strong>{result(entry)}</strong>
      <p>{entry.request_id}</p>
      <dl>
        <dt>候选提交</dt><dd>{entry.intent.version.head}</dd>
        {!entry.cancelled && <>
          <dt>pre-push 退出码</dt><dd>{entry.report?.hook_exit ?? '无已核实回执'}</dd>
          <dt>Git 退出码</dt><dd>{entry.report?.git_exit ?? '无已核实回执'}</dd>
          <dt>完成时远端</dt><dd>{entry.report?.remote ? entry.report.remote.head ?? '分支不存在' : '待核对'}</dd>
        </>}
      </dl>
    </article>)}
  </section>
}
