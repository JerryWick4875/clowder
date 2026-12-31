import { useState } from 'react'
import { Button } from '@clowder/ui'
import css from './TicketPreview.module.css'

const effects = { comment: '追加证据评论', check: '勾选父 AC', close: '关闭父规格' } as const

export type Spec = {
  number: number
  status: 'available' | 'blocked' | 'preview' | 'partial' | 'unknown' | 'complete'
  operation?: string
  comment?: string
  steps: { action: keyof typeof effects; operation: string; confirmed: boolean }[]
  rows?: { criterion: string; id: string }[]
  children?: {
    number: number; state: string; ac?: number; title: string
    replacements?: number[]; note?: string
    delivery?: {
      sha: string; tree: string; pull: string; report: string; acceptance: string
      rows: { criterion: string; actual: string; evidence: string }[]
    }
  }[]
}

export function SpecAcceptance({ value, repo, actor, send }: {
  value: Spec
  repo: string
  actor?: string
  send: (action: 'inspect' | 'confirm') => void
}) {
  const [checked, setChecked] = useState<string[]>([])
  const [approved, setApproved] = useState(false)
  const { number, status, steps, rows, children, comment } = value
  return <section aria-label="父规格验收" className={css.approvals + ' ' + css.ready}>
    <h3>隔离替身 · {repo} · 父规格 #{number}</h3>
    {steps.map(s => <div key={s.operation}>{effects[s.action]} · {s.confirmed ? (status === 'unknown' ? '曾核实' : '已核实') : '待核对'} · {s.operation}</div>)}
    {status === 'unknown' && <p role="status">父规格验收待核对。请查询审核请求，不要补发。</p>}
    {status === 'partial' && <p role="status">已保留完成的步骤。请重新核对并确认剩余操作。</p>}
    {status === 'complete' && <strong role="status">父规格已验收并关闭。</strong>}
    {rows?.map(({ criterion, id }) => <label key={criterion}>
      {status === 'preview' && <input type="checkbox" checked={checked.includes(id)} onChange={e =>
        setChecked(e.target.checked ? [...checked, id] : checked.filter(c => c !== id))} />}
      {criterion.slice(6)}{status === 'complete' && ' · PASS'}
    </label>)}
    {children?.map(child => <div key={child.number} className={css.approvals}>
      <strong>#{child.number} · {child.title} · {child.state === 'closed' ? '已关闭' : '仍开放'} · {child.ac
        ? '父 AC' + String(child.ac).padStart(2, '0') : '对应项待核对'}</strong>
      {child.delivery ? <>
        <div>合入 {child.delivery.sha} · 主干检查通过</div>
        <div>代码树 {child.delivery.tree}</div>
        <div><a target="_blank" rel="noreferrer" href={child.delivery.pull}>PR</a> · <a target="_blank" rel="noreferrer"
          href={child.delivery.acceptance}>验收评论</a> · <a target="_blank" rel="noreferrer" href={child.delivery.report}>验收报告</a></div>
        {child.delivery.rows.map(row => <div key={row.criterion}>{row.criterion.slice(6)} · PASS<br />
          实际 · {row.actual}<br />证据 · {row.evidence}</div>)}
      </> : child.note ? <a target="_blank" rel="noreferrer" href={child.note}>
        已拆分 · 替代票 {child.replacements?.map(n => '#' + n).join('、')}</a> : <div>交付或验收证据待核对</div>}
    </div>)}
    {status === 'blocked' && <p role="status">父 AC、原生子项或交付证据未全部核实，不能关闭。</p>}
    {status === 'preview' && rows && <>
      <pre>{comment}</pre>
      <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
        我已逐项核实父 AC 和全部子票，同意以 @{actor} 对 #{number} {Object.values(effects).slice(steps.length).join('、')}。子票保持不变。</label>
      <Button variant="primary" disabled={!approved || !rows.length || checked.length !== rows.length}
        onClick={() => send('confirm')}>确认验收并关闭父规格</Button>
    </>}
    {['available', 'partial', 'blocked'].includes(status) && <Button onClick={() => send('inspect')}>核对父规格</Button>}
  </section>
}
