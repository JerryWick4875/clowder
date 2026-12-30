import { useLayoutEffect, useRef, useState } from 'react'
import { Badge, Button, Input } from '@clowder/ui'
import { BookOpenCheck, GitBranch } from 'lucide-react'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

interface Issue { number: number; state: 'open' | 'closed' }
interface Ticket extends Issue {
  repo: string
  revision: string
  ticket_digest?: string
  issue_id: string
  title: string
  labels: string[]
  assignees: string[]
  acceptance: string[]
  parent: Issue & { issue_id: string; title: string; constraints: string }
  comments_complete: boolean
  latest_claim: unknown
  dependencies_complete: boolean
  dependencies: Issue[]
  reasons: string[]
  candidate: boolean
}

const text = (value: unknown) => typeof value === 'string' && !!value.trim()
const strings = (value: unknown) => Array.isArray(value) && value.every(text)
const issue = (value: Issue) => Number.isSafeInteger(value?.number) && value.number > 0 &&
  (value.state === 'open' || value.state === 'closed')

function complete(ticket: Ticket) {
  return issue(ticket) && text(ticket.issue_id) && text(ticket.title) &&
    strings(ticket.labels) && strings(ticket.assignees) &&
    strings(ticket.acceptance) && ticket.acceptance.length > 0 &&
    issue(ticket.parent) && text(ticket.parent.issue_id) && text(ticket.parent.title) && text(ticket.parent.constraints) &&
    ticket.comments_complete === true && ticket.dependencies_complete === true &&
    Array.isArray(ticket.dependencies) && ticket.dependencies.every(issue) &&
    strings(ticket.reasons) && typeof ticket.candidate === 'boolean'
}

const reasons: Record<string, string> = {
  closed: '票据已关闭', assigned: '已有负责人', missing_ticket_label: '缺少任务标签',
  missing_ready_label: '尚未就绪', conflicting_labels: '标签冲突', claim_found: '已有领取记录',
  open_dependency: '前置项未关闭', merge_unverified: '前置项已关闭，合入情况待核对',
}
const unavailable = '待核对。请检查登录身份、仓库和票据内容，再重新读取。'

type Trial = {
  binding?: boolean
  repo: string
  revision: string
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

export function TicketPreview(props: Trial) {
  const { repo, revision, csrfToken, revalidate } = props
  const [input, setInput] = useState('')
  const [ticket, setTicket] = useState<Ticket | null>(null)
  const [confirming, setConfirming] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const pending = useRef<AbortController | null>(null)
  const heading = useRef<HTMLHeadingElement>(null)

  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (confirming) heading.current?.focus() }, [confirming])

  function reset(value: string) {
    pending.current?.abort()
    setInput(value)
    setBusy(false)
    setError('')
    setTicket(null)
    setConfirming(false)
  }

  async function read(previous?: Ticket) {
    if (busy) return
    const number = Number(input)
    if (!/^[1-9]\d*$/.test(input) || !Number.isSafeInteger(number)) {
      setError('请填写正整数票号。')
      return
    }
    const controller = new AbortController()
    const signal = controller.signal
    pending.current = controller
    const deadline = Date.now() + 20_000
    const timer = setTimeout(() => {
      controller.abort()
      setBusy(false)
      setError(unavailable)
    }, 20_000)
    signal.addEventListener('abort', () => clearTimeout(timer))
    setBusy(true)
    setTicket(null)
    setError('')
    try {
      const requestId = newRequestId()
      const response = await fetch('/api/github/ticket', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, revision, number, request_id: requestId }),
      })
      if (!response.ok) throw new Error()
      const { request_id, ...current } = await response.json() as Ticket & { request_id: string }
      signal.throwIfAborted()
      if (request_id !== requestId || current.repo !== repo || current.revision !== revision ||
          current.number !== number || !complete(current) ||
          (previous && JSON.stringify(previous) !== JSON.stringify(current)) ||
          !await revalidate(signal) || Date.now() >= deadline) throw new Error()
      signal.throwIfAborted()
      setConfirming(!!previous)
      setTicket(current)
    } catch {
      if (!signal.aborted) setError(unavailable)
    } finally {
      clearTimeout(timer)
      if (!signal.aborted) setBusy(false)
    }
  }

  const candidate = ticket?.candidate && !ticket.reasons.length && !ticket.dependencies.length &&
    ticket.state === 'open' && !ticket.assignees.length && ticket.latest_claim === null &&
    ticket.labels.includes('type:ticket') && ticket.labels.includes('ready-for-agent')
  return <main className={styles.content}>
    <div className={styles.eyebrow}><GitBranch aria-hidden />github.com/{repo}</div>
    <h1 ref={heading} tabIndex={-1}>{confirming ? '确认票据' : '选择 GitHub 票据'}</h1>
    <p>仅查看当前仓库的内容。不会领取票据或向会话发送指令。</p>
    {!confirming && <form className={css.lookup} onSubmit={event => { event.preventDefault(); void read() }}>
      <Input label="票号" inputMode="numeric" autoComplete="off" value={input}
        onChange={event => reset(event.target.value)} placeholder="例如 42" />
      <Button type="submit" variant="primary" busy={busy} disabled={busy || !input}>读取票据</Button>
    </form>}
    {busy && <p role="status">正在核对身份与票据…</p>}
    {error && <div className={styles.error} role="alert">{error}</div>}
    {ticket && <article className={styles.panel}>
      <header>
        <div className={styles.eyebrow}><BookOpenCheck aria-hidden />#{ticket.number}
          <Badge tone={ticket.state === 'open' ? 'success' : 'neutral'}>{ticket.state === 'open' ? '开放' : '已关闭'}</Badge>
        </div>
        <h2>{ticket.title}</h2>
        <div className={styles.note}>{ticket.labels.join(' · ')}　负责人 {ticket.assignees.join('、') || '暂无'}</div>
      </header>
      <section><h2>验收标准</h2><div className={css.text}>{ticket.acceptance.join('\n')}</div></section>
      <section><h2>前置项</h2>
        {ticket.dependencies.map(item => <div key={item.number}>#{item.number} · {item.state === 'open' ? '开放' : '已关闭'}</div>)}
        {!ticket.dependencies.length && '无依赖'}
      </section>
      <section><h2>父规格 #{ticket.parent.number} · {ticket.parent.title}</h2>
        <div className={css.text}>{ticket.parent.constraints}</div>
      </section>
      {confirming
        ? <Button onClick={() => reset(input)}>重新选票</Button>
        : candidate
          ? <Button variant="primary" onClick={() => void read(ticket)}>进入确认页</Button>
          : <div role="status">暂不能确认。{ticket.reasons.map(key => Object.hasOwn(reasons, key) ? reasons[key] : '信息待核对').join('。')}</div>}
    </article>}
    {props.binding && !busy && <WorktreeBinding key={input + String(confirming)}
      {...props} number={/^[1-9]\d*$/.test(input) ? Number(input) : 0}
      digest={confirming ? ticket?.ticket_digest : undefined} />}
  </main>
}

type Action = 'inspect' | 'confirm' | 'lookup'

interface Binding {
  request_id: string
  number: number
  revision: string
  repo: string
  branch: string
  base: string
  session_id: string
  environment_id: string
  instance_id: string
  system_account: string
  directory: string
  generation: number
  confirmation?: string
  task_id?: string
  bound_request?: string
  needs_review?: boolean
}

function WorktreeBinding({ number, repo, revision, digest, csrfToken, revalidate }: Trial & {
  number: number
  digest?: string
}) {
  const [view, setView] = useState<Binding>()
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [submitted, setSubmitted] = useState('')
  const pending = useRef<AbortController | null>(null)
  const result = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (view || error) result.current?.focus() }, [view, error])

  async function run(action: Action) {
    if (pending.current || !Number.isSafeInteger(number) || number < 1) return
    const request = action === 'confirm' && view?.confirmation ? view.request_id : newRequestId()
    if (action === 'confirm') setSubmitted(request)
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
    setBusy(true)
    setError('')
    setView(undefined)
    try {
      const response = await fetch('/api/github/binding', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, revision, number, request_id: request, action,
          ticket_digest: action === 'lookup' ? undefined : digest,
          confirmation: action === 'confirm' ? view?.confirmation : undefined }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json() as Binding
      signal.throwIfAborted()
      if (data.number !== number || data.repo !== repo || data.revision !== revision ||
          data.request_id !== request || !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (![data.session_id, data.environment_id, data.instance_id, data.system_account,
        data.directory, data.branch].every(text) || !Number.isSafeInteger(data.generation) || data.generation < 1 ||
        !/^[a-f0-9]{40}([a-f0-9]{24})?$/.test(data.base)) throw new Error()
      if (action === 'inspect' ? !text(data.confirmation) || data.task_id :
        !text(data.task_id) || !text(data.bound_request) || typeof data.needs_review !== 'boolean' ||
        data.confirmation || (action === 'confirm' && data.bound_request !== request)) throw new Error()
      setView(data)
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect'
        ? '工作树待核对。请检查配对、目录、分支和未提交的文件。'
        : '绑定待核对。请按原票号查询占用，核对请求号，不要重复提交。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.binding}>
    <h2>专用工作树</h2>
    {digest && <p className={styles.note}>仅保留已有工作树和分支，不修改文件，也不领取票据。</p>}
    {submitted && <p>本次请求 {submitted}</p>}
    <div ref={result} tabIndex={-1}>
      {busy && <p role="status">正在核对…</p>}
      {error && <p className={styles.error} role="alert">{error}</p>}
      {view && <>
        <p className={styles.notice} role="status">{view.task_id
          ? view.needs_review ? '保留占用，现场待核对' : '已独占绑定'
          : '请核对以下目标和基线'}</p>
        <dl>
          {view.task_id && <><dt>开发任务</dt><dd>{view.task_id}</dd><dt>绑定请求</dt><dd>{view.bound_request}</dd></>}
          <dt>票据</dt><dd>{repo} #{number}</dd>
          <dt>根会话</dt><dd>{view.session_id}</dd>
          <dt>环境与实例</dt><dd>{view.environment_id} · {view.system_account} · {view.instance_id} · 第 {view.generation} 代</dd>
          <dt>工作树</dt><dd>{view.directory}</dd>
          <dt>分支</dt><dd>{view.branch}</dd>
          <dt>基线</dt><dd>{view.base}</dd>
        </dl>
      </>}
    </div>
    <div>
      {digest && !submitted && !view && <Button disabled={busy} onClick={() => void run('inspect')}>核对工作树</Button>}
      {view?.confirmation && <Button variant="primary" disabled={busy} onClick={() => void run('confirm')}>确认基线并独占绑定</Button>}
      <Button disabled={busy || !number || !Number.isSafeInteger(number)} onClick={() => void run('lookup')}>查询绑定</Button>
    </div>
  </section>
}
