import { useLayoutEffect, useRef, useState } from 'react'
import { Button, Input } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Result = {
  original: string
  comment: string
  confirmation?: string
  verified?: boolean
  labels?: string[]
  assignees?: string[]
  comment_id?: number
}

const fields = { done: '已完成', left: '剩余项', blockers: '阻塞与踩坑' }

export function TicketHandoff({ binding, csrfToken, revalidate, pause }: {
  binding: Binding
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
  pause: (id: string) => void
}) {
  const [form, setForm] = useState({ done: '', left: '', blockers: '' })
  const [view, setView] = useState<Result>()
  const [checked, setChecked] = useState<boolean[]>([])
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [empty, setEmpty] = useState(false)
  const pending = useRef<AbortController | null>(null)
  const result = useRef<HTMLDivElement>(null)
  const original = binding.handoff_request
  const approved = checked.filter(Boolean).length === 3
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (error || view || empty) result.current?.focus() }, [view, error, empty])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    const confirm = action === 'confirm' ? view : undefined
    if (pending.current || (action === 'confirm' && (!confirm?.confirmation || !approved))) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
    const { repo, number, task_id, revision, bound_request, claim_request, actor } = binding
    const request = confirm?.original ?? newRequestId()
    if (confirm) pause(request)
    setBusy(true)
    setChecked([])
    setError('')
    setEmpty(false)
    setView(undefined)
    try {
      const response = await fetch('/api/github/handoff', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ action, repo, number, task_id, revision, request_id: request,
          confirmation: confirm?.confirmation, handoff: { bound_request, claim_request,
            ...(action === 'history' ? { original } : form),
            approved: confirm && { comment: confirm.comment, unassign: actor, remove: 'in-progress', add: 'ready-for-agent' } } }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      const keys = ['repo', 'number', 'task_id', 'revision', 'bound_request', 'claim_request', 'actor', 'base', 'branch'] as const
      if (data.request_id !== request || keys.some(k => data[k] !== binding[k]) || !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'history' && !original && data.empty === true) {
        setEmpty(true)
        return
      }
      const expected = action === 'history' ? original : request
      if (!data.original || typeof data.original !== 'string' || (expected && data.original !== expected) ||
          !/^[a-f0-9]{40}$/.test(data.head) || data.head === binding.base ||
          typeof data.comment !== 'string' || !data.comment.startsWith(`branch: ${binding.branch}\nhead: ${data.head}\n`) ||
          (confirm && data.comment !== confirm.comment)) throw new Error()
      if (action === 'inspect') {
        if (!data.confirmation || typeof data.confirmation !== 'string') throw new Error()
      } else {
        for (const field of [data.labels, data.assignees]) {
          if (field != null && (!Array.isArray(field) || !field.every(s => typeof s === 'string'))) throw new Error()
        }
        if (data.confirmation || typeof data.verified !== 'boolean' || (data.verified &&
          (!Number.isSafeInteger(data.comment_id) || data.comment_id < 1 || data.assignees?.length !== 0 ||
           !data.labels?.includes('ready-for-agent') || data.labels.includes('in-progress')))) throw new Error()
        pause(data.original)
      }
      setView(data)
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect'
        ? '无法预览交接。请核对领取、问题登记、已推送的提交、工作树、评论余量和摘要格式。'
        : '交接待核对。请先点「查询绑定」，按原号核对交接或待核实的问题登记。不要重新提交。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.binding} aria-label="暂停开发并交接">
    <h2>暂停开发并交接</h2>
    <p className={styles.note}>仅限隔离替身。保留工作树和历史，不自动创建 WIP 或派发任务。</p>
    {!original && !binding.needs_review && !view && <>
      <p>请填写脱敏摘要，每项限 160 字。只用中文、英文字母、数字、空格或中文标点。</p>
      {(Object.keys(fields) as (keyof typeof fields)[]).map(key =>
        <Input label={fields[key]} key={key} disabled={busy} maxLength={160} autoComplete="off" value={form[key]}
          onChange={e => setForm({ ...form, [key]: e.target.value })} />)}
    </>}
    {original && <p>交接请求 {original}</p>}
    <div role="status" tabIndex={-1} ref={result}>
      {busy && '正在核对…'}
      {error && <p role="alert" className={styles.error}>{error}</p>}
      {empty && '本次尝试还没有交接记录。'}
      {view && <>
        <strong>{binding.repo} #{binding.number} · @{binding.actor}</strong>
        <div className={css.text}>{view.comment}</div>
        {!view.confirmation && <>
          <strong>{view.verified ? '交接已核实，下一位处理者仍须人工核对领取历史。' : '交接待核对，请勿重复提交。'}</strong>
          <dl>
            <dt>远端标签</dt><dd>{view.labels ? view.labels.join(' · ') || '无' : '待核对'}</dd>
            <dt>远端负责人</dt><dd>{view.assignees ? view.assignees.join(' · ') || '无' : '待核对'}</dd>
            <dt>交接评论</dt><dd>{view.comment_id ? `#${view.comment_id}` : '待核对'}</dd>
          </dl>
        </>}
      </>}
    </div>
    {view?.confirmation && <fieldset className={css.approvals}>
      <legend>逐项确认本次交接</legend>
      {['发布以上六行交接评论', `清空负责人 @${binding.actor}`, '将 in-progress 换成 ready-for-agent'].map((label, i) =>
        <label key={label}><input type="checkbox" checked={!!checked[i]} onChange={() => {
          const next = [...checked]
          next[i] = !next[i]
          setChecked(next)
        }} /> {label}</label>)}
    </fieldset>}
    <div className={css.actions}>
      {!original && !binding.needs_review && (view?.confirmation ? <>
        <Button variant="primary" disabled={busy || !approved} onClick={() => void send('confirm')}>确认交接</Button>
        <Button onClick={() => setView(undefined)}>修改摘要</Button>
      </> : <Button disabled={busy || Object.values(form).some(s => !s.trim())} onClick={() => void send('inspect')}>预览交接</Button>)}
      <Button disabled={busy} onClick={() => void send('history')}>查询交接</Button>
    </div>
  </section>
}
