import { useLayoutEffect, useRef, useState } from 'react'
import { Badge, Button } from '@clowder/ui'
import { GitBranch } from 'lucide-react'
import { newRequestId } from './requestId'
import { stages, TaskSummary, type Stage } from './TaskSummary'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Trial = {
  repo: string
  revision: string
  csrfToken: string
  numbers: number[]
  revalidate: (signal: AbortSignal) => Promise<boolean>
}
const effects = { create: '创建工作树和分支', assign: '添加负责人', add: '添加标签', remove: '移除标签', comment: '追加领取评论' }
const keys = Object.keys(effects) as (keyof typeof effects)[]
type Preview = {
  confirmation: string; slots: number; base: string; environment: string; account: string; instance: string
  source: string; actor_id: string
  items: {
    number: number; title: string; issue_id: string; constraints: string; acceptance: string[]
    directory: string; session: string; files: string[]; dependencies: number[]
    actions: { number: number } & Record<keyof typeof effects, string>
  }[]
}
type Status = {
  id: string; used: number; slots: number
  control?: { revision: number; paused: boolean; enabled: boolean } | null
  items: { number: number; occupied: boolean; reason: string; stage: Stage; branch: string; request: string; revision: number; task: string; attempt: string }[]
}

const text = (s: unknown) => typeof s === 'string' && !!s.trim()
function matches(plan: Preview, selected: number[], slots: number) {
  return plan.slots === slots && [plan.confirmation, plan.base, plan.environment, plan.account, plan.instance, plan.source, plan.actor_id].every(text) &&
    Array.isArray(plan.items) && plan.items.length === selected.length && plan.items.every((item, i) =>
      item.number === selected[i] && item.actions.number === item.number && keys.every(key => text(item.actions[key])) &&
      item.actions.add === 'in-progress' && item.actions.remove === 'ready-for-agent' &&
      [item.title, item.issue_id, item.constraints, item.directory, item.session].every(text) &&
      [item.acceptance, item.files].every(list => Array.isArray(list) && list.length && list.every(text)) &&
      Array.isArray(item.dependencies) && item.dependencies.every(Number.isSafeInteger))
}

function valid(batch: Status, numbers: number[]) {
  const control = batch?.control
  return batch && text(batch.id) && (control == null || (Number.isSafeInteger(control.revision) &&
    control.revision >= 0 && typeof control.paused === 'boolean' && typeof control.enabled === 'boolean')) &&
    Array.isArray(batch.items) && batch.items.length > 0 && batch.items.every(item => numbers.includes(item.number) &&
      Object.hasOwn(stages, item.stage) && typeof item.occupied === 'boolean' &&
      [item.reason, item.branch, item.task, item.request, item.attempt].every(text)) &&
    new Set(batch.items.map(item => item.number)).size === batch.items.length &&
    Number.isSafeInteger(batch.slots) && batch.slots > 0 && batch.slots <= batch.items.length &&
    batch.used === batch.items.filter(item => item.occupied).length && batch.used <= batch.slots
}

export function DevelopmentBatch({ numbers, repo, revision, csrfToken, revalidate }: Trial) {
  const [selected, select] = useState<number[]>([])
  const [slots, setSlots] = useState(1)
  const [plan, setPlan] = useState<Preview>()
  const [status, setStatus] = useState<Status | null>()
  const [checks, setChecks] = useState<string[]>([])
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const id = useRef('')
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function send(action: 'inspect_batch' | 'start_batch' | 'batch_status' | 'pause_batch' | 'resume_batch') {
    if (pending.current) return
    const start = action === 'start_batch'
    const inspect = action === 'inspect_batch'
    const switching = action === 'pause_batch' || action === 'resume_batch'
    if (switching && !status?.control?.enabled) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(65_000)])
    setBusy(true)
    setChecks([])
    setPlan(undefined)
    setError('')
    if (!switching) setStatus(undefined)
    try {
      const request = start ? id.current : newRequestId()
      const details = switching && status?.control
        ? { approvals: { id: status.id, revision: status.control.revision } }
        : inspect ? { approvals: { numbers: selected, slots } } : start && plan
        ? { confirmation: plan.confirmation, approvals: { slots, actions: plan.items.map(item => item.actions) } } : {}
      const submit = async (payload: { request_id: string; action: string }) => {
        if (!await revalidate(signal)) throw new Error()
        signal.throwIfAborted()
        const response = await fetch('/api/github/binding', {
          method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
          headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
          body: JSON.stringify({ repo, revision, ...payload }),
        })
        if (!response.ok) throw new Error()
        const data = await response.json()
        if (data.request_id !== payload.request_id || data.repo !== repo || data.revision !== revision || !await revalidate(signal)) throw new Error()
        signal.throwIfAborted()
        return data
      }
      if (switching && status?.control) {
        const current = (await submit({ request_id: newRequestId(), action: 'batch_status' })).batch
        if (!valid(current, numbers) || current.id !== status.id) throw new Error()
        if (!current.control?.enabled || current.control.revision !== status.control.revision ||
            current.control.paused !== status.control.paused) {
          setStatus(current)
          setError('领取状态已变化。已重新读取，请核对后再操作。')
          return
        }
      }
      const data = await submit({ request_id: request, action, ...details })
      if (inspect) {
        if (!matches(data.batch, selected, slots)) throw new Error()
        id.current = request
        setPlan(data.batch)
      } else {
        const batch: Status | null = data.batch
        if (switching && batch?.id !== status?.id) throw new Error()
        if ((start && batch?.id !== request) || (batch !== null && !valid(batch, numbers))) throw new Error()
        setStatus(batch)
      }
    } catch {
      setStatus(undefined)
      setError(switching ? '切换结果待核对。请查询原批次，不要重复操作。'
        : inspect ? '无法核实所有候选。请检查前置项、领取状态、基线和连接，或查询已有批次。'
        : '结果待核对。请查询原批次，不要重复启动。')
    } finally {
      pending.current = null
      setBusy(false)
    }
  }

  const control = status?.control
  const query = <Button disabled={busy} onClick={() => void send('batch_status')}>查询批次</Button>
  return <main className={styles.content}>
    <div className={styles.eyebrow}><GitBranch aria-hidden />github.com/{repo}</div>
    <h1>开发批次</h1>
    <p>隔离试用 · 仅创建工作树并在替身领取。关闭页面后仍可补位，不启动实现或写入真实 GitHub。</p>
    {error && <p role="alert" className={styles.error}>{error}</p>}
    {busy && <p role="status">正在核对批次…</p>}
    {status === null && <p role="status">尚无批次。</p>}
    {!plan && !status && <section className={styles.panel}>
      <fieldset disabled={busy} className={css.approvals}>
        <legend>按票号顺序选择任务，最多 16 张</legend>
        <div className={css.actions}>{numbers.map(n => <label key={n}>
          <input type="checkbox" disabled={selected.length >= 16 && !selected.includes(n)} checked={selected.includes(n)} onChange={event => {
            const list = event.target.checked ? [...selected, n].sort((a, b) => a - b) : selected.filter(i => i !== n)
            select(list)
            setSlots(Math.min(slots, list.length || 1))
          }} />#{n}
        </label>)}</div>
        <label>开发名额 <select value={slots} onChange={event => setSlots(Number(event.target.value))}>
          {Array.from({ length: selected.length || 1 }, (_, i) => <option key={i}>{i + 1}</option>)}
        </select></label>
      </fieldset>
      <div className={css.actions}>
        <Button variant="primary" disabled={!selected.length || busy} onClick={() => void send('inspect_batch')}>核对批次</Button>
        {query}
      </div>
    </section>}
    {plan && <section className={css.binding}>
      <h2>确认 {plan.items.length} 张票 · {slots} 个开发名额</h2>
      <dl>
        <dt>环境</dt><dd>{plan.environment} · {plan.account} · {plan.instance}</dd>
        <dt>来源</dt><dd>{plan.source}</dd>
        <dt>基线</dt><dd>{plan.base}</dd>
        <dt>负责人 ID</dt><dd>{plan.actor_id}</dd>
      </dl>
      {plan.items.map(item => <article key={item.number} className={styles.panel}>
        <h2>#{item.number} · {item.title}</h2>
        <dl>
          <dt>票据 ID</dt><dd>{item.issue_id}</dd>
          <dt>根会话</dt><dd>{item.session}</dd>
          <dt>工作树</dt><dd>{item.directory}</dd>
          <dt>前置票</dt><dd>{item.dependencies.map(n => '#' + n).join('、') || '无'}</dd>
          <dt>文件</dt><dd>{item.files.join('、')}</dd>
        </dl>
        <details><summary>验收标准与父规格约束</summary><div className={css.text}>{item.acceptance.join('\n')}<br />{item.constraints}</div></details>
        <fieldset className={css.approvals}>
          <legend>逐项批准 #{item.number}</legend>
          {keys.map(key => {
            const name = item.number + '-' + key
            return <label key={key}><input type="checkbox" checked={checks.includes(name)} onChange={event =>
              setChecks(event.target.checked ? [...checks, name] : checks.filter(n => n !== name))} /> {effects[key]} · {item.actions[key]}</label>
          })}
        </fieldset>
      </article>)}
      <div>
        <Button onClick={() => setPlan(undefined)}>重新选择</Button>
        <Button variant="primary" disabled={checks.length !== keys.length * plan.items.length}
          onClick={() => void send('start_batch')}>确认启动批次</Button>
      </div>
    </section>}
    {status && <section className={css.binding}>
      <h2>开发名额已用 {status.used} / {status.slots}</h2>
      <TaskSummary items={status.items.map(item => item.stage)} />
      <div className={styles.note}>批次 {status.id} · 查询时的状态</div>
      {control && <div role="status">
        {control.paused ? '已暂停领取。' : '未暂停领取。'}
        {control.enabled ? '暂停只影响新票，已开始的任务会继续。恢复后只补空位。' : '当前仅可查询，不能更改领取状态。'}
      </div>}
      <div className={css.actions}>
        {control?.enabled && <Button disabled={busy} onClick={() => void send(control.paused ? 'resume_batch' : 'pause_batch')}>
          {control.paused ? '恢复领取' : '暂停领取'}
        </Button>}
        {query}
      </div>
      {status.items.map(item => <article key={item.number} className={styles.panel}>
        <div className={css.actions}><Badge tone={item.occupied ? 'accent' : 'neutral'}>#{item.number}</Badge><strong>{stages[item.stage]}</strong>{item.reason}</div>
        <details><summary>{item.branch} · 修订 {item.revision}</summary>
          <dl><dt>任务</dt><dd>{item.task}</dd><dt>尝试</dt><dd>{item.attempt}</dd><dt>请求</dt><dd>{item.request}</dd></dl>
        </details>
      </article>)}
    </section>}
  </main>
}
