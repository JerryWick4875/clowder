import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Draft = { head: string; tree: string; title: string; body: string }
type Preview = { original: string; confirmation: string; draft: Draft }
type Created = { number: number; url: string }

export function CandidateDraft({ binding, csrfToken, revalidate }: {
  binding: Binding
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}) {
  const [preview, setPreview] = useState<Preview>()
  const [original, setOriginal] = useState('')
  const [created, setCreated] = useState<Created>()
  const [empty, setEmpty] = useState(false)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const result = useRef<HTMLDivElement>(null)
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  useLayoutEffect(() => {
    if (preview || created || error || empty) result.current?.focus()
  }, [preview, created, error, empty])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    if (pending.current || (action === 'confirm' && !preview)) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
    const confirm = action === 'confirm' ? preview : undefined
    const request = confirm?.original ?? newRequestId()
    const { repo, number, task_id, revision, bound_request, claim_request } = binding
    if (confirm) setOriginal(request)
    setBusy(true)
    setError('')
    setEmpty(false)
    setPreview(undefined)
    setCreated(undefined)
    try {
      const response = await fetch('/api/github/draft', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, number, task_id, revision, action, request_id: request,
          draft: { bound_request, claim_request, original: action === 'history' && original ? original : undefined },
          confirmation: confirm?.confirmation }),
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
      if (!data.original || typeof data.original !== 'string' || (expected && data.original !== expected)) throw new Error()
      if (action === 'inspect') {
        const d = data.draft
        if (!data.confirmation || !d?.title || !d.body || d.head === binding.base ||
          ![d.head, d.tree].every(s => /^[a-f0-9]{40}$/.test(s))) throw new Error()
        setPreview(data)
      } else {
        setOriginal(data.original)
        const pr = data.created
        if (!Number.isSafeInteger(pr?.number) || pr.number <= 0 || pr.url !== `https://github.com/${repo}/pull/${pr.number}`) throw new Error()
        setCreated(pr)
      }
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect'
        ? '无法核对目标。请检查领取、推送、主干和既有 PR，或查询草稿 PR。'
        : '草稿 PR 待核对。请查询原请求，不要重复创建。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.binding} aria-label="草稿 PR">
    <h2>草稿 PR</h2>
    <p className={styles.note}>仅在隔离替身创建，不上传附件、不转 Ready、不合并。</p>
    {preview && <div tabIndex={-1} ref={result}>
      <dl>
        <dt>仓库</dt><dd>{binding.repo} #{binding.number} · 发布人 {binding.actor}</dd>
        <dt>独占分支</dt><dd>{binding.branch}</dd>
        <dt>主干 main</dt><dd>{binding.base}</dd>
        <dt>候选提交</dt><dd>{preview.draft.head}</dd>
        <dt>候选树</dt><dd>{preview.draft.tree}</dd>
      </dl>
      <h3>{preview.draft.title}</h3>
      <div className={css.text}>{preview.draft.body}</div>
    </div>}
    <div className={css.actions}>
      {!original && !binding.needs_review && (preview
        ? <Button variant="primary" disabled={busy} onClick={() => void send('confirm')}>确认创建草稿 PR</Button>
        : <Button disabled={busy} onClick={() => void send('inspect')}>核对草稿 PR</Button>)}
      <Button disabled={busy} onClick={() => void send('history')}>查询草稿 PR</Button>
    </div>
    {original && <p>本次草稿请求 {original}</p>}
    <div role="status" tabIndex={-1} ref={preview ? undefined : result}>
      {busy && '正在核对…'}
      {empty && '本次尝试还没有草稿 PR 记录。'}
      {created && <><strong>隔离 PR #{created.number} · 创建时为草稿</strong><p>{created.url}</p></>}
      {error && <p role="alert" className={styles.error}>{error}</p>}
    </div>
  </section>
}
