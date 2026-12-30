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

export function TicketPreview({ repo, revision, csrfToken, revalidate }: {
  repo: string
  revision: string
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}) {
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
  </main>
}
