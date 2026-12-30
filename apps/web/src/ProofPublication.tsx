import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { Screenshot } from './ProofDraft'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Props = {
  repo: string
  number: number
  task: string
  revision: string
  bound: string
  check: { request_id: string; head: string; tree: string }
  canPublish: boolean
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}
const labels = { baseline: '变更前或入口截图', candidate: '变更后截图' }
const issues = { missing: '缺失', mismatch: '摘要不一致', unverified: '无法核实' }
type FileInfo = { role: keyof typeof labels; sha256: string }
type Command = {
  operation: string; check_request: string; proof_request: string; task_id: string; actor: string
  pull: { number: number; url: string }
  target: { repo: string; number: number; branch: string; head: string; tree: string }
  files: FileInfo[]; body: string
}
type View = {
  command: Command
  confirmation?: string
  uploaded?: number
  attachment_issues?: Partial<Record<keyof typeof labels, keyof typeof issues>>
  receipt?: { url: string; attachments: (FileInfo & { url: string })[] }
}

export function ProofPublication({ repo, number, task, revision, bound, check, canPublish, csrfToken, revalidate }: Props) {
  const [view, setView] = useState<View>()
  const [original, setOriginal] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [approved, setApproved] = useState(false)
  const [images, setImages] = useState<Record<string, string | undefined>>({})
  const pending = useRef<AbortController | null>(null)
  const result = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (view || error) result.current?.focus() }, [view, error])
  const cmd = view?.command
  const complete = cmd?.files.every(file => images[file.role])

  async function send(action: 'inspect' | 'confirm' | 'history') {
    const confirm = action === 'confirm'
    if (pending.current || (confirm && (!approved || !complete || !view?.confirmation))) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
    const request = confirm ? cmd!.operation : newRequestId()
    const previous = action === 'history' ? original || undefined : undefined
    if (confirm) setOriginal(request)
    setError('')
    setView(undefined)
    setApproved(false)
    setImages({})
    setBusy(true)
    try {
      const response = await fetch('/api/github/publication', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, number, task_id: task, revision, request_id: request, action,
          confirmation: confirm ? view?.confirmation : undefined,
          publication: { bound_request: bound, check_request: check.request_id, original: previous,
            images: confirm ? cmd!.files.map(file => images[file.role]!.split(',')[1]) : undefined } }),
      })
      if (response.status === 409 && (confirm || previous)) {
        // A conflict can also follow a timeout after dispatch. Keep the original operation.
        signal.throwIfAborted()
        setError('发布待核对。结果不明时请按原号查询，不要补发。若预览已过期且确认没有写入，' +
          '点「查询检查记录」重新核对候选和报告，再点「核对发布内容」生成新预览。')
        return
      }
      if (!response.ok) throw new Error()
      const data = await response.json()
      if (data.repo !== repo || data.number !== number || data.revision !== revision || data.task_id !== task ||
        data.bound_request !== bound || data.request_id !== request || !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'history' && data.empty === true && !previous) {
        setError('本次尝试还没有发布记录。')
        return
      }
      const c: Command = data.command
      if (!c?.operation || (action === 'history' ? previous && previous !== c.operation : request !== c.operation) ||
        c.task_id !== task || c.check_request !== check.request_id || c.target.repo !== repo || c.target.number !== number ||
        c.target.head !== check.head || c.target.tree !== check.tree || !Number.isSafeInteger(c.pull.number) ||
        c.pull.url !== `https://github.com/${repo}/pull/${c.pull.number}` || (action === 'inspect') !== !!data.confirmation ||
        (confirm && JSON.stringify(c) !== JSON.stringify(cmd)) ||
        (data.receipt && (data.receipt.attachments.length !== c.files.length ||
          !data.receipt.url.startsWith(c.pull.url + '#issuecomment-') ||
          c.files.some((f, i) => data.receipt.attachments[i].role !== f.role || data.receipt.attachments[i].sha256 !== f.sha256)))) {
        throw new Error()
      }
      if (action === 'history') setOriginal(c.operation)
      setView(data)
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect'
        ? '请核对唯一草稿 PR、当前版本和已保存的完整报告。已有发布请求请查原记录。'
        : '发布待核对。请核对版本、报告与截图，按原号查询，不要重复发布。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.approvals + ' ' + css.proof} aria-label="发布验收证据">
    <h2>发布验收证据</h2>
    <p className={styles.note}>仅在隔离替身追加评论，PR 保持草稿。地址仅供核对。</p>
    <div className={css.actions}>
      {canPublish && !original && !view && <Button disabled={busy} onClick={() => void send('inspect')}>核对发布内容</Button>}
      <Button disabled={busy} onClick={() => void send('history')}>查询发布记录</Button>
    </div>
    <div ref={result} tabIndex={-1}>
      {busy && <p role="status">正在核对候选、草稿和证据…</p>}
      {original && <p>发布请求 {original}</p>}
      {error && <p role="alert" className={styles.error}>{error}</p>}
      {cmd && <>
        <strong>{cmd.pull.url} · 发布人 {cmd.actor}</strong>
        <div>{cmd.target.branch} · 提交 {cmd.target.head}</div>
        <div>代码树 {cmd.target.tree}</div>
        <div>检查 {cmd.check_request} · 保存 {cmd.proof_request}</div>
        {view.confirmation ? <>
          <div className={css.text}>{cmd.body}</div>
          {cmd.files.map(f => <div className={css.approvals} key={f.role}>
            <small>SHA-256 {f.sha256}</small>
            <Screenshot label={labels[f.role]} expected={f.sha256} onChange={(_, src) => {
              setApproved(false)
              setImages(old => ({ ...old, [f.role]: src }))
            }} />
            {!images[f.role] && <span>缺少与保存摘要一致的{labels[f.role]}</span>}
          </div>)}
          <label><input type="checkbox" disabled={!complete} checked={approved} onChange={e => setApproved(e.target.checked)} />
            已核对目标、报告和 {cmd.files.length} 份脱敏附件及元数据</label>
          <Button variant="primary" disabled={!complete || !approved} onClick={() => void send('confirm')}>确认发布验收证据</Button>
        </> : view.receipt ? <div role="status">
          <strong>已回读隔离评论及 {view.receipt.attachments.length} 份附件 · PR 仍为草稿</strong>
          <div>{view.receipt.url}</div>
          {view.receipt.attachments.map(file => <p key={file.role}>{labels[file.role]} · {file.url}</p>)}
        </div> : <div role="status">
          <strong>评论待核对 · PR 状态待核对</strong>
          {view.uploaded !== undefined && view.uploaded < cmd.files.length &&
            <div>附件回执 {view.uploaded} / {cmd.files.length}。尚缺{cmd.files.slice(view.uploaded).map(f => labels[f.role]).join('、')}回执。</div>}
          {cmd.files.map(({ role }) => {
            const issue = view.attachment_issues?.[role]
            return issue && <div key={role}>{labels[role]} · {issues[issue]}</div>
          })}
          请查询原记录，不要补发。
        </div>}
      </>}
    </div>
  </section>
}
