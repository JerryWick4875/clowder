import { useLayoutEffect, useRef, useState } from 'react'
import { Button } from '@clowder/ui'
import type { Binding } from './TicketPreview'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './CandidateDiff.module.css'

interface Diff {
  version: { head: string; tree: string; manifest: string }
  files: { path: string; binary: boolean }[]
  patch: { kind: 'text'; content: string } | { kind: 'too_large' } | { kind: 'non_text' } | { kind: 'list_limit' }
}

function verified(data: Binding & { diff: Diff }, binding: Binding, request: string) {
  const { version, files, patch } = data.diff
  const keys = ['repo', 'revision', 'number', 'task_id', 'bound_request', 'base', 'branch', 'directory',
    'session_id', 'environment_id', 'instance_id', 'system_account', 'generation'] as const
  return data.request_id === request && keys.every(key => data[key] === binding[key]) &&
    [version.head, version.tree].every(id => typeof id === 'string' && id.length === binding.base.length && /^[a-f0-9]+$/.test(id)) &&
    /^[a-f0-9]{64}$/.test(version.manifest) &&
    Array.isArray(files) && files.length <= 1000 &&
    files.every(file => typeof file.path === 'string' && !!file.path && typeof file.binary === 'boolean') &&
    (patch.kind === 'list_limit' ? !files.length : patch.kind === 'text' ? typeof patch.content === 'string' &&
      !!patch.content === !!files.length && new TextEncoder().encode(patch.content).length <= 524288 :
      !!files.length && (patch.kind === 'too_large' || patch.kind === 'non_text'))
}

export function CandidateDiff({ binding, csrfToken, revalidate }: {
  binding: Binding
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}) {
  const pending = useRef<AbortController | null>(null)
  const previous = useRef('')
  const [diff, setDiff] = useState<Diff>()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [changed, setChanged] = useState(false)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function compare() {
    if (pending.current) return
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
    const { repo, revision, number, task_id, bound_request } = binding
    const request = newRequestId()
    setBusy(true)
    setDiff(undefined)
    setError('')
    const denied = '登录或权限已变化，无法读取候选差异。'
    let failure = '差异待核对。请核实绑定、访问权限和候选版本，确认工作树干净且未超限。'
    try {
      const response = await fetch('/api/github/candidate', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ repo, revision, number, task_id, bound_request, request_id: request }),
      })
      if (!response.ok) {
        if (response.status === 401 || response.status === 403) failure = denied
        if (response.status === 409 && (await response.json()).error === 'candidate_changed')
          failure = '读取期间候选已变化，请重新查看差异。'
        throw new Error()
      }
      const data = await response.json() as Binding & { diff: Diff }
      signal.throwIfAborted()
      if (!verified(data, binding, request)) {
        failure = '无法核实本次绑定或基线，请重新查询绑定。'
        throw new Error()
      }
      if (!await revalidate(signal)) {
        failure = denied
        throw new Error()
      }
      signal.throwIfAborted()
      setChanged(!!previous.current && previous.current !== data.diff.version.head)
      previous.current = data.diff.version.head
      setDiff(data.diff)
    } catch {
      if (!controller.signal.aborted) setError(failure)
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  return <section className={css.review} aria-label="候选差异">
    <Button busy={busy} disabled={busy} onClick={() => void compare()}>查看候选差异</Button>
    {busy && <p role="status">正在核对工作树和版本…</p>}
    {error && <p className={styles.error} role="alert">{error}</p>}
    {diff && <>
      {diff.patch.kind === 'list_limit' ? <p role="alert">文件清单超限。最多 1,000 项、512 KiB，未展示差异。</p> :
        <p role="status">{changed && '候选已变化，已重新核对。'}本次读取有 {diff.files.length} 个变更文件</p>}
      <dl><dt>候选提交</dt><dd>{diff.version.head}</dd><dt>候选树</dt><dd>{diff.version.tree}</dd></dl>
      {!!diff.files.length && <ul>{diff.files.map(file =>
        <li key={file.path}><code>{file.path}</code>{file.binary && ' · 二进制文件，已省略内容'}</li>)}</ul>}
      {diff.patch.kind === 'too_large' ? <p role="alert">差异超过 512 KiB，未展示补丁。</p> :
        diff.patch.kind === 'non_text' ? <p role="alert">包含二进制或非 UTF-8 内容，未展示补丁。</p> :
        diff.patch.kind === 'text' && diff.patch.content && <pre tabIndex={0}>{diff.patch.content}</pre>}
    </>}
  </section>
}
