import { Badge, Button } from '@clowder/ui'
import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import type { ConfirmedChild } from './DelegationTree'
import type { TargetEnvironment } from './TargetSelection'
import { SessionFiles, type SessionFilesProps } from './SessionFiles'
import { SessionDiff } from './SessionDiff'
import type { CopyExcerpt, ExcerptSelection } from './Excerpt'
import styles from './ChildSession.module.css'

interface ChildSessionProps {
  node: ConfirmedChild
  environment: TargetEnvironment
  connection: SessionFilesProps['connection']
  refreshing: boolean
  status: string
  renderCopy?: (selection: ExcerptSelection, cancel: () => void) => ReactNode
  readHistory: (data: unknown, node: ConfirmedChild) => ReactNode
  onSessionExpired: () => void
}

export function ChildSession({
  node, status, environment, connection, refreshing, readHistory, renderCopy, onSessionExpired,
}: ChildSessionProps) {
  const [copy, setCopy] = useState<{ node: ConfirmedChild; selection: ExcerptSelection } | null>(null)
  const [open, setOpen] = useState(false)
  const [error, setError] = useState('')
  const [history, setHistory] = useState<{ source: ConfirmedChild; content: ReactNode } | null>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const dialog = useRef<HTMLDialogElement>(null)

  // Refreshing the confirmed path consumes a pending copy, even if the same child returns.
  if (copy && (!renderCopy || refreshing || copy.node !== node)) setCopy(null)

  function returnToParent() {
    setOpen(false)
    setHistory(null)
  }

  useLayoutEffect(() => {
    if (!open) return
    const element = dialog.current!
    const opener = trigger.current
    element.showModal()
    return () => {
      element.close()
      opener?.focus({ preventScroll: true })
    }
  }, [open])

  useLayoutEffect(() => {
    if (!open || refreshing) return
    const request = new AbortController()
    const { signal } = request
    async function load() {
      const response = await fetch('/api/sessions/' + encodeURIComponent(node.child_session_id), {
        credentials: 'same-origin', cache: 'no-store', signal,
      })
      if (signal.aborted) return
      if (response.status === 401) {
        returnToParent()
        onSessionExpired()
        return
      }
      if (response.status === 403 || response.status === 404) {
        returnToParent()
        setError('子会话不存在或无权查看。')
        return
      }
      if (!response.ok) throw new Error('unavailable')
      const data: unknown = await response.json()
      if (signal.aborted) return
      const content = readHistory(data, node)
      if (!content) throw new Error('invalid_detail')
      setHistory({ source: node, content })
    }
    void load().catch(() => {
      if (signal.aborted) return
      returnToParent()
      setError('无法核对子会话详情，请重试。')
    })
    return () => request.abort()
  }, [open, refreshing, node, readHistory, onSessionExpired])

  return (
    <>
      <Button ref={trigger} onClick={() => { setError(''); setOpen(true) }}>查看子会话</Button>
      {copy && renderCopy?.(copy.selection, () => setCopy(null))}
      {error && <p role="alert">{error}</p>}
      {open && (
        <dialog ref={dialog} className={styles.dialog} aria-label="子会话（只读）" onCancel={returnToParent}>
          <header>
            <h2>子会话（只读）</h2>
            <Button onClick={returnToParent}>返回父会话</Button>
          </header>
          <section>
            <div>委派状态 <Badge tone="neutral">{status}</Badge></div>
            <strong>{environment.device_name} · {environment.system_account} · {node.target_snapshot.instance_id}</strong>
            <code>{node.child_session_id}</code>
            {node.result_summary && (
              <div>
                <strong>委派结果</strong>
                <p>{node.result_summary.text || '暂无结果摘要。'}</p>
                {node.result_summary.truncated && <small>摘要已截断</small>}
              </div>
            )}
            {!refreshing && history?.source === node ? (
              <>
                <ChildWorkspace
                  node={node}
                  environment={environment}
                  connection={connection}
                  onSessionExpired={onSessionExpired}
                  onCopy={renderCopy ? range => {
                    returnToParent()
                    setCopy({ node, selection: { ...range, device: environment.device_name } })
                  } : undefined}
                />
                {history.content}
              </>
            ) : <p role="status">正在加载子会话…</p>}
          </section>
        </dialog>
      )}
    </>
  )
}

function ChildWorkspace({ node, environment, connection, onSessionExpired, onCopy }: Pick<
  ChildSessionProps, 'node' | 'environment' | 'connection' | 'onSessionExpired'
> & { onCopy?: CopyExcerpt }) {
  const [expanded, setExpanded] = useState(false)
  const [diff, setDiff] = useState(false)
  const target = node.target_snapshot
  if (!target.canonical_directory.trim() || !target.instance_id.trim() || !target.system_account.trim() ||
      !environment.id.trim() || !environment.device_name.trim()) {
    return <p role="alert">无法核对子工作区绑定，已停止读取。</p>
  }
  const Panel = diff ? SessionDiff : SessionFiles
  return (
    <details onToggle={event => setExpanded(event.currentTarget.open)}>
      <summary>子工作区</summary>
      {expanded && (
        <>
          <div className={styles.controls}>
            <Button variant={!diff ? 'primary' : 'secondary'} aria-pressed={!diff} onClick={() => setDiff(false)}>文件</Button>
            <Button variant={diff ? 'primary' : 'secondary'} aria-pressed={diff} onClick={() => setDiff(true)}>Git 差异</Button>
          </div>
          {!onCopy && <p role="status">父会话当前不可用，暂时无法带回文本副本。</p>}
          {diff && <p>工作区实时差异，可能包含本次委派以外的改动。</p>}
          <Panel
            onCopy={onCopy}
            childTarget={target}
            sessionId={node.child_session_id}
            environmentId={environment.id}
            directory={target.canonical_directory}
            environmentStatus={environment.status}
            connectionGeneration={environment.connection_generation}
            connection={connection}
            onSessionExpired={onSessionExpired}
          />
        </>
      )}
    </details>
  )
}
