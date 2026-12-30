import { useLayoutEffect, useRef, useState } from 'react'
import { Button, Input } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Intent = {
  message: string
  task_id: string
  head: string
  permit: { files: string[] }
  plan: { changes: ('A' | 'M' | 'D')[]; tree: string; manifest: string }
}
type Preview = { intent: Intent; confirmation: string; request_id: string }
type Entry = {
  request_id: string
  intent: Intent
  phase: string
  report: null | { result: 'committed' | 'rejected' | 'changed' | 'unknown'; exit_code: number | null;
    head: string | null; parent: string | null; tree: string | null }
}

const changes = { A: '新增', M: '修改', D: '删除' }
const oid = (s: unknown) => typeof s === 'string' && /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(s)

function valid(intent: Intent, binding: Binding) {
  return intent.task_id === binding.task_id && !!intent.message && oid(intent.head) && oid(intent.plan.tree) &&
    /^[a-f0-9]{64}$/.test(intent.plan.manifest) && intent.permit.files.length > 0 &&
    intent.permit.files.length === intent.plan.changes.length && intent.permit.files.every(p => typeof p === 'string' && !!p) &&
    intent.plan.changes.every(k => Object.hasOwn(changes, k))
}

function result({ phase, report, intent }: Entry, base: string) {
  if (phase === 'Sent') return '已派发，请查询原请求'
  if (phase === 'Unknown' || !report) return '提交结果待核对，请勿重试'
  if (report.result === 'rejected') return 'Git 或钩子未通过，原分支未更新'
  if (report.result === 'changed') return '工作树、分支或暂存内容变化，未更新分支'
  if (report.result === 'committed' && report.exit_code === 0 && oid(report.head) && report.parent === base &&
      report.tree === intent.plan.tree && report.head !== intent.head) return '本地提交已核实'
  return '提交结果待核对，请勿重试'
}

export function CandidateCommit({ binding, csrfToken, revalidate, onSubmit }: {
  binding: Binding
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
  onSubmit: () => void
}) {
  const [message, setMessage] = useState('')
  const [preview, setPreview] = useState<Preview>()
  const [submitted, setSubmitted] = useState('')
  const [history, setHistory] = useState<Entry[]>()
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [ready, setReady] = useState(!binding.needs_review)
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    const confirm = action === 'confirm'
    if (pending.current || (confirm && (!preview || message !== preview.intent.message))) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
    const request = confirm && preview ? preview.request_id : newRequestId()
    const { repo, number, task_id, revision, bound_request } = binding
    if (confirm) {
      setSubmitted(request)
      setReady(false)
      onSubmit()
    }
    setPreview(undefined)
    setError('')
    setBusy(true)
    try {
      const response = await fetch('/api/github/commit', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ action, request_id: request, repo, number, task_id, revision,
          commit: { bound_request, message: action === 'history' ? undefined : message },
          confirmation: confirm ? preview?.confirmation : undefined }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      const keys = ['repo', 'number', 'task_id', 'revision', 'bound_request', 'base', 'branch', 'directory'] as const
      if (data.request_id !== request || keys.some(k => data[k] !== binding[k]) ||
          !Array.isArray(data.history) || !data.history.every((e: Entry) => valid(e.intent, binding)) ||
          !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'inspect') {
        if (!data.confirmation || !data.can_run || !valid(data.intent, binding) ||
            data.intent.message !== message || data.head !== data.intent.head) throw new Error()
        setPreview(data)
      }
      const missing = submitted && !data.history.some((e: Entry) => e.request_id === submitted)
      if (missing) setError('未查到原请求，请保留现场并核对，不要重复提交。')
      setReady(data.can_run === true && !missing)
      setHistory(data.history)
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect'
        ? '无法核对，请检查说明、登记的文件清单、完整暂存状态、分支和原钩子。'
        : '提交结果待核对，请按原请求查询，不要重复提交。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  const intent = preview?.intent
  return <section id="candidate-commit" className={css.binding} aria-label="本地候选提交">
    <h2>本地候选提交</h2>
    <p className={styles.note}>仅用于隔离试用。运行原钩子，只提交已暂存的登记文件，不推送。</p>
    {ready && <Input label="提交说明" value={message} disabled={busy} placeholder="feat(web): 支持恢复草稿"
      onChange={e => { setMessage(e.target.value); setPreview(undefined) }} />}
    {intent && <>
      <dl>
        <dt>工作树</dt><dd>{binding.directory}</dd>
        <dt>独占分支</dt><dd>{binding.branch}</dd>
        <dt>基线</dt><dd>{binding.base}</dd>
        <dt>当前提交</dt><dd>{intent.head}</dd>
        <dt>候选树</dt><dd>{intent.plan.tree}</dd>
        <dt>清单摘要</dt><dd>{intent.plan.manifest}</dd>
        <dt>提交说明</dt><dd>{intent.message}</dd>
        <dt>文件清单</dt><dd>{intent.permit.files.map((path, i) =>
          <p key={path}>{changes[intent.plan.changes[i]!]} · <bdi>{path}</bdi></p>)}</dd>
      </dl>
      {intent.head !== binding.base && <p>将修订上次核实的本地提交，父提交仍为原基线。</p>}
    </>}
    {error && <p role="alert" className={styles.error}>{error}</p>}
    <div className={css.actions}>
      {ready && (intent
        ? <Button variant="primary" disabled={busy} onClick={() => void send('confirm')}>确认本地提交</Button>
        : <Button disabled={busy || !message.trim()} onClick={() => void send('inspect')}>核对暂存内容</Button>)}
      <Button disabled={busy} onClick={() => void send('history')}>查询提交记录</Button>
    </div>
    <p role="status">{busy && '正在核对…'}{submitted && `本次提交请求 ${submitted}`}</p>
    {history && history.length > 0 && <h3>本次尝试的提交记录</h3>}
    {history?.slice().reverse().map(entry => <article key={entry.request_id}>
      <strong>{result(entry, binding.base)}</strong>
      <p>{entry.intent.message} · {entry.request_id}</p>
      {entry.report && <dl>
        <dt>Git 退出码</dt><dd>{entry.report.exit_code ?? '未执行'}</dd>
        {entry.report.head && <>
          <dt>实际提交</dt><dd>{entry.report.head}</dd>
          <dt>父提交</dt><dd>{entry.report.parent}</dd>
          <dt>实际代码树</dt><dd>{entry.report.tree}</dd>
        </>}
      </dl>}
    </article>)}
  </section>
}
