import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { ResourceQueue, useResourceStatus } from './ResourceQueue'
import { SpecAcceptance, type Spec } from './SpecAcceptance'
import { ReviewDelivery, type Implementation } from './ReviewDelivery'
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
  archived?: { operation: string; round: number; current: string }
  implementation?: Implementation
  canReview: boolean
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

type Acceptance = {
  status: 'available' | 'preview' | 'unknown' | 'partial' | 'complete'
  operation?: string
  comment?: string
  rows?: { id: string; criterion: string; actual: string; evidence: string }[]
  steps: { operation: string; action: 'comment' | 'check' | 'release'; confirmed: boolean }[]
}

type Squash = {
  status: 'available' | 'preview' | 'blocked' | 'unknown' | 'merged'
  operation?: string
  external?: boolean
  sha?: string
  tree?: string
  ticket?: 'open' | 'closed'
  ci?: { result: string; run: number; attempt: number }
}

type View = {
  head: string
  spec?: Spec
  squash?: Squash
  acceptance?: Acceptance
  operation: string
  check_request: string
  current_check?: string
  target: { instance_id: string; environment_id: string; system_account: string }
  confirmation?: string
  prompt?: string
  completed?: boolean
  outcome?: 'ended' | 'interrupted' | 'skipped' | 'cancelled'
  round?: number
  proof_request?: string
  publication?: string
  assessment?: { spec: string; quality: string; findings: Finding[] }
  verdict?: { operation: string; body: string; rows: Row[]; open: number[]; pull: { number: number } }
  status?: 'draft' | 'preview' | 'saved' | 'unknown' | 'historical' | 'invalid'
  passed?: boolean
  review_delivery_v1?: boolean
  delivery_operation?: string
  ready_pr?: boolean
  ready?: {
    operation: string
    status: 'preview' | 'blocked' | 'unknown' | 'ready'
    actor?: string
    ci?: { title: string; target: { base_sha: string; branch: string }; merge_tree: string
      checks: { workflow: string; job: string; result: string; run: number; attempt: number }[] }
    comment?: { url: string; body: string; attachments: unknown[] }
  }
}

export function ReviewRequest({ archived, implementation, repo, number, task, revision, bound, check, canReview, csrfToken, revalidate }: Props) {
  const [view, setView] = useState<View>()
  const [resource, setResource] = useResourceStatus()
  const [original, setOriginal] = useState(archived?.operation ?? '')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [selected, setSelected] = useState(false)
  const [approved, setApproved] = useState(false)
  const pending = useRef<AbortController | null>(null)
  const originalTarget = useRef<View['target']>(undefined)
  const result = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (view || error) result.current?.focus() }, [view, error])

  async function send(action: 'inspect' | 'confirm' | 'history' | 'cancel', dispositions?: Row[] | 'ready' | 'accept' | 'squash' | 'spec') {
    if (archived && action !== 'history') return
    const spec = dispositions === 'spec'
    const merging = dispositions === 'squash'
    const accepting = dispositions === 'accept'
    const ready = dispositions === 'ready'
    const saving = Array.isArray(dispositions)
    const followup = dispositions !== undefined
    const confirm = action === 'confirm'
    const cancel = action === 'cancel'
    const inspect = action === 'inspect'
    if (pending.current || (confirm && (!view?.confirmation || (!followup && (!selected || !approved))))) return
    if (saving && (!original || (confirm && !view?.verdict))) return
    if (ready && (!original || !view?.passed || !view.verdict || (confirm && view.ready?.status !== 'preview'))) return
    if (accepting && (!original || view?.ready?.status !== 'ready' ||
      (confirm && view.acceptance?.status !== 'preview'))) return
    if (merging && (!original || view?.acceptance?.status !== 'complete' || view.ready?.status !== 'ready' ||
      view.squash?.status !== (confirm ? 'preview' : 'available'))) return
    if (spec && (!original || !view?.spec || !view.squash?.operation ||
      (confirm && view.spec.status !== 'preview'))) return
    const request = cancel ? original : !confirm ? newRequestId()
      : spec ? view?.spec?.operation
      : merging ? view?.squash?.operation
      : accepting ? view?.acceptance?.operation
      : ready ? view?.ready?.operation
      : saving ? view?.verdict?.operation : view?.operation
    if (!request) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(45_000)])
    if (confirm && !followup) {
      setOriginal(request)
      originalTarget.current = view?.target
    }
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
            spec: spec ? { merge: view?.squash?.operation,
              approved: confirm ? view?.spec?.rows?.map(r => r.id) : undefined } : undefined,
            squash: merging ? view?.ready?.operation : undefined,
            acceptance: accepting ? { ready: view?.ready?.operation,
              approved: confirm ? view?.acceptance?.rows?.map(r => r.id) : undefined } : undefined,
            dispositions: saving ? dispositions : undefined, ready: ready ? view?.verdict?.operation : undefined,
            instance_id: confirm && !followup ? view?.target.instance_id : undefined, original: cancel ? undefined : original || undefined } }),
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
        (action === 'history' ? data.current_check : data.check_request) !== (archived?.current ?? check.request_id) ||
        (archived && (data.status !== 'historical' || data.check_request !== check.request_id || data.round !== archived.round)) ||
        data.head !== check.head || data.tree !== check.tree || data.manifest !== check.manifest ||
        !target?.instance_id || !target.system_account || !target.environment_id || !data.operation ||
        (action === 'history' || followup ? original && data.operation !== original : data.operation !== request) ||
        (action === 'history' && originalTarget.current &&
          (target.environment_id !== originalTarget.current.environment_id || target.instance_id !== originalTarget.current.instance_id ||
            target.system_account !== originalTarget.current.system_account)) ||
        (data.outcome != null && (data.completed !== false || data.status || data.assessment || data.verdict ||
          !['ended', 'skipped', 'interrupted', 'cancelled'].includes(data.outcome))) ||
        (saving && (data.verdict?.operation !== request || data.current_check !== check.request_id ||
          !data.completed || data.round !== view?.round || data.proof_request !== view?.proof_request ||
          data.publication !== view?.publication || JSON.stringify(data.assessment) !== JSON.stringify(view?.assessment) ||
          JSON.stringify(data.verdict?.rows) !== JSON.stringify(dispositions) ||
          (confirm && data.verdict?.body !== view?.verdict?.body) ||
          (inspect ? data.status !== 'preview' : !['saved', 'unknown'].includes(data.status)))) ||
        ((confirm || followup || cancel) && JSON.stringify(target) !== JSON.stringify(view!.target)) ||
        (spec ? !matchesSpec(data, view!, request, inspect) :
          merging ? !matchesSquash(data, view!, request, inspect) :
          accepting ? !matchesAcceptance(data, view!, request, inspect) :
          ready ? !matchesReady(data, view!, request, inspect) :
          inspect ? !data.confirmation || !(saving ? data.verdict?.body : data.prompt) : data.confirmation || typeof data.completed !== 'boolean') ||
        !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (!inspect) {
        setOriginal(data.operation)
        originalTarget.current = target
      }
      setResource(data.resource, action, data.cancellation, request)
      setView(data)
    } catch {
      if (controller.signal.aborted) return
      setResource(undefined, action)
      setView(undefined)
      setError(cancel ? '取消结果待核对。请查询审核请求，不要重发。' : spec ? (confirm ? '父规格验收待核对。请查询审核请求，不要补发。'
        : '无法核实父规格、子票或合入记录。请查询审核请求后重新核对。') : merging ? (confirm ? '压缩合并待核对。请查询审核请求，不要补发。'
        : '无法核实合并条件。请查询审核请求，重新核对版本和权限。') : accepting ? (confirm ? '本票回写待核对。请查询审核请求，不要补发。'
        : '无法核实本票、候选或报告。请查询审核请求，重新核对。') : ready ? (confirm ? '转 Ready 待核对。请查询审核请求，不要补发。'
        : '当前候选、主干、CI、证据或评审无法核实。请查询审核请求，版本变化后须重新检查。') : saving ? (confirm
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

  return <section className={css.approvals + ' ' + css.proof} aria-label={archived ? '历史审核' : '独立审核'}>
    {archived ? <Button disabled={busy} onClick={() => void send('history')}>查看第 {archived.round} 轮历史审核</Button> : <>
      <h2>独立审核</h2>
      <p className={styles.note}>在同一提交的只读副本中新开一次离线委派。不会沿用实现会话或批准权限。</p>
      <div className={css.actions}>
        {canReview && !original && <Button disabled={busy} onClick={() => void send('inspect')}>探测只读审核实例</Button>}
        <Button disabled={busy} onClick={() => void send('history')}>查询审核请求</Button>
      </div>
    </>}
    <div className={css.patch} ref={result} tabIndex={-1}>
      {busy && <p role="status">正在核对审核请求…</p>}
      {original && <div>审核请求 {original}</div>}
      {error && <p role="alert" className={styles.error}>{error}</p>}
      {view && <ResourceQueue value={resource} onCancel={!archived && !busy && !view.completed &&
        view.operation === original && original === resource?.latest?.request_id && view.check_request === check.request_id
        ? () => void send('cancel') : undefined} />}
      {view && <>
        {!archived && view.current_check && <>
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
        </> : <p role="status">{view.completed ? '已收到本次审核回复，尚未判定结论。' :
          view.outcome === 'interrupted' ? '本次审核已中止，没有可用结论。' :
          view.outcome === 'cancelled' ? '审核已取消，未派发' :
          view.outcome === 'skipped' ? '本次审核已中止，未派发到审核实例。' :
          view.outcome === 'ended' ? '已核实执行结束，审核结果仍待核对。请勿重复发起。' :
          '审核结果待核对。请查询原请求，不要重复发起。'}</p>}
        {implementation && view.verdict && view.assessment?.findings.length && view.review_delivery_v1 === true &&
          (view.delivery_operation || (!archived && view.status === 'saved' && !view.ready)) ?
          <ReviewDelivery key={JSON.stringify([revision, task, bound, implementation.session_id,
            implementation.instance_id, implementation.environment_id, implementation.attempt_id, check.request_id, view.operation,
            view.round, view.proof_request, view.publication, view.delivery_operation])}
            repo={repo} number={number} task={task} revision={revision} bound={bound}
            check={{ ...check, request_id: view.check_request }} implementation={implementation} review={view} findings={view.assessment.findings}
            csrfToken={csrfToken} revalidate={revalidate} /> : null}
        {!archived && view.ready_pr && view.verdict && (view.ready || view.passed) && <ReadyGate
          key={view.ready?.operation} view={view} repo={repo} head={check.head} send={action => void send(action, 'ready')} />}
        {!archived && view.acceptance && <TicketAcceptance value={view.acceptance} number={number}
          send={action => void send(action, 'accept')} />}
        {!archived && view.squash && <SquashMerge value={view.squash} view={view} repo={repo} number={number}
          send={action => void send(action, 'squash')} />}
        {!archived && view.spec && <SpecAcceptance key={view.spec.operation} value={view.spec} repo={repo}
          actor={view.ready?.actor} send={action => void send(action, 'spec')} />}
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
      {status === 'saved' && (view.passed ? '已保存 · 本轮通过。' : '已保存 · 本轮未通过，须复审。')}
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
      <div>隔离替身 · {view.ready ? 'PR' : '草稿 PR'} #{verdict.pull.number} · 写入请求 {verdict.operation}</div>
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

function matchesReady(data: View, prior: View, request: string, inspect: boolean) {
  const ready = data.ready
  if (ready?.operation !== request || data.current_check !== prior.check_request ||
    JSON.stringify(data.verdict) !== JSON.stringify(prior.verdict) || data.publication !== prior.publication ||
    data.round !== prior.round || data.proof_request !== prior.proof_request || !data.completed || !data.ready_pr ||
    JSON.stringify(data.assessment) !== JSON.stringify(prior.assessment)) return false
  if (inspect) return data.passed && ready.ci && ready.comment &&
    (ready.status === 'preview' ? !!data.confirmation : ready.status === 'blocked' && !data.confirmation)
  return !data.confirmation && (ready.status === 'unknown' || (ready.status === 'ready' &&
    JSON.stringify(ready.ci) === JSON.stringify(prior.ready?.ci) &&
    JSON.stringify(ready.comment) === JSON.stringify(prior.ready?.comment)))
}

function ReadyGate({ view, repo, head, send }: {
  view: View
  repo: string
  head: string
  send: (action: 'inspect' | 'confirm') => void
}) {
  const [approved, setApproved] = useState(false)
  const { ready, verdict } = view
  const ci = ready?.ci
  return <section aria-label="转 Ready" className={css.approvals + ' ' + css.ready}>
    <h3>隔离替身 · PR #{verdict?.pull.number}</h3>
    {ready && <div>转 Ready 请求 {ready.operation}</div>}
    {ready?.status === 'unknown' ? <p role="status">转 Ready 待核对。请查询审核请求，不要补发。</p> : <>
      {ci && ready?.comment && <>
        <strong>{repo} · {ci.target.branch} → main · @{ready.actor}</strong>
        <div>{ci.title}</div>
        <div>候选 {head}</div>
        <div>主干 {ci.target.base_sha}</div>
        <div>待合并树 {ci.merge_tree}</div>
        <div>第 {view.round} 轮独立审核 · 规格符合度 {view.assessment?.spec} · 工程质量 {view.assessment?.quality}</div>
        <div>验收报告 PASS · 已回读 {ready.comment.attachments.length} 份附件</div>
        <details><summary>查看报告与附件地址</summary>{ready.comment.url}<pre>{ready.comment.body}</pre></details>
        {ci.checks.map(c => <div key={c.workflow}>
          <a target="_blank" rel="noreferrer" href={`https://github.com/${repo}/actions/runs/${c.run}/attempts/${c.attempt}`}>
            {c.workflow} / {c.job}
          </a> · {c.result}
        </div>)}
      </>}
      {ready?.status === 'blocked' && <p role="status">
        CI 未通过或缺项。check 和 title 必须成功。<a href="#candidate-commit">修订候选</a> 后请重新检查、取证和审核。
      </p>}
      {ready?.status === 'ready' ? <strong role="status">已转为 Ready。</strong>
        : ready?.status === 'preview' ? <>
          <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
            已核对发布人、版本、待合并树、CI、报告和独立评审</label>
          <Button variant="primary" disabled={!approved} onClick={() => send('confirm')}>确认转为 Ready</Button>
        </> : <Button onClick={() => send('inspect')}>核对转 Ready 条件</Button>}
    </>}
  </section>
}

function matchesAcceptance(data: View, prior: View, request: string, inspect: boolean) {
  const value = data.acceptance
  if (!value || value.operation !== request || data.current_check !== prior.check_request ||
    data.ready?.operation !== prior.ready?.operation || data.publication !== prior.publication ||
    data.proof_request !== prior.proof_request || JSON.stringify(data.verdict) !== JSON.stringify(prior.verdict)) return false
  if (!inspect && value.status === 'unknown') return !data.confirmation
  if (!data.passed || JSON.stringify(data.ready) !== JSON.stringify(prior.ready)) return false
  return inspect ? value.status === 'preview' && !!value.rows?.length && !!value.comment && !!data.confirmation &&
    value.rows.every(row => /^[0-9a-f]{64}$/.test(row.id)) && new Set(value.rows.map(row => row.id)).size === value.rows.length
    : !data.confirmation && (value.status === 'partial' || (value.status === 'complete' &&
      value.steps.length === 3 && value.steps.every(step => step.confirmed)))
}

const effects = { comment: '证据评论', check: '勾选通过项', release: '摘除 in-progress' } as const

function TicketAcceptance({ value, number, send }: {
  value: Acceptance
  number: number
  send: (action: 'inspect' | 'confirm') => void
}) {
  const [checked, setChecked] = useState<string[]>([])
  const [approved, setApproved] = useState(false)
  const { status, rows, steps } = value
  return <section aria-label="本票验收" className={css.approvals}>
    <h3>隔离替身 · 验收 #{number}</h3>
    {steps.map(step => <div key={step.operation}>
      {effects[step.action]} · {step.confirmed ? (status === 'unknown' ? '曾核实' : '已核实') : '待核对'} · {step.operation}
    </div>)}
    {status === 'complete' ? <strong role="status">本票验收已回写。</strong>
      : status === 'unknown' ? <p role="status">本票回写待核对。请查询审核请求，不要补发。</p>
      : status === 'preview' && rows ? <>
        {rows.map(({ id, criterion, actual, evidence }) => <label key={id}>
          <input type="checkbox" checked={checked.includes(id)} onChange={e =>
            setChecked(e.target.checked ? [...checked, id] : checked.filter(c => c !== id))} />
          {criterion.slice(6)} · PASS<br />实际 · {actual}<br />证据 · {evidence}
        </label>)}
        <pre>{value.comment}</pre>
        <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
          已核对目标和报告，同意{['追加证据评论', '勾选通过项', '摘除 in-progress'].slice(steps.length).join('、')}。保留负责人，不关票。</label>
        <Button variant="primary" disabled={!approved || checked.length !== rows.length}
          onClick={() => send('confirm')}>确认回写本票</Button>
      </> : <>
        {status === 'partial' && <p role="status">尚有未写入的步骤。请重新核对后确认剩余操作。</p>}
        <Button onClick={() => send('inspect')}>预览本票验收</Button>
      </>}
  </section>
}

function matchesSquash(data: View, prior: View, request: string, inspect: boolean) {
  const value = data.squash
  if (!value || value.operation !== request || data.current_check !== prior.check_request || value.external ||
    data.publication !== prior.publication || data.proof_request !== prior.proof_request || data.round !== prior.round ||
    JSON.stringify(data.verdict) !== JSON.stringify(prior.verdict) ||
    JSON.stringify(data.assessment) !== JSON.stringify(prior.assessment) ||
    JSON.stringify(data.ready) !== JSON.stringify(prior.ready) ||
    JSON.stringify(data.acceptance?.steps) !== JSON.stringify(prior.acceptance?.steps) ||
    data.acceptance?.status !== 'complete' || !data.passed) return false
  return inspect ? value.status === 'preview' ? !!data.confirmation : value.status === 'blocked' && !data.confirmation
    : !data.confirmation && (value.status === 'unknown' || value.status === 'merged' && !!value.sha)
}

function SquashMerge({ value, view, repo, number, send }: {
  value: Squash
  view: View
  repo: string
  number: number
  send: (action: 'inspect' | 'confirm') => void
}) {
  const [approved, setApproved] = useState(false)
  const { status, sha, tree, ticket, ci } = value
  const expected = view.ready?.ci
  const mismatch = tree && tree !== expected?.merge_tree
  const failed = ci && ci.result !== 'pending' && ci.result !== 'success'
  const complete = tree && !mismatch && ticket === 'closed' && ci?.result === 'success'
  return <section aria-label="压缩合并" className={css.approvals + ' ' + css.ready}>
    <h3>隔离替身 · {repo} · PR #{view.verdict?.pull.number}</h3>
    {value.operation && <div>{value.external ? '外部合并' : '压缩合并请求'} · {value.operation}</div>}
    {status === 'available' && <Button onClick={() => send('inspect')}>核对压缩合并条件</Button>}
    {status === 'blocked' && <p role="status">无法保证仓库合并条件。请维护者在工作台外核实处理，再查询审核请求。</p>}
    {status === 'preview' && expected && <>
      <strong>@{view.ready?.actor} · {expected.target.branch} → main</strong>
      <div>主干 {expected.target.base_sha}</div>
      <div>待合并树 {expected.merge_tree}</div>
      <div>候选 {view.head}</div>
      <p>仓库允许压缩合并。检查、报告、双维评审和本票验收已核实。</p>
      <details><summary>提交说明原文 · {expected.title}</summary><pre>{view.verdict?.body}</pre></details>
      <p>按此版本压缩为一个提交，将通过 PR 关联关闭 #{number}。保留分支和工作树。</p>
      <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
        我是维护者，已核对仓库、候选、主干、验收和提交说明，批准这一次合并</label>
      <Button variant="primary" disabled={!approved} onClick={() => send('confirm')}>确认压缩合并</Button>
    </>}
    {status === 'unknown' && <p role="status">压缩合并待核对。请查询审核请求，不要补发。</p>}
    {status === 'merged' && <>
      <div>合入提交 {sha}</div>
      <div>合入树 {tree ?? '待核对'}{mismatch && ' · 与确认版本不符'}</div>
      <div>本票 #{number} · {ticket === 'closed' ? '已关闭' : ticket === 'open' ? '仍开放' : '待核对'}</div>
      {ci ? <a target="_blank" rel="noreferrer" href={`https://github.com/${repo}/actions/runs/${ci.run}/attempts/${ci.attempt}`}>
        主干 CI · {ci.result}</a> : <div>主干 CI · 待核对</div>}
      <strong role="status">{complete ? '交付完成' : mismatch || failed ? '已合入，后续检查未通过。' : '已合入，后续结果待核对。'}</strong>
    </>}
  </section>
}

function matchesSpec(data: View, prior: View, request: string, inspect: boolean) {
  const value = data.spec
  if (!value || value.operation !== request || value.number !== prior.spec?.number ||
    data.current_check !== prior.check_request || data.publication !== prior.publication ||
    data.proof_request !== prior.proof_request || data.round !== prior.round ||
    JSON.stringify(data.verdict) !== JSON.stringify(prior.verdict) ||
    JSON.stringify(data.squash) !== JSON.stringify(prior.squash) ||
    JSON.stringify(data.ready) !== JSON.stringify(prior.ready)) return false
  if (!inspect) return !data.confirmation && ['unknown', 'partial', 'complete'].includes(value.status)
  if (value.status === 'blocked') return !data.confirmation
  return value.status === 'preview' && !!data.confirmation && !!value.rows?.length && !!value.comment &&
    !!value.children?.length && value.rows.every(row => /^[0-9a-f]{64}$/.test(row.id)) &&
    new Set(value.rows.map(row => row.id)).size === value.rows.length
}
