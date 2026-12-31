import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import type { Trial } from './TicketPreview'
import { ResourceQueue, type ResourceStatus } from './ResourceQueue'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import { Badge, Button } from '@clowder/ui'
import css from './TicketPreview.module.css'

export const stages = {
  running: '运行中', queued: '排队', rework: '返修', unknown: '待核对',
  action: '待本人动作', review: '等待评审', done: '已结束',
}
export type Stage = keyof typeof stages

export function TaskSummary({ items }: { items: Stage[] }) {
  return <div className={css.actions} aria-label="任务汇总">
    {(['running', 'queued', 'rework', 'unknown', 'action'] as const).map(key => {
      const count = items.filter(stage => stage === key || (key === 'action' && ['unknown', 'rework'].includes(stage))).length
      return <Badge key={key} tone={count && key === 'action' ? 'warning' : 'neutral'}>{stages[key]} {count}</Badge>
    })}
  </div>
}

const steps = { claim: '领取', implement: '实现', check: '检查', commit: '提交', push: '推送', deliver: '交付', review: '独立审核' }
const effects = {
  publication: '证据发布', report: '范围外问题登记', release: '工作树释放', verdict: '评审结论写入', delivery: '送回审核发现',
  ready: '转 Ready', acceptance: '本票回写', squash: '压缩合并', spec: '父规格回写',
}
type Version = { head: string; tree: string }
type Receipt = Version & { request: string } & (
  { kind: 'check' } | { kind: 'review'; round: number; check: string; interrupted?: boolean } | { kind: 'draft'; pull: number | null }
)
export type TaskCard = Version & {
  number: number; task_id: string; attempt_id: string; bound_request: string; request: string
  session_id: string; environment_id: string; system_account: string; instance_id: string
  directory: string; generation: number; branch: string; base: string
  pending?: { step: keyof typeof effects; request: string }[]
  stage: Stage; step: keyof typeof steps; versions: Receipt[]; resource?: ResourceStatus
}

const text = (s: unknown) => typeof s === 'string' && !!s.trim()
const oid = (s: string) => typeof s === 'string' && /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(s)
const positive = (n: number) => Number.isSafeInteger(n) && n > 0
function valid(task: TaskCard) {
  return positive(task.number) && positive(task.generation) && Object.hasOwn(stages, task.stage) &&
    Object.hasOwn(steps, task.step) && [task.task_id, task.attempt_id, task.bound_request, task.request, task.branch,
      task.session_id, task.environment_id, task.system_account, task.instance_id, task.directory].every(text) &&
    [task.head, task.tree, task.base].every(oid) && Array.isArray(task.versions) &&
    (task.pending === undefined || (task.stage === 'unknown' && Array.isArray(task.pending) &&
      task.pending.every(item => Object.hasOwn(effects, item.step) && text(item.request) && item.request !== task.request))) &&
    task.versions.every(v => text(v.request) && oid(v.head) && oid(v.tree) &&
      (v.kind === 'check' || v.kind === 'draft' && (v.pull === null || positive(v.pull)) ||
        v.kind === 'review' && positive(v.round) && (v.interrupted === undefined ||
          typeof v.interrupted === 'boolean') && task.versions.some(c =>
          c.kind === 'check' && c.request === v.check && c.head === v.head && c.tree === v.tree)))
}

function VersionRow({ item }: { item: Receipt }) {
  const label = item.kind === 'check' ? '检查' : item.kind === 'review' ? '第 ' + item.round + ' 轮评审'
    : item.pull ? 'PR #' + item.pull + ' 创建时' : 'PR 创建待核对'
  return <>
    <dt>{label} · {item.request}</dt>
    <dd>{item.head}<br />树 {item.tree}
      {item.kind === 'review' && <div>对应检查 {item.check}</div>}
      {item.kind === 'review' && item.interrupted && <div>审核已中止，没有可用结论</div>}
    </dd>
  </>
}

export function ParallelTasks({ repo, revision, csrfToken, live, revalidate, close, open }: Trial & {
  close?: () => void; open: (task: TaskCard) => ReactNode
}) {
  const [rows, setRows] = useState<TaskCard[] | null>()
  const [selected, setSelected] = useState<TaskCard>()
  const [refresh, setRefresh] = useState(0)
  const previous = useRef<string | undefined>(undefined)
  const focus = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    if (selected) return
    const controller = new AbortController()
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(45_000)])
    async function read() {
      try {
        if (!await revalidate(signal)) throw new Error()
        signal.throwIfAborted()
        const request = newRequestId()
        const response = await fetch('/api/github/binding', {
          method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
          headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
          body: JSON.stringify({ repo, revision, action: 'oversight', request_id: request }),
        })
        const data = response.ok ? await response.json() : null
        if (data?.request_id !== request || data.repo !== repo || data.revision !== revision ||
            !Array.isArray(data.tasks) || !data.tasks.every(valid) || !await revalidate(signal)) throw new Error()
        signal.throwIfAborted()
        setRows(data.tasks)
      } catch {
        if (!controller.signal.aborted) setRows(null)
      }
    }
    setRows(undefined)
    void read()
    return () => controller.abort()
  }, [repo, revision, csrfToken, revalidate, selected, refresh])
  useLayoutEffect(() => { if (rows) focus.current?.focus() }, [rows])
  const items = rows?.map(task => {
    const connected = live?.some(e => e.id === task.environment_id && e.status === 'online' &&
      e.system_account === task.system_account && e.connection_generation === task.generation)
    return connected ? task : { ...task, stage: 'unknown' as const }
  })
  return <main className={styles.content}>
    <div className={styles.eyebrow}>github.com/{repo}</div>
    <h1>并行开发</h1>
    {selected ? <>
      <Button onClick={() => setSelected(undefined)}>返回任务 #{selected.number}</Button>
      {open(selected)}
    </> : <section className={css.binding} aria-label="并行开发">
      <div className={css.actions}>
        <Button disabled={rows === undefined} onClick={() => setRefresh(n => n + 1)}>刷新并行开发</Button>
        <Button onClick={close}>返回选票</Button>
      </div>
      {rows === undefined && <p role="status">正在核对开发任务…</p>}
      {rows === null && <p role="alert">开发任务待核对，请重新查询。</p>}
      {items?.length === 0 && <p role="status">暂无已绑定的开发票</p>}
      {items && items.length > 0 && <>
        <TaskSummary items={items.map(task => task.stage)} />
        <p className={styles.note}>查询时的记录。待核对项请本人查原请求，勿重复操作。</p>
      </>}
      {items?.map(task => <article key={task.task_id} className={styles.panel} tabIndex={-1}
        ref={previous.current === task.task_id ? focus : undefined}>
        <div className={css.actions}><strong>#{task.number} · {task.branch}</strong>
          <Badge tone={task.stage === 'unknown' ? 'warning' : 'neutral'}>{stages[task.stage]}</Badge>
        </div>
        {task.pending?.map(item => <div key={item.request}>{effects[item.step]}待核对 · {item.request}</div>)}
        <span>{task.stage === 'action' || task.step === 'claim' || task.step === 'implement' ? '主任务记录' : steps[task.step]} · {task.request}</span>
        <ResourceQueue value={task.resource} />
        <details className={css.versions}>
          <summary>版本与原请求</summary>
          <dl><dt>绑定记录</dt><dd>{task.head}<br />树 {task.tree}</dd></dl>
          {task.versions.length ? task.versions.map(v => <dl key={v.request}><VersionRow item={v} /></dl>)
            : <p>暂无检查、评审或 PR 版本记录</p>}
        </details>
        <Button onClick={() => { previous.current = task.task_id; setRows(undefined); setSelected(task) }}>打开 #{task.number} 的原入口</Button>
      </article>)}
    </section>}
  </main>
}
