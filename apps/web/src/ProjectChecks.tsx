import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import { ProofPublication } from './ProofPublication'
import type { Implementation } from './ReviewDelivery'
import { ReviewRequest } from './ReviewRequest'
import { ProofDraft } from './ProofDraft'
import { ResourceQueue, useResourceStatus } from './ResourceQueue'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

type Version = { head: string; tree: string; manifest: string }
type Result = 'not_run' | 'changed' | 'incomplete' | 'finished' | 'unknown'
interface Report {
  result: Result
  started_ms: number | null
  elapsed_ms: number | null
  exit_code: number | null
  summary: {
    first_failure: string | null
    incomplete: boolean
    suites: { unit: string; passed: number; failed: number; ignored: number }[]
  }
}
type SavedReview = { operation: string; round: number; check: string }
type Entry = Version & { request_id: string; phase: string; report: Report | null; cancelled?: boolean }
interface Props {
  implementation: Implementation
  bound: string
  repo: string
  number: number
  task: string
  revision: string
  review: boolean
  onCheck: () => void
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}
type Action = 'inspect' | 'confirm' | 'history' | 'cancel'
type Preview = { request_id: string; version: Version; confirmation: string }

function validVersion(value: Version) {
  return /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(value?.head) &&
    /^[a-f0-9]{40}([a-f0-9]{24})?$/.test(value.tree) && value.head.length === value.tree.length &&
    /^[a-f0-9]{64}$/.test(value.manifest)
}

function validEntry(entry: Entry) {
  if (!validVersion(entry) || typeof entry.request_id !== 'string' || !entry.request_id ||
      !['Sent', 'Unknown', 'Waiting', 'Confirmed'].includes(entry.phase)) return false
  const r = entry.report
  if (r === null) return entry.phase === 'Sent' || entry.phase === 'Unknown'
  const count = (n: number) => Number.isSafeInteger(n) && n >= 0
  return ['not_run', 'changed', 'incomplete', 'finished', 'unknown'].includes(r.result) &&
    [r.started_ms, r.elapsed_ms, r.exit_code].every(n => n === null || count(n)) &&
    (r.result !== 'finished' || (r.started_ms !== null && r.elapsed_ms !== null && r.exit_code !== null)) &&
    (r.summary.first_failure === null || typeof r.summary.first_failure === 'string') &&
    typeof r.summary.incomplete === 'boolean' && Array.isArray(r.summary.suites) &&
    r.summary.suites.every(s => typeof s.unit === 'string' && [s.passed, s.failed, s.ignored].every(count))
}

function VersionDetails({ value }: { value: Version }) {
  return <dl>
    <dt>提交</dt><dd>{value.head}</dd>
    <dt>代码树</dt><dd>{value.tree}</dd>
    <dt>清单摘要</dt><dd>{value.manifest}</dd>
  </dl>
}

function outcome(entry: Entry) {
  const report = entry.report
  if (entry.phase === 'Sent') return '未完成'
  if (report?.result === 'changed') return '工作树变化，结果待核对'
  if (report?.result === 'incomplete') return '检查未完成，待核对'
  if (report?.result === 'unknown' && report.exit_code !== null) return '无法复核工作树，结果未知，待核对'
  if (entry.phase === 'Unknown' || !report) return '结果未知，待核对'
  if (entry.cancelled === true && report.result === 'not_run') return '检查已取消，未派发'
  if (report.result === 'not_run') return '未执行，请重新核对候选和配方'
  if (report.result === 'finished' && report.exit_code !== null) {
    return report.exit_code === 0 ? '检查命令正常退出' : '检查失败'
  }
  return '结果未知，待核对'
}

function Receipt({ entry, first }: { entry: Entry; first: boolean }) {
  const report = entry.report
  return <article className={styles.panel}>
    <strong>{outcome(entry)}</strong>
    {first && <p className={styles.error}>首次失败 · {report?.summary.first_failure ?? '未识别失败步骤'}</p>}
    <div>请求 {entry.request_id}</div>
    {report && report.result !== 'not_run' && <>
      <div>{report.started_ms !== null && new Date(report.started_ms).toLocaleString('zh-CN') + ' · '}
        退出码 {report.exit_code ?? '未知'} · 耗时 {report.elapsed_ms === null ? '未知' : report.elapsed_ms + ' ms'}</div>
      {report.summary.suites.map(s => <div key={s.unit}>{s.unit} · {s.passed} 通过 · {s.failed} 失败 · {s.ignored} 忽略</div>)}
      {report.summary.incomplete && <div>输出有缺漏或检查步骤失败，请核对。</div>}
      {!first && report.summary.first_failure && <div>失败步骤 · {report.summary.first_failure}</div>}
    </>}
    <VersionDetails value={entry} />
  </article>
}

export function ProjectChecks({ implementation, bound, task, number, repo, revision, review, onCheck, csrfToken, revalidate }: Props) {
  const [resource, setResource] = useResourceStatus()
  const [history, setHistory] = useState<Entry[]>()
  const [proofs, setProofs] = useState<{ current?: string; publish: boolean; review: boolean; available: boolean }>()
  const [previous, setPrevious] = useState<SavedReview[]>([])
  const [saved, setSaved] = useState(0)
  const [preview, setPreview] = useState<Preview>()
  const [canRun, setCanRun] = useState(!review)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [submitted, setSubmitted] = useState('')
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function send(action: Action) {
    if (pending.current || (action === 'confirm' && !preview)) return
    const request = action === 'cancel' ? resource?.latest?.request_id :
      action === 'confirm' && preview ? preview.request_id : newRequestId()
    if (!request) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
    if (action === 'cancel') setSubmitted(request)
    if (action === 'confirm') {
      onCheck()
      setSubmitted(request)
    }
    setPreview(undefined)
    setBusy(true)
    setError('')
    try {
      const response = await fetch('/api/github/check', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ task_id: task, number, repo, revision, action, request_id: request,
          confirmation: action === 'confirm' ? preview?.confirmation : undefined }),
      })
      if (!response.ok) throw new Error()
      const data = await response.json()
      if (data.repo !== repo || data.revision !== revision || data.task_id !== task || data.number !== number ||
          data.request_id !== request || data.recipe !== 'just_check_v1' || !Array.isArray(data.history) ||
          !data.history.every(validEntry) || !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      if (action === 'inspect') {
        if (!data.can_run || !validVersion(data.version) || !data.confirmation) throw new Error()
        setPreview(data)
      }
      if (data.history.length) onCheck()
      setCanRun(data.can_run === true)
      setProofs(data.proof_drafts === true ? { current: data.proof_check, publish: data.proof_publication === true,
        review: data.review_v1 === true, available: data.review_available === true } : undefined)
      setPrevious(Array.isArray(data.review_history) ? data.review_history : [])
      setHistory(data.history)
      setResource(data.resource, action, data.cancellation, request)
    } catch {
      if (!controller.signal.aborted) {
        setResource(undefined, action)
        setError(action === 'cancel' ? '取消结果待核对。请查询检查记录，不要重发。' :
          '检查待核对。请查询原请求，确认连接、配方与工作树状态。')
        if (action === 'confirm') setCanRun(false)
      }
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  const latest = history?.at(-1)
  // After a push the latest check can still belong to an archived review.
  const archived = previous.flatMap(round => {
    const check = history?.find(item => item.request_id === round.check)
    return check ? [{ round, check }] : []
  })
  const latestArchived = archived.some(({ check }) => check.head === latest?.head)
  const first = history?.find(item => (item.report?.exit_code ?? 0) > 0)
  return <section className={css.binding}>
    <h2>候选检查 · just check v1</h2>
    <p className={styles.note}>只检查当前已提交的干净版本。计数来自测试输出，供核对。不会推送或发布。</p>
    {preview && <><VersionDetails value={preview.version} />
      <p>确认后按设备排队，在独立的离线环境运行以上版本的完整检查。</p></>}
    <div role="status">
      {busy && '正在核对…'}
      {submitted && <p>本次检查请求 {submitted}</p>}
      {history?.length === 0 && '暂无检查记录'}
      {first && first !== history?.at(-1) && <p className={styles.error}>
        首次失败 · {first.head.slice(0, 12)} · {first.report?.summary.first_failure ?? '未识别失败步骤'}
      </p>}
    </div>
    {error && <p className={styles.error} role="alert">{error}</p>}
    {!error && !busy && <ResourceQueue value={resource} onCancel={latest?.phase === 'Sent' &&
      latest.request_id === resource?.latest?.request_id ? () => void send('cancel') : undefined} />}
    <div className={css.actions}>
      {canRun && (preview
        ? <Button variant="primary" disabled={busy} onClick={() => void send('confirm')}>确认运行 just check</Button>
        : <Button disabled={busy} onClick={() => void send('inspect')}>核对候选版本</Button>)}
      <Button disabled={busy} onClick={() => void send('history')}>查询检查记录</Button>
    </div>
    {proofs && !busy && !preview && !error && history && latest && <ProofDraft
      repo={repo} revision={revision} task={task} bound={bound} number={number}
      onSaved={() => setSaved(n => n + 1)} csrfToken={csrfToken} revalidate={revalidate} history={history.filter(e => e.report?.result === 'finished')}
      current={canRun && proofs.current === latest.request_id && latest.report?.result === 'finished' ? latest : undefined} />}
    {proofs?.publish && !busy && !preview && !error && latest && <ProofPublication key={`publication-${saved}`}
      repo={repo} revision={revision} task={task} bound={bound} number={number} check={latest}
      canPublish={canRun && latest.report?.result === 'finished'} csrfToken={csrfToken} revalidate={revalidate} />}
    {proofs?.review && !busy && !preview && !error && latest && !latestArchived && <ReviewRequest implementation={implementation} key={`review-${saved}`}
      repo={repo} revision={revision} task={task} bound={bound} number={number} check={latest}
      canReview={canRun && proofs.available && latest.report?.result === 'finished' && latest.report.exit_code === 0}
      csrfToken={csrfToken} revalidate={revalidate} />}
    {proofs?.review && !busy && !preview && !error && latest && archived.map(({ round, check }) =>
      <ReviewRequest key={round.operation} archived={{ operation: round.operation, round: round.round, current: latest.request_id }}
        implementation={implementation} repo={repo} revision={revision} task={task} bound={bound}
        number={number} check={check} canReview={false} csrfToken={csrfToken} revalidate={revalidate} />)}
    {history?.slice().reverse().map(entry => <Receipt key={entry.request_id} entry={entry} first={entry === first} />)}
  </section>
}
