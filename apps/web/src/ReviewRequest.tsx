import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { ResourceQueue, type ResourceStatus } from './ResourceQueue'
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
  resource?: ResourceStatus
  operation: string
  check_request: string
  current_check?: string
  target: { instance_id: string; environment_id: string; system_account: string }
  confirmation?: string
  prompt?: string
  completed?: boolean
  round?: number
  proof_request?: string
  publication?: string
  assessment?: { spec: string; quality: string; findings: Finding[] }
  verdict?: { operation: string; body: string; rows: Row[]; open: number[]; pull: { number: number } }
  status?: 'draft' | 'preview' | 'saved' | 'unknown' | 'historical' | 'invalid'
  passed?: boolean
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

  async function send(action: 'inspect' | 'confirm' | 'history', dispositions?: Row[]) {
    const saving = dispositions !== undefined
    const confirm = action === 'confirm'
    const inspect = action === 'inspect'
    if (pending.current || (confirm && (!view?.confirmation || (!saving && (!selected || !approved))))) return
    if (saving && (!original || (confirm && !view?.verdict))) return
    const request = confirm ? (saving ? view!.verdict!.operation : view!.operation) : newRequestId()
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(45_000)])
    if (confirm && !saving) setOriginal(request)
    setError('')
    // A refused preview must not discard the owner's other dispositions.
    const editing = view?.status === 'draft' && (action === 'history' || (saving && inspect))
    if (!editing) setView(undefined)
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
            dispositions, instance_id: confirm && !saving ? view?.target.instance_id : undefined, original: original || undefined } }),
      })
      if (editing && saving && response.status === 409 && await revalidate(signal)) {
        signal.throwIfAborted()
        setError('预览未通过，已保留本轮输入。请检查理由的长度与标点，或查询审核请求核对版本。')
        return
      }
      if (!response.ok) throw new Error()
      const data = await response.json()
      const target = data.target
      if (data.repo !== repo || data.number !== number || data.revision !== revision || data.task_id !== task ||
        data.bound_request !== bound || data.request_id !== request ||
        typeof data.check_request !== 'string' || !data.check_request ||
        (action === 'history' ? data.current_check : data.check_request) !== check.request_id ||
        data.head !== check.head || data.tree !== check.tree || data.manifest !== check.manifest ||
        !target?.instance_id || !target.system_account || !target.environment_id || !data.operation ||
        (action === 'history' || saving ? original && data.operation !== original : data.operation !== request) ||
        (saving && (data.verdict?.operation !== request || data.current_check !== check.request_id ||
          !data.completed || data.round !== view?.round || data.proof_request !== view?.proof_request ||
          data.publication !== view?.publication || JSON.stringify(data.assessment) !== JSON.stringify(view?.assessment) ||
          JSON.stringify(data.verdict?.rows) !== JSON.stringify(dispositions) ||
          (confirm && data.verdict?.body !== view?.verdict?.body) ||
          (inspect ? data.status !== 'preview' : !['saved', 'unknown'].includes(data.status)))) ||
        ((confirm || saving) && JSON.stringify(target) !== JSON.stringify(view!.target)) ||
        (inspect ? !data.confirmation || !(saving ? data.verdict?.body : data.prompt) : data.confirmation || typeof data.completed !== 'boolean') ||
        !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (!inspect) setOriginal(data.operation)
      setView(data)
    } catch {
      if (controller.signal.aborted) return
      setView(undefined)
      setError(saving ? (confirm
        ? '正文写入待核对。请查询审核请求，不要补发。'
        : '无法核实候选、证据或逐项处置。请查询审核请求后重新核对。') : inspect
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
      <ResourceQueue value={view?.resource} />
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
        <label>{view.prompt && view.confirmation && <input type="radio" checked={selected} onChange={() => setSelected(true)} />}
          {view.target.instance_id} · {view.target.system_account} · {view.target.environment_id} · Codex 只读</label>
        {view.status ? <ReviewVerdict
          key={JSON.stringify([revision, task, bound, check.request_id, check.head, check.tree, check.manifest, view.check_request,
            view.operation, view.round, view.proof_request, view.publication, view.status])}
          view={view} busy={busy} send={send} /> : view.confirmation ? <>
          <pre>{view.prompt}</pre>
          <label><input type="checkbox" disabled={!selected} checked={approved} onChange={e => setApproved(e.target.checked)} />
            已核对审核输入、目标实例与同版副本</label>
          <Button variant="primary" disabled={!selected || !approved} onClick={() => void send('confirm')}>确认发起一次审核</Button>
        </> : <p role="status">{view.completed ? '已收到本次审核回复，尚未判定结论。' : '审核结果待核对。请查询原请求，不要重复发起。'}</p>}
      </>}
    </div>
  </section>
}

type Row = { action: string; reason: string }
type Finding = {
  axis: 'spec' | 'quality'
  severity: 'BLOCKER' | 'SUGGESTION' | 'NITPICK'
  position: string
  problem: string
  basis: string
  suggestion: string
}

function ReviewVerdict({ view, busy, send }: {
  busy: boolean
  view: View
  send: (action: 'inspect' | 'confirm', rows: Row[]) => Promise<void>
}) {
  const { assessment, verdict, status } = view
  const [rows, setRows] = useState<Row[]>(() => assessment?.findings.map(() => ({ action: '', reason: '' })) ?? [])
  const [approved, setApproved] = useState(false)
  if (!assessment || status === 'invalid') return <p role="status">双维结论或逐项发现不完整，不能判定通过。</p>
  const update = (index: number, patch: Partial<Row>) =>
    setRows(rows.map((row, i) => i === index ? { ...row, ...patch } : row))
  const blocked = assessment.findings.flatMap((f, i) => f.severity === 'BLOCKER' ? [i + 1] : [])
  return <>
    <h3>第 {view.round} 轮 · {view.round === 1 ? '首轮' : '复审'}</h3>
    <div>证据修订 {view.proof_request}</div>
    <div>发布请求 {view.publication}</div>
    <strong>规格符合度 {assessment.spec} · 工程质量 {assessment.quality}</strong>
    <p role="status">
      {status === 'draft' && '已收到本次审核回复，请核对发现和处置。'}
      {status === 'preview' && '请核对草稿 PR 正文，确认后只更新评审小节。'}
      {status === 'historical' && '历史审核 · 无法核实当前版本与证据，不能沿用本轮结论。'}
      {status === 'unknown' && '正文写入待核对。请查询审核请求，不要补发。'}
      {status === 'saved' && (view.passed ? '已保存 · 本轮通过，尚未批准合并。' : '已保存 · 本轮未通过，须复审。')}
    </p>
    <strong>未解决 BLOCKER · {blocked.join('、') || '无'}</strong>
    {!assessment.findings.length && <p>本轮没有发现。</p>}
    {assessment.findings.map((f, i) => <fieldset disabled={busy} className={css.approvals} key={i}>
      <legend>{i + 1} · {f.severity} · {f.axis === 'spec' ? '规格符合度' : '工程质量'}</legend>
      <strong>{f.position} · {f.problem}</strong>
      <div>依据 · {f.basis}</div>
      <div>建议 · {f.suggestion}</div>
      {status === 'draft' && <>
        <label>处理 {i + 1}
          <select value={rows[i]?.action} onChange={event => update(i, { action: event.target.value })}>
            <option value="">请选择</option>
            <option>已修改</option>
            {f.severity !== 'BLOCKER' && <option>拒绝</option>}
            <option>暂不修改</option>
          </select>
        </label>
        <label>理由 {i + 1}
          <input value={rows[i]?.reason} onChange={event => update(i, { reason: event.target.value })} />
        </label>
      </>}
      {verdict && <div>处理 · {verdict.rows[i]?.action} · {verdict.rows[i]?.reason}</div>}
    </fieldset>)}
    {status === 'draft' && <>
      <p className={styles.note}>每条理由不超过 768 字节，请用单行纯文本，避免链接和特殊符号。已修改的内容须复审，本轮阻塞项仍保留。</p>
      <Button disabled={busy || rows.some(row => !row.action || !row.reason.trim())}
        onClick={() => void send('inspect', rows)}>预览评审正文</Button>
    </>}
    {verdict && <>
      <div>隔离替身 · 草稿 PR #{verdict.pull.number} · 写入请求 {verdict.operation}</div>
      {status === 'preview' && <>
        <pre>{verdict.body}</pre>
        <label><input type="checkbox" checked={approved} onChange={event => setApproved(event.target.checked)} />
          已核对审核来源、候选与证据版本、逐项处置和草稿正文</label>
        <Button variant="primary" disabled={!approved}
          onClick={() => void send('confirm', verdict.rows)}>确认保存本轮结论</Button>
      </>}
    </>}
  </>
}
