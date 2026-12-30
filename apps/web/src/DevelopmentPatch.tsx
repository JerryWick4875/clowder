import { useEffect, useState } from 'react'
import { Button, Checkbox } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { newRequestId } from './requestId'
import css from './TicketPreview.module.css'

type Patch = { item: string; path: string; diff: string; before: string; after: string }
type Answer = { patch: Patch; decision: 'once' | 'reject' }
type Receipt = { answer: Answer; native_status: 'completed' | 'declined'; started: number; ended: number; readback: string }
export interface Patches {
  phase: 'Waiting' | 'Sent' | 'Confirmed' | 'Unknown'
  revision: number
  pending: Patch | null
  receipts: Receipt[]
  test_exit?: number | null
}
export interface PatchIndex { number: number; original: string }
export interface PatchTrial {
  repo: string
  revision: string
  verify: (signal: AbortSignal) => Promise<boolean>
  open: (index: PatchIndex) => void
}

export function usePatchInbox(trial: PatchTrial | undefined, csrfToken: string, snapshot: unknown) {
  const [pending, setPending] = useState<PatchIndex | null>(null)
  const [failed, setFailed] = useState(false)
  const { repo, revision, verify } = trial ?? {}
  useEffect(() => {
    const controller = new AbortController()
    setFailed(false)
    setPending(null)
    if (!verify) return
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)])
    async function read() {
      const response = await fetch('/api/github/binding', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ action: 'patch_inbox', repo, revision, request_id: newRequestId() }),
      })
      if (!response.ok) throw new Error()
      const { pending } = await response.json() as { pending: PatchIndex | null }
      if (pending !== null && (!Number.isSafeInteger(pending.number) || pending.number < 1 ||
          !/^[a-zA-Z0-9_-]{16,128}$/.test(pending.original) || !await verify?.(signal))) throw new Error()
      signal.throwIfAborted()
      setPending(pending)
    }
    void read().catch(() => { if (!controller.signal.aborted) setFailed(true) })
    return () => controller.abort()
  }, [repo, revision, verify, csrfToken, snapshot])
  return { pending: trial && pending, failed: trial && failed }
}

export function validPatches(run: Patches, files: string[], review: boolean) {
  if (run.test_exit != null && !Number.isSafeInteger(run.test_exit)) return false
  if (review) {
    if (run.pending !== null) return false
  } else if (run.revision === 1) {
    if (run.phase !== 'Waiting' || run.pending !== null || run.receipts.length || run.test_exit != null) return false
  } else {
    if (run.phase !== 'Waiting' && run.phase !== 'Confirmed') return false
    if ((run.phase === 'Waiting') !== (run.pending !== null)) return false
  }
  const digest = (text: string) => /^[a-f0-9]{64}$/.test(text)
  const valid = (patch: Patch) => patch && /^[a-f0-9]{32}$/.test(patch.item) && files.includes(patch.path) &&
    patch.diff.startsWith('@@ -') && patch.diff.endsWith('\n') && digest(patch.before) && digest(patch.after) && patch.before !== patch.after
  return Number.isSafeInteger(run.revision) && run.revision > 0 && ['Waiting', 'Sent', 'Confirmed', 'Unknown'].includes(run.phase) &&
    (run.pending === null || valid(run.pending)) && run.receipts.every(({ answer, native_status, readback }) =>
      valid(answer.patch) && (answer.decision === 'once' ? native_status === 'completed' && readback === answer.patch.after :
        answer.decision === 'reject' && native_status === 'declined' && readback === answer.patch.before))
}

export function DevelopmentPatch({ scope, run, review, submit }: {
  scope: NonNullable<Binding['development_v1']>
  run: Patches
  review: boolean
  submit: (answer?: Answer) => void
}) {
  const [selected, setSelected] = useState(false)
  const patch = run.pending
  return <section className={css.patch}>
    <h2>Codex · 单次文件审批</h2>
    {run.receipts.map(({ answer, native_status, readback, started, ended }) => (
      <details key={answer.patch.item}>
        <summary>{answer.patch.path} · {answer.decision === 'once' ? '已写入并回读' : '已拒绝，文件未变'}</summary>
        <p>待办 {answer.patch.item} · 原生结果 {native_status} · {ended - started} 毫秒</p>
        <pre>{answer.patch.diff}</pre>
        <p>回读 SHA-256 · {readback}</p>
      </details>
    ))}
    {run.test_exit != null && <p>副本检查 python3 -B test.py · 退出码 {run.test_exit}</p>}
    {review ? <p role="alert">本次结果待核对。请按原授权号查询，不要重发。</p>
      : run.phase === 'Confirmed' ? <p>本轮已结束。</p>
      : run.phase === 'Waiting' && run.revision === 1 && !patch ? <>
        <Checkbox checked={selected} onCheckedChange={setSelected}
          label={`受限工作树写入 · Codex ${scope.codex_version} · 仅限 ${scope.files.join('、')}`} />
        <p>只为本轮启用。Codex 在只读沙箱中运行，每次写入工作树都需本人单独批准。</p>
        <Button disabled={!selected} onClick={() => submit()}>启动离线开发会话</Button>
      </> : run.phase === 'Waiting' && patch ? <>
        <p>审批待办 · {patch.item}</p>
        <strong>修改 {patch.path}</strong>
        <pre dir="ltr">{patch.diff}</pre>
        <div className={css.actions}>
          <Button onClick={() => submit({ patch, decision: 'reject' })}>拒绝这次补丁</Button>
          <Button variant="primary" onClick={() => submit({ patch, decision: 'once' })}>仅批准这次补丁</Button>
        </div>
      </> : <p>请按原授权号查询结果。</p>}
  </section>
}
