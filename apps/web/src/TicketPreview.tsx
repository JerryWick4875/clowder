import { useLayoutEffect, useRef, useState } from 'react'
import { Badge, Button, Input } from '@clowder/ui'
import { BookOpenCheck, GitBranch } from 'lucide-react'
import { DevelopmentPatch, validPatches, type Patches, type PatchIndex } from './DevelopmentPatch'
import { ParallelTasks, type TaskCard } from './TaskSummary'
import { ResourceScope } from './ResourceQueue'
import { ProjectChecks } from './ProjectChecks'
import { newRequestId } from './requestId'
import { CandidateCommit } from './CandidateCommit'
import { CandidatePush } from './CandidatePush'
import { TicketHandoff } from './TicketHandoff'
import { CandidateDraft } from './CandidateDraft'
import { CandidateDiff } from './CandidateDiff'
import styles from './App.module.css'
import css from './TicketPreview.module.css'
import { DevelopmentBatch } from './DevelopmentBatch'
import { ReportIssue } from './ReportIssue'

interface Issue { number: number; state: 'open' | 'closed' }
interface Dependency extends Issue {
  issue_id?: string
  delivery?: { pull: number; merge: string; main: string }
}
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
  dependencies: Dependency[]
  reasons: string[]
  candidate: boolean
}

const text = (value: unknown) => typeof value === 'string' && !!value.trim()
const strings = (value: unknown) => Array.isArray(value) && value.every(text)
const issue = (value: Issue) => Number.isSafeInteger(value?.number) && value.number > 0 &&
  (value.state === 'open' || value.state === 'closed')

function verified(item: Dependency) {
  const proof = item.delivery
  const sha = (value: unknown) => typeof value === 'string' && /^[a-f0-9]{40}$/.test(value) && !/^0+$/.test(value)
  return item.state === 'closed' && text(item.issue_id) && !!proof &&
    Number.isSafeInteger(proof.pull) && proof.pull > 0 && sha(proof.merge) && sha(proof.main)
}

function ready(ticket: Ticket) {
  return ticket.state === 'open' && !ticket.assignees.length && ticket.latest_claim === null &&
    ticket.labels.includes('type:ticket') && ticket.labels.includes('ready-for-agent')
}

function verifiedCandidate(ticket: Ticket | null) {
  return ticket?.candidate && !ticket.reasons.length && ticket.dependencies.length > 0 &&
    ticket.dependencies.every(verified) && ready(ticket)
}

function complete(ticket: Ticket, publicRead?: boolean) {
  return issue(ticket) && text(ticket.issue_id) && text(ticket.title) &&
    strings(ticket.labels) && strings(ticket.assignees) &&
    strings(ticket.acceptance) && ticket.acceptance.length > 0 &&
    issue(ticket.parent) && text(ticket.parent.issue_id) && text(ticket.parent.title) && text(ticket.parent.constraints) &&
    ticket.comments_complete === true && ticket.dependencies_complete === true &&
    Array.isArray(ticket.dependencies) && ticket.dependencies.every(issue) &&
    ticket.dependencies.every(item => item.delivery === undefined || (publicRead && verified(item))) &&
    new Set(ticket.dependencies.flatMap(item => item.delivery ? [item.delivery.main] : [])).size <= 1 &&
    strings(ticket.reasons) && typeof ticket.candidate === 'boolean'
}

const reasons: Record<string, string> = {
  closed: '票据已关闭', assigned: '已有负责人', missing_ticket_label: '缺少任务标签',
  missing_ready_label: '尚未就绪', conflicting_labels: '标签冲突', claim_found: '已有领取记录',
  open_dependency: '前置项未关闭', merge_unverified: '前置项已关闭，合入情况待核对',
}
const unavailable = '待核对。请检查登录身份、仓库和票据内容，再重新读取。'

type LiveEnvironment = {
  id: string
  system_account: string
  status: 'online' | 'offline' | 'revoked'
  schedulable: boolean
  connection_generation: number | null
}

export type Trial = {
  batch?: number[]
  live?: LiveEnvironment[] | null
  index?: PatchIndex
  development?: boolean
  patch?: boolean
  binding?: boolean
  creation?: boolean
  release?: boolean
  publicRead?: boolean
  sandbox?: boolean
  repo: string
  revision: string
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

export function TicketPreview(props: Trial) {
  return props.batch ? <Supervision {...props} /> : <SingleTicket key={props.revision} {...props} />
}

function Supervision(props: Trial & { close?: () => void }) {
  const [suspended, setSuspended] = useState(document.hidden || !navigator.onLine)
  useLayoutEffect(() => {
    const suspend = () => setSuspended(true)
    const resume = () => setSuspended(document.hidden || !navigator.onLine)
    const events = { blur: suspend, focus: resume, offline: suspend, online: resume, pagehide: suspend, pageshow: resume }
    for (const [name, handler] of Object.entries(events)) window.addEventListener(name, handler)
    document.addEventListener('visibilitychange', resume)
    return () => {
      for (const [name, handler] of Object.entries(events)) window.removeEventListener(name, handler)
      document.removeEventListener('visibilitychange', resume)
    }
  }, [])
  if (suspended || props.live === null) return <main className={styles.content}>
    <p role="status">连接或焦点已变化，恢复后请重新查询原记录。</p>
  </main>
  const key = JSON.stringify([props.repo, props.revision, props.batch, props.csrfToken,
    props.live?.map(e => [e.id, e.system_account, e.status, e.schedulable, e.connection_generation])])
  return props.batch ? <DevelopmentBatch key={key} {...props} numbers={props.batch} />
    : <ParallelTasks key={key} {...props} open={task =>
      <WorktreeBinding {...props} number={task.number} selected={task} />} />
}

function SingleTicket(props: Trial) {
  const { repo, revision, csrfToken, revalidate } = props
  const [overview, setOverview] = useState(false)
  const [input, setInput] = useState(props.index ? String(props.index.number) : '')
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
          current.number !== number || !complete(current, props.publicRead) ||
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

  if (overview && props.binding) return <Supervision {...props} close={() => setOverview(false)} />
  const candidate = ticket?.candidate && !ticket.reasons.length && !ticket.dependencies.length &&
    ready(ticket)
  const canConfirm = candidate || (props.publicRead && verifiedCandidate(ticket))
  const blocked = ticket && <div role="status">暂不能确认。{ticket.reasons.map(key => Object.hasOwn(reasons, key) ? reasons[key] : '信息待核对').join('。')}</div>
  return <main className={styles.content}>
    <div className={styles.eyebrow}><GitBranch aria-hidden />github.com/{repo}</div>
    <h1 ref={heading} tabIndex={-1}>{confirming ? '确认票据' : '选择 GitHub 票据'}</h1>
    <p>{props.publicRead ? '公开仓库 · 匿名只读。不会领取票据。可换号查看同仓其他票据。' :
      props.sandbox ? '隔离替身 · 票据仅展示读取时的状态。领取需另行确认，不会写入真实 GitHub 或启动实现。' :
      '仅查看当前仓库的内容。不会领取票据或向会话发送指令。'}</p>
    {props.binding && <Button disabled={busy} onClick={() => { reset(''); setOverview(true) }}>查看并行开发</Button>}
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
        {ticket.dependencies.map(item => <div key={item.number} className={css.delivery}>
          <div>#{item.number} · {item.state === 'open' ? '开放' : '已关闭'}</div>
          {item.delivery && <>
            <strong>合入已核实 · PR #{item.delivery.pull}</strong>
            <div>合入提交 <code>{item.delivery.merge}</code></div>
            <div>核对的 main <code>{item.delivery.main}</code></div>
          </>}
        </div>)}
        {!ticket.dependencies.length && '无依赖'}
      </section>
      {props.publicRead && !canConfirm && blocked}
      <section><h2>父规格 #{ticket.parent.number} · {ticket.parent.title}</h2>
        <div className={css.text}>{ticket.parent.constraints}</div>
      </section>
      {confirming
        ? <Button onClick={() => reset(input)}>重新选票</Button>
        : canConfirm
          ? <Button variant="primary" onClick={() => void read(ticket)}>进入确认页</Button>
          : !props.publicRead && blocked}
    </article>}
    {(props.binding || props.development || props.creation) && !busy && <WorktreeBinding key={JSON.stringify([repo, revision, input, confirming, props.development, props.patch])}
      {...props} number={/^[1-9]\d*$/.test(input) ? Number(input) : 0}
      digest={confirming ? ticket?.ticket_digest : undefined} />}
  </main>
}

type Action = 'inspect_release' | 'release_worktree' | 'run_patch' | 'inspect' | 'confirm' | 'lookup' | 'inspect_claim' | 'claim'

const retention = {
  unmanaged: '未核实本次创建成功，保留目录和原有资产',
  ready: '本票已关闭，合入树、主干 CI 与证据归档已核实，工作树空闲',
  removed: '已移除本次工作树，保留本地分支、远端分支和共享数据',
  unknown: '回收结果待核对，请按原票号查询，勿重发',
  unavailable: '保留现场。创建归属、目录身份或进程占用无法核实',
  changed: '保留现场。工作树有改动、未知文件或 Git 登记异常',
  busy: '保留现场。仍有进程占用此工作树',
  delivery: '保留现场。尚未合入，或合入版本、本票关闭状态与主干 CI 未全部核实',
  evidence: '保留现场。尚未核实本次验收与证据归档',
}

interface Release {
  status: keyof typeof retention
  bytes?: number
  operation?: string
  confirmation?: string
  pull?: number
  head?: string
  tree?: string
  sha?: string
}

export interface Binding {
  release?: Release
  observed?: { directory: boolean; metadata: boolean; branch: boolean }
  source?: { branch: string; directory: string }
  creation?: 'created' | 'conflict' | 'unknown' | 'partial'
  patches?: Patches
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
  attempt_id?: string
  development_v1?: { codex_version: string; files: string[] }
  bound_request?: string
  check_recipe?: string
  candidate_commit_v1?: boolean
  candidate_push_v1?: boolean
  draft_pr?: boolean
  handoff?: boolean
  handoff_request?: string
  needs_review?: boolean
  can_claim?: boolean
  actor?: string
  comment?: string
  claim_request?: string
  effect?: keyof typeof effects
  verified?: boolean
  comment_id?: string
  reports?: boolean
}

const effects = {
  Assign: '添加负责人', AddProgress: '添加 in-progress', RemoveReady: '移除 ready-for-agent', Comment: '追加领取评论',
}

function matchesConnection(live: Trial['live'], id: string, account: string, generation: number | null) {
  return live?.some(env => env.id === id && env.status === 'online' && env.schedulable &&
    env.system_account === account && env.connection_generation === generation)
}

function sessionMode(view: Binding) {
  if (view.needs_review) return '待核对，不能继续'
  if (!view.task_id) return '未授权，尚未启动'
  if (!view.patches || view.patches.revision === 1) return '已核准范围，尚未启动'
  return view.patches.phase === 'Confirmed' ? '受限工作树写入 · 本轮已结束' : '受限工作树写入 · 等待本次审批'
}

function WorktreeBinding({ selected, release, creation, index, number, repo, revision, digest, csrfToken, revalidate, sandbox, development, patch, live }: Trial & {
  number: number
  selected?: TaskCard
  digest?: string
}) {
  const [view, setView] = useState<Binding>()
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [original, setOriginal] = useState(index?.number === number ? index.original : '')
  const [submitted, setSubmitted] = useState('')
  const [commit, setCommit] = useState(0)
  const [push, setPush] = useState(0)
  const [claimRequest, setClaimRequest] = useState('')
  const [checked, setChecked] = useState<boolean[]>([])
  const approved = checked.filter(Boolean).length === 3
  const pending = useRef<AbortController | null>(null)
  const result = useRef<HTMLDivElement>(null)
  const observed = useRef<LiveEnvironment[]>([])
  useLayoutEffect(() => {
    if (!development) return
    if (pending.current) {
      // A late response cannot bridge a disconnect, even if the same generation reappears.
      observed.current = observed.current.filter(env => matchesConnection(live, env.id, env.system_account, env.connection_generation))
    }
    if (!view || view.needs_review || matchesConnection(live, view.environment_id, view.system_account, view.generation)) return
    if (view.task_id) setView({ ...view, needs_review: true })
    else {
      setView(undefined)
      setError('专用连接已变化，请重新核对新开发会话。')
    }
  }, [development, live, view])
  useLayoutEffect(() => {
    if (selected) void run('lookup')
    return () => {
      pending.current?.abort()
      pending.current = null
    }
  }, [selected])
  useLayoutEffect(() => { if (view || error) result.current?.focus() }, [view, error])

  async function run(action: Action, answer?: Patches['receipts'][number]['answer']) {
    const patching = action === 'run_patch'
    if (patching && (!development || !patch || !view?.patches || view.needs_review || view.patches.phase !== 'Waiting' ||
        (answer ? view.patches.pending !== answer.patch : view.patches.revision !== 1))) return
    if (pending.current || !Number.isSafeInteger(number) || number < 1) return
    const releasing = action === 'inspect_release' || action === 'release_worktree'
    const removing = action === 'release_worktree'
    if (releasing && (!release || !creation || (removing && view?.release?.status !== 'ready'))) return
    const confirming = action === 'confirm' || action === 'claim'
    const claiming = action === 'inspect_claim' || action === 'claim'
    if (action === 'claim' && (!approved || !view?.actor || !view?.comment)) return
    const operation = releasing ? action : creation ? { inspect: 'inspect_creation', confirm: 'create_worktree',
      lookup: 'lookup_creation', run_patch: '', inspect_claim: '', claim: '' }[action] : development ? { inspect: 'inspect_development', confirm: 'authorize_development',
      lookup: 'lookup_development', run_patch: 'run_patch', inspect_claim: '', claim: '' }[action] : action
    const request = removing ? view?.request_id : development && (action === 'lookup' || patching) ? original :
      confirming && view?.confirmation ? view.request_id : newRequestId()
    if (!operation || !request) return
    if (development) observed.current = live?.filter(env => env.status === 'online' && env.schedulable) ?? []
    if (action === 'claim') setClaimRequest(request)
    setChecked([])
    if (action === 'confirm') setSubmitted(request)
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(patching ? 110_000 : action === 'claim' ? 65_000 : 25_000)])
    setBusy(true)
    setError('')
    setView(undefined)
    try {
      if (selected && !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      const response = await fetch('/api/github/binding', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, revision, number, request_id: request, action: operation,
          development_v1: development && confirming ? view?.development_v1 : undefined,
          patch: patching ? { task_id: view?.task_id, attempt_id: view?.attempt_id, revision: view?.patches?.revision, answer } : undefined,
          ticket_digest: releasing || action === 'lookup' || patching ? undefined : digest,
          confirmation: removing ? view?.release?.confirmation : confirming ? view?.confirmation : undefined,
          approvals: action === 'claim' ? {
            actor: view?.actor, add: 'in-progress', remove: 'ready-for-agent', comment: view?.comment,
          } : undefined }),
      })
      if (claiming && response.status === 409 && (await response.json()).error === 'claim_comment_limit') {
        if (!await revalidate(signal)) throw new Error()
        signal.throwIfAborted()
        setError('已有 99 条评论。追加领取评论后无法完整核对，本次未写入。')
        return
      }
      if (!response.ok) throw new Error()
      const data = await response.json() as Binding
      signal.throwIfAborted()
      if (data.number !== number || data.repo !== repo || data.revision !== revision ||
          data.request_id !== request || !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (![data.session_id, data.environment_id, data.instance_id, data.system_account,
        data.directory, data.branch].every(text) || !Number.isSafeInteger(data.generation) || data.generation < 1 ||
        !/^[a-f0-9]{40}([a-f0-9]{24})?$/.test(data.base)) throw new Error()
      if (selected && (['task_id', 'attempt_id', 'bound_request', 'environment_id', 'system_account', 'instance_id',
        'directory', 'branch', 'session_id', 'generation', 'base'] as const).some(key => data[key] !== selected[key])) throw new Error()
      if (releasing) {
        const r = data.release
        if (!r || !Object.hasOwn(retention, r.status) || !text(data.task_id) || !text(data.attempt_id) ||
            !text(data.bound_request) || data.confirmation || (r.status === 'ready') !== text(r.confirmation) ||
            (r.bytes != null && (!Number.isSafeInteger(r.bytes) || r.bytes < 0)) ||
            (r.status === 'ready' && (removing || r.bytes == null || !Number.isSafeInteger(r.pull) ||
              ![r.head, r.sha, r.tree].every(v => v && /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(v)))) ||
            (removing && (data.task_id !== view?.task_id || data.attempt_id !== view?.attempt_id ||
              data.bound_request !== view?.bound_request || data.directory !== view?.directory ||
              data.session_id !== view?.session_id || data.branch !== view?.branch || r.operation !== request ||
              r.sha !== view.release?.sha || r.head !== view.release?.head || r.tree !== view.release?.tree))) throw new Error()
        setView(data)
        return
      }
      if (action === 'inspect' ? !text(data.confirmation) || data.task_id :
        !text(data.task_id) || !text(data.bound_request) || typeof data.needs_review !== 'boolean' ||
        (action === 'inspect_claim' ? !text(data.confirmation) || !text(data.actor) || !text(data.comment) :
          !!data.confirmation) || (action === 'confirm' && data.bound_request !== request)) throw new Error()
      if (creation && data.observed && (data.creation !== 'partial' ||
          ![data.observed.directory, data.observed.metadata, data.observed.branch].every(v => typeof v === 'boolean'))) throw new Error()
      if (creation && (!text(data.source?.directory) || !text(data.source?.branch) ||
          (action !== 'inspect' && (!text(data.attempt_id) || !data.creation ||
            !['created', 'conflict', 'partial', 'unknown'].includes(data.creation) ||
            data.needs_review !== (data.creation !== 'created'))) ||
          (confirming && (!view || data.session_id !== view.session_id || data.base !== view.base ||
            data.branch !== view.branch || data.directory !== view.directory || data.generation !== view.generation ||
            data.environment_id !== view.environment_id || data.system_account !== view.system_account ||
            data.instance_id !== view.instance_id || data.source?.directory !== view.source?.directory ||
            data.source?.branch !== view.source?.branch)))) throw new Error()
      const scope = data.development_v1
      if (development) {
        if (!scope || scope.codex_version !== '0.179.0' || !strings(scope.files) ||
            !scope.files.length || scope.files.length > 16 || !/^dev_[a-f0-9]{32}$/.test(data.session_id) ||
            (action !== 'inspect' && (!text(data.attempt_id) || data.bound_request !== request)) ||
            (data.patches && (!patch || action === 'inspect' || !validPatches(data.patches, scope.files, !!data.needs_review))) ||
            (patching && (!data.patches || view?.task_id !== data.task_id || view?.attempt_id !== data.attempt_id)) ||
            ((confirming || patching) && (!view || data.session_id !== view.session_id || data.base !== view.base ||
              data.branch !== view.branch || data.directory !== view.directory || data.generation !== view.generation ||
              data.environment_id !== view.environment_id || data.system_account !== view.system_account ||
              data.instance_id !== view.instance_id ||
              JSON.stringify(scope) !== JSON.stringify(view.development_v1)))) throw new Error()
      } else if (scope) throw new Error()
      if (claiming && (!view || view.task_id !== data.task_id || view.bound_request !== data.bound_request ||
          view.session_id !== data.session_id || view.base !== data.base || view.branch !== data.branch ||
          view.directory !== data.directory || view.generation !== data.generation ||
          view.environment_id !== data.environment_id || view.system_account !== data.system_account ||
          view.instance_id !== data.instance_id || (action === 'claim' && (data.claim_request !== request ||
            data.actor !== view.actor || data.comment !== view.comment)))) throw new Error()
      if (data.claim_request && (!data.effect || !Object.hasOwn(effects, data.effect) ||
          !text(data.actor) || !text(data.comment) || typeof data.verified !== 'boolean' ||
          (!data.needs_review && (!data.verified || data.effect !== 'Comment' || !text(data.comment_id))))) throw new Error()
      if (development) {
        if (!matchesConnection(observed.current, data.environment_id, data.system_account, data.generation)) {
          if (action === 'inspect') throw new Error()
          data.needs_review = true
        }
        setOriginal(request)
      }
      setView(data)
    } catch {
      if (!controller.signal.aborted) setError(releasing ? '回收条件或结果待核对，请查询原票号。' : creation ? action === 'inspect'
        ? '未能核对基线或目标。请检查连接、项目登记、工作树和分支是否可用。'
        : '创建结果待核对。请按原票号核对请求，不要重复创建。' : development ? action === 'inspect'
        ? '未能核对新会话。请检查专用连接、工作树、工具版本和文件清单。'
        : '开发授权待核对。请按原请求号查询，不要重复提交。' : claiming ? '领取待核对。请查询绑定，核对原请求号，不要重复领取。' : action === 'inspect'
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
    <h2>{view?.release ? '工作树回收' : creation ? '任务工作树' : development ? '新开发会话' : '专用工作树'}</h2>
    {development && <p className={styles.note}>{view?.needs_review
      ? '以下为授权记录。请按原请求号核对现场，不要重发。'
      : view?.patches && view.patches.revision > 1
      ? 'Codex 使用只读沙箱。只允许就清单内的文件申请修改，每次补丁都需本人确认。'
      : '核准申请范围不会启动工具会话或写入文件，每次补丁仍需本人确认。'}</p>}
    {creation && !view?.release && <p className={styles.note}>确认后会在隔离项目内创建一个分支和关联工作树，共享 Git 元数据。不会领取票据、启动工具或清理已有目录。</p>}
    {!creation && !development && digest && <p className={styles.note}>{sandbox ? '绑定只保留工作树和分支，领取需另行确认。' :
      '仅保留已有工作树和分支，不修改文件，也不领取票据。'}</p>}
    {!development && !view?.release && submitted && <p>本次{creation ? '创建' : '绑定'}请求 {submitted}</p>}
    {claimRequest && <p>本次领取请求 {claimRequest}</p>}
    <div ref={result} tabIndex={-1}>
      {busy && <p role="status">正在核对…</p>}
      {error && <p className={styles.error} role="alert">{error}</p>}
      {claimRequest && view?.claim_request && claimRequest !== view.claim_request &&
        <p role="alert">已记录另一笔领取请求，请核对请求号。</p>}
      {view && <>
        <p className={styles.notice} role="status">{view.release ? retention[view.release.status] : creation
          ? !view.task_id ? '请核对基线、新分支和工作树'
            : view.creation === 'created' ? '已创建并独占绑定'
            : view.creation === 'conflict' ? '基线或目标冲突，未创建，保留原记录'
            : view.creation === 'partial' ? '可能只完成了一部分，保留现场待核对，请勿重试'
            : '创建结果待核对，保留占用，请勿重试'
          : development
          ? !view.task_id ? '请核对新会话和申请范围' : view.needs_review ? '保留原授权记录和占用，现场待核对'
            : view.patches && view.patches.revision > 1 ? '开发会话 · 逐次确认文件补丁' : '已核准申请范围，尚未批准任何补丁'
          : view.handoff_request ? '请保留现场，按原号查询交接记录。'
          : view.claim_request
          ? view.needs_review ? '领取待核对，保留占用' : '已在隔离替身领取，未派发实现'
          : view.task_id
          ? view.needs_review ? '保留占用，现场待核对' : '已独占绑定'
          : '请核对以下目标和基线'}</p>
        <dl>
          {view.task_id && <><dt>开发任务</dt><dd>{view.task_id}</dd><dt>{creation ? '创建请求' : development ? '授权请求' : '绑定请求'}</dt><dd>{view.bound_request}</dd></>}
          {view.attempt_id && <><dt>尝试</dt><dd>{view.attempt_id}</dd></>}
          {view.development_v1 && <>
            {view.confirmation && <><dt>授权请求</dt><dd>{view.request_id}</dd></>}
            <dt>工具版本</dt><dd>Codex {view.development_v1.codex_version}</dd>
            <dt>可申请修改</dt><dd>{view.development_v1.files.map(file => <div key={file}>{file}</div>)}</dd>
          </>}
          <dt>票据</dt><dd>{repo} #{number}</dd>
          <dt>根会话</dt><dd>{view.session_id}</dd>
          {development ? <>
            <dt>运行环境</dt><dd>{view.environment_id} · 第 {view.generation} 代</dd>
            <dt>系统账号</dt><dd>{view.system_account}</dd>
            <dt>专用实例</dt><dd>{view.instance_id}</dd>
            <dt>实例模式</dt><dd>{view.needs_review ? '待核对' : view.patches ? 'Codex 只读沙箱 · 逐次审批' : '未确认补丁能力'}</dd>
            <dt>会话模式</dt><dd>{sessionMode(view)}</dd>
          </> : <><dt>环境与实例</dt><dd>{view.environment_id} · {view.system_account} · {view.instance_id} · 第 {view.generation} 代</dd></>}
          {creation && view.observed && <><dt>现场核对</dt><dd>
            {view.observed.directory ? '目录存在' : '未见目录'}，{view.observed.metadata ? '元数据目录存在' : '未见元数据目录'}，{view.observed.branch ? '新分支指向基线' : '未见指向基线的新分支'}
          </dd></>}
          {creation && view.source && <><dt>来源目录</dt><dd>{view.source.directory}</dd>
            <dt>来源分支</dt><dd>{view.source.branch}</dd></>}
          <dt>工作树</dt><dd>{view.directory}</dd>
          <dt>分支</dt><dd>{view.branch}</dd>
          <dt>基线</dt><dd>{view.base}</dd>
          {view.release && <>
            <dt>{view.release.operation ? '回收前文件' : '工作树文件'}</dt><dd>{view.release.bytes == null ? '大小未知' : view.release.bytes + ' 字节'}</dd>
            {view.release.operation && <><dt>回收请求</dt><dd>{view.release.operation}</dd></>}
            {view.release.pull && <>
              <dt>本票交付</dt><dd>PR #{view.release.pull}</dd>
              <dt>候选提交</dt><dd>{view.release.head}</dd>
              <dt>合入提交</dt><dd>{view.release.sha}</dd>
              <dt>代码树</dt><dd>{view.release.tree}</dd>
            </>}
          </>}
          {view.claim_request && view.effect && <>
            <dt>领取请求</dt><dd>{view.claim_request}</dd>
            <dt>{view.verified ? '负责人' : '计划负责人'}</dt><dd>@{view.actor}</dd>
            {view.verified && <><dt>领取时的状态标签</dt><dd>{view.effect === 'Assign' ? 'ready-for-agent' :
              view.effect === 'AddProgress' ? 'ready-for-agent · in-progress' : 'in-progress'}</dd></>}
            <dt>最近一项</dt><dd>{effects[view.effect]} · {view.verified ? '回读一致' : '未核实'}</dd>
            <dt>{view.comment_id ? '领取评论' : '计划评论'}</dt><dd>{view.comment_id && `#${view.comment_id} · `}{view.comment}</dd>
          </>}
        </dl>
        {view.release?.status === 'ready' && <p>确认将永久移除以上目录和本次专属 Git 登记。保留所有分支及共享数据。</p>}
        {view.development_v1 && view.patches && <DevelopmentPatch key={view.needs_review ? 'history' : 'live'}
          scope={view.development_v1} run={view.patches} review={!!view.needs_review}
          submit={answer => void run('run_patch', answer)} />}
        {!creation && !development && view.task_id && view.bound_request && !view.needs_review && !view.confirmation &&
          <CandidateDiff key={`push-${commit}`} binding={view} csrfToken={csrfToken} revalidate={revalidate} />}
        {view.confirmation && view.actor && <fieldset className={css.approvals}>
          <legend>逐项确认领取 · 仅隔离替身</legend>
          {[`添加负责人 @${view.actor}`, '添加 in-progress，移除 ready-for-agent', `追加评论 ${view.comment}`].map((label, i) =>
            <label key={label}><input type="checkbox" checked={!!checked[i]} onChange={() => {
              const next = [...checked]
              next[i] = !next[i]
              setChecked(next)
            }} /> {label}</label>)}
        </fieldset>}
      </>}
    </div>
    {development && !view?.confirmation && <Input label="开发授权请求号" placeholder="查询时填写原请求号" value={original}
      disabled={busy} autoComplete="off" onChange={event => {
        setOriginal(event.target.value)
        setView(undefined)
        setError('')
      }} />}
    <div className={css.actions}>
      {release && view?.release?.status === 'ready' &&
        <Button variant="primary" disabled={busy} onClick={() => void run('release_worktree')}>确认移除此工作树</Button>}
      {release && !view?.confirmation &&
        <Button disabled={busy || !number || !Number.isSafeInteger(number)} onClick={() => void run('inspect_release')}>核对回收条件</Button>}
      {digest && !submitted && !view && <Button disabled={busy} onClick={() => void run('inspect')}>{creation ? '预览任务工作树' : development ? '核对新开发会话' : '核对工作树'}</Button>}
      {view?.can_claim && !view.confirmation && !view.claim_request && !claimRequest && digest &&
        <Button disabled={busy} onClick={() => void run('inspect_claim')}>核对领取内容</Button>}
      {view?.confirmation && view.actor &&
        <Button variant="primary" disabled={busy || !approved} onClick={() => void run('claim')}>确认领取</Button>}
      {view?.confirmation && !view.actor && <Button variant="primary" disabled={busy} onClick={() => void run('confirm')}>{creation ? '确认创建分支和工作树' : development ? '确认新会话和申请范围' : '确认基线并独占绑定'}</Button>}
      {(!development || !view?.confirmation) && <Button disabled={busy || !number || !Number.isSafeInteger(number) ||
        (development && !/^[a-zA-Z0-9_-]{16,128}$/.test(original))} onClick={() => void run('lookup')}>
        {creation ? '核对创建结果' : development ? '查询开发授权' : '查询绑定'}</Button>}
    </div>
    {sandbox && view?.handoff && view.task_id && view.claim_request && !view.confirmation &&
      <TicketHandoff key={view.task_id} binding={view} csrfToken={csrfToken} revalidate={revalidate}
        pause={id => setView(current => current && { ...current, handoff_request: id, needs_review: true })} />}
    {view?.task_id && !view.handoff_request && !view.confirmation && view.candidate_commit_v1 && <CandidateCommit
      binding={view} csrfToken={csrfToken} revalidate={revalidate} onSubmit={() => {
        setCommit(n => n + 1)
        setView(current => current?.can_claim ? { ...current, can_claim: false } : current)
      }} />}
    <ResourceScope key={view?.handoff_request ?? view?.bound_request} connected={!!view && !!matchesConnection(live, view.environment_id, view.system_account, view.generation)}>
      {view?.task_id && !view.handoff_request && !view.confirmation && view.candidate_push_v1 && <CandidatePush
        key={`push-${commit}`} binding={view} csrfToken={csrfToken} revalidate={revalidate} onSubmit={() => setPush(n => n + 1)} />}
      {sandbox && view?.draft_pr && !view.handoff_request && view.task_id && view.claim_request && !view.confirmation && <CandidateDraft
        key={`draft-${commit}-${push}`} binding={view} csrfToken={csrfToken} revalidate={revalidate} />}
      {view?.can_claim && view.check_recipe === 'just_check_v1' &&
        <p className={styles.note}>如需在替身领取，请先领取。先运行检查后，本次绑定只能做本地核对。</p>}
      {view?.task_id && view.bound_request && !view.confirmation && view.check_recipe === 'just_check_v1' &&
        <ProjectChecks implementation={view} key={`checks-${commit}-${push}`} bound={view.bound_request} repo={repo} revision={revision} task={view.task_id} number={number}
          onCheck={() => setView(current => current?.can_claim ? { ...current, can_claim: false } : current)}
          review={!!view.needs_review} csrfToken={csrfToken} revalidate={revalidate} />}
    </ResourceScope>
    {sandbox && view?.reports && !view.handoff_request && view.task_id && view.actor && view.claim_request && !view.confirmation &&
      <ReportIssue repo={repo} revision={revision} number={number} task={view.task_id} actor={view.actor}
        claim={view.claim_request} review={!!view.needs_review} csrfToken={csrfToken} revalidate={revalidate} />}
  </section>
}
