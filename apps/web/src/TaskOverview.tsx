import { useLayoutEffect, useRef, useState } from 'react'
import { Badge, Button, IconButton } from '@clowder/ui'
import { RefreshCw } from 'lucide-react'
import type { ChatSession } from './Chat'
import type { TargetEnvironment } from './TargetSelection'
import { newRequestId } from './requestId'
import styles from './TaskOverview.module.css'

export type TaskTrial = {
  repo: string
  revision: string
  verify: (signal: AbortSignal) => Promise<boolean>
}

const steps = { claim: '领取', implement: '实现', check: '检查', commit: '提交', push: '推送', deliver: '交付' }
const phases = { waiting: '等待确认', queued: '等待设备名额', sent: '已派发', confirmed: '已确认', unknown: '待核对' }
const owners = { user: '本人', executor: '执行端', server: '中心服务' }

type Task = {
  session_id: string
  environment_id: string
  system_account: string
  instance_id: string
  directory: string
  generation: number
  number: number
  branch: string
  head: string
  tree: string
  step: keyof typeof steps
  phase: keyof typeof phases
  next: keyof typeof owners
  needs_review: boolean
}

function rootSession(task: Task, sessions: ChatSession[]) {
  if (!Number.isSafeInteger(task.number) || task.number <= 0 ||
      typeof task.branch !== 'string' || !task.branch.trim() ||
      !Number.isSafeInteger(task.generation) || task.generation < 1 ||
      ![task.head, task.tree].every(id => typeof id === 'string' && /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(id))) return
  return sessions.find(s => s.id === task.session_id && !s.bot_id &&
    s.environment_id === task.environment_id && s.instance_id === task.instance_id &&
    s.system_account === task.system_account && s.canonical_directory === task.directory)
}

export function TaskOverview({ trial: { repo, revision, verify }, csrfToken, sessions, environments, open }: {
  trial: TaskTrial
  csrfToken: string
  sessions: ChatSession[]
  environments: TargetEnvironment[]
  open: (root: ChatSession) => void
}) {
  const [state, setState] = useState<Task | 'empty' | 'checking' | 'failed'>('checking')
  const [refresh, setRefresh] = useState(0)
  const blurred = useRef(false)
  const availability = JSON.stringify(environments.map(e => [e.id, e.status, e.connection_generation]))
  useLayoutEffect(() => {
    let pending: AbortController | undefined
    function clear() {
      pending?.abort()
      setState('checking')
    }
    function suspend() {
      blurred.current = true
      clear()
    }
    async function read() {
      blurred.current = false
      clear()
      pending = new AbortController()
      const controller = pending
      const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
      try {
        if (!await verify(signal)) throw new Error()
        signal.throwIfAborted()
        const request = newRequestId()
        const response = await fetch('/api/github/binding', {
          method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
          headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
          body: JSON.stringify({ action: 'overview', repo, revision, request_id: request }),
        })
        const data = response.ok ? await response.json() : null
        if (!await verify(signal) || !data) throw new Error()
        signal.throwIfAborted()
        if (data.request_id !== request || data.repo !== repo || data.revision !== revision ||
            typeof data.task !== 'object') throw new Error()
        setState(data.task ?? 'empty')
      } catch {
        if (!controller.signal.aborted) setState('failed')
      }
    }
    if (!blurred.current) void read()
    window.addEventListener('blur', suspend)
    window.addEventListener('focus', read)
    return () => {
      pending?.abort()
      window.removeEventListener('blur', suspend)
      window.removeEventListener('focus', read)
    }
  }, [repo, revision, verify, csrfToken, refresh, availability])

  const task = typeof state === 'object' ? state : undefined
  const root = task && rootSession(task, sessions)
  const env = environments.find(e => e.id === task?.environment_id && e.system_account === task.system_account)
  const verified = task && task.needs_review === false && task.phase !== 'unknown' &&
    Object.hasOwn(steps, task.step) && Object.hasOwn(phases, task.phase) && Object.hasOwn(owners, task.next) &&
    env?.status === 'online' && env.connection_generation === task.generation
  return <section className={styles.panel} aria-label="开发任务">
    <header>
      <strong>开发任务</strong>
      <IconButton label="刷新开发任务" disabled={state === 'checking'} onClick={() => setRefresh(n => n + 1)}>
        <RefreshCw aria-hidden />
      </IconButton>
    </header>
    {state === 'checking' ? <small role="status">正在核对开发任务…</small>
      : state === 'empty' ? <small>暂无已绑定的开发票</small>
      : !task || !root || !env ? <small role="alert">开发任务待核对，请刷新。</small>
      : <>
        <strong>{repo} #{task.number}</strong>
        {verified ? <>
          <span><Badge tone="neutral">{steps[task.step]} · {phases[task.phase]}</Badge></span>
          <span>下一步 · {owners[task.next]}</span>
        </> : <span role="status">
          <Badge tone="warning">{Object.hasOwn(steps, task.step) && Object.hasOwn(phases, task.phase)
            ? steps[task.step] : '阶段未核实'} · 待核对</Badge><br />下一步 · 本人核对原记录
        </span>}
        <details>
          <summary>运行环境、工作树与版本</summary>
          <dl>
            <dt>运行环境</dt>
            <dd>{root.device_name} · {task.system_account} · {task.instance_id}</dd>
            <dt>工作树</dt>
            <dd>{task.directory}</dd>
            <dd>{task.branch}</dd>
            <dt>当前版本 · 服务端记录</dt>
            <dd><code>{task.head}</code></dd>
            <dt>Git 树</dt>
            <dd><code>{task.tree}</code></dd>
          </dl>
        </details>
        <Button onClick={() => open(root)}>返回原会话</Button>
      </>}
  </section>
}
