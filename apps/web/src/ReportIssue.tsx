import { useLayoutEffect, useRef, useState } from 'react'
import { Button, Input } from '@clowder/ui'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

interface Props {
  repo: string
  revision: string
  number: number
  task: string
  actor: string
  claim: string
  review: boolean
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}

interface Result {
  request_id: string
  repo: string
  revision: string
  number: number
  task_id: string
  claim_request: string
  actor: string
  issue: { title: string; labels: string[]; body: string }
  confirmation?: string
  original?: string
  created?: number
  empty?: boolean
}

const labels = { title: '标题', steps: '复现步骤', actual: '实际结果', expected: '期望结果', impact: '影响' } as const
const fields = Object.keys(labels) as (keyof typeof labels)[]

export function ReportIssue({ repo, revision, number, task, actor, claim, review, csrfToken, revalidate }: Props) {
  const [draft, setDraft] = useState({ kind: 'bug', title: '', steps: '', actual: '', expected: '', impact: '' })
  const [editing, setEditing] = useState(false)
  const [result, setResult] = useState<Result>()
  const [approved, setApproved] = useState(false)
  const [original, setOriginal] = useState('')
  const [empty, setEmpty] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const pending = useRef<AbortController | null>(null)
  const output = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])
  useLayoutEffect(() => { if (result || error) output.current?.focus() }, [result, error])

  async function run(action: 'inspect' | 'create' | 'lookup') {
    if (pending.current || (review && action !== 'lookup')) return
    const { confirmation, ...approval } = result ?? {}
    if (action === 'create' && (!confirmation || !approved)) return
    const request = action === 'create' ? result!.request_id : newRequestId()
    const operation = action === 'inspect' ? { action, draft } : action === 'create'
      ? { action, confirmation, approval } : { action, original: original || undefined }
    const controller = new AbortController()
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(35_000)])
    pending.current = controller
    if (action === 'create') setOriginal(request)
    setBusy(true)
    setApproved(false)
    setError('')
    setEmpty(false)
    setResult(undefined)
    try {
      const response = await fetch('/api/github/binding', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, revision, number, request_id: request, action: 'report',
          report: { task_id: task, claim_request: claim, operation } }),
      })
      if (response.status === 400 && action === 'inspect') {
        signal.throwIfAborted()
        setError('请用简短的中文、英文和数字描述，去掉路径、账号、凭据和日志。')
        return
      }
      if (!response.ok) throw new Error()
      const data = await response.json() as Result
      signal.throwIfAborted()
      if (data.request_id !== request || data.repo !== repo || data.revision !== revision ||
        data.number !== number || data.task_id !== task || data.claim_request !== claim || data.actor !== actor ||
        !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'lookup' && !original && data.empty === true) {
        setEmpty(true)
        return
      }
      const issue = data.issue
      if (!issue?.title?.trim() || !issue.body?.trim() || !Array.isArray(issue.labels) || issue.labels.length !== 2 ||
        !['type:spec', 'type:bug'].includes(issue.labels[0] ?? '') || issue.labels[1] !== 'needs-triage' ||
        (action === 'inspect' ? !data.confirmation || data.original || data.created :
          data.confirmation || !data.original || (action === 'lookup' && original && original !== data.original) ||
          (action === 'create' && (data.original !== request || JSON.stringify(issue) !== JSON.stringify(result?.issue))) ||
          (data.created !== undefined && (!Number.isSafeInteger(data.created) || data.created < 1 || data.created === number)))) throw new Error()
      setResult(data)
      setEditing(false)
      if (data.original) setOriginal(data.original)
    } catch {
      if (!controller.signal.aborted) setError(action === 'inspect' ? '无法核对，请检查领取状态和登录身份。' :
        '登记待核对。请按原请求号查询，或清空号码查看最近一次记录。不要重复创建。')
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  function edit() {
    setResult(undefined)
    setError('')
    setEmpty(false)
    setOriginal('')
    setApproved(false)
    setEditing(true)
  }

  return <section className={css.approvals} aria-label="范围外问题">
    <h2>范围外问题 · 仅隔离替身</h2>
    {editing && <fieldset className={css.approvals} disabled={busy}>
      <legend>只填写脱敏摘要，不附带日志、文件或对话</legend>
      <label>类型　<select value={draft.kind} onChange={event => setDraft({ ...draft, kind: event.target.value })}>
        <option value="bug">缺陷</option><option value="question">未决事项</option>
      </select></label>
      {fields.map(key => <Input key={key} label={labels[key]} value={draft[key]} autoComplete="off"
        maxLength={key === 'title' ? 60 : 160} onChange={event => setDraft({ ...draft, [key]: event.target.value })} />)}
      <Button disabled={fields.some(key => !draft[key].trim())} onClick={() => void run('inspect')}>核对登记内容</Button>
    </fieldset>}
    <div ref={output} tabIndex={-1}>
      {busy && <p role="status">正在核对登记…</p>}
      {empty && <p role="status">暂无登记记录</p>}
      {error && <p role="alert" className={styles.error}>{error}</p>}
      {result && <div className={css.approvals}>
        <strong>{result.issue.title}</strong>
        <div>@{actor} · 来源 {repo}#{number} · {result.issue.labels.join(' · ')}</div>
        {result.confirmation ? <>
          <div className={css.text}>{result.issue.body}</div>
          <label><input type="checkbox" checked={approved} onChange={() => setApproved(!approved)} />
            已核对发布人、来源、标签和脱敏内容。同意在 {repo} 单独创建一张问题，不改本票。</label>
          <Button variant="primary" disabled={!approved} onClick={() => void run('create')}>确认创建</Button>
          <Button onClick={edit}>返回修改</Button>
        </> : <p role="status">{result.created
          ? <>已核实模拟登记。<a href={`https://github.com/${repo}/issues/${result.created}`} rel="noreferrer"
            target="_blank">{repo}#{result.created}</a>（模拟链接）</>
          : '登记待核对。请查询原请求，不要重复创建。'}</p>}
      </div>}
    </div>
    {!editing && !result?.confirmation && <>
      {!review && (!original || result?.created) && !error &&
        <Button disabled={busy} onClick={edit}>登记范围外问题</Button>}
      <Input label="登记请求号（留空查最近一次）" autoComplete="off" value={original} disabled={busy}
        onChange={event => { setOriginal(event.target.value); setResult(undefined) }} />
      <Button disabled={busy} onClick={() => void run('lookup')}>查询登记结果</Button>
    </>}
  </section>
}
