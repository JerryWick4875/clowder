import { Badge, Button } from '@clowder/ui'
import { useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react'
import type { ParentResult } from './DelegationProgress'
import { readResultChild, type ConfirmedChild } from './DelegationTree'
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

function useChildDialog(open: boolean, trigger: RefObject<HTMLButtonElement | null>) {
  const dialog = useRef<HTMLDialogElement>(null)
  useLayoutEffect(() => {
    if (!open) return
    const element = dialog.current!
    const opener = trigger.current
    element.showModal()
    return () => {
      element.close()
      opener?.focus({ preventScroll: true })
    }
  }, [open, trigger])

  return dialog
}

async function readChildDetail(node: ConfirmedChild, signal: AbortSignal, readHistory: ChildSessionProps['readHistory']) {
  const response = await fetch('/api/sessions/' + encodeURIComponent(node.child_session_id), {
    credentials: 'same-origin', cache: 'no-store', signal,
  })
  if (response.status === 401) return 'expired'
  if (response.status === 403 || response.status === 404) return 'missing'
  if (!response.ok) throw new Error('unavailable')
  const data: unknown = await response.json()
  signal.throwIfAborted()
  const content = readHistory(data, node)
  if (!content) throw new Error('invalid_detail')
  return { content }
}

type ResultDiffProps = Omit<ChildSessionProps, 'node' | 'environment' | 'status'> & {
  sessionId: string
  result: ParentResult
  parentGeneration?: number | null
  environments: TargetEnvironment[] | null
}

export function ResultDiff({
  sessionId, result, environments, connection, refreshing, readHistory, onSessionExpired, renderCopy, parentGeneration,
}: ResultDiffProps) {
  const [opened, setOpened] = useState<TargetEnvironment[] | null>(null)
  const [node, setNode] = useState<ConfirmedChild | null>(null)
  const [error, setError] = useState('')
  const [copy, setCopy] = useState<{ selection: ExcerptSelection; generation: number } | null>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const dialog = useChildDialog(!!opened && !copy, trigger)
  const environment = environments?.find(item => item.id === node?.target_snapshot.environment_id)

  function close() {
    setOpened(null)
    setCopy(null)
    setNode(null)
    setError('')
  }

  function invalidate(reason: string) {
    setCopy(null)
    setError(reason)
  }

  // Never let a reconnect retarget an open diff or revive a pending copy.
  if (opened && !error) {
    const original = opened.find(item => item.id === environment?.id)
    if (connection !== 'connected' || refreshing) {
      invalidate('连接已断开或正在重新核对，请稍后重新打开差异。')
    } else if (node && (!environment || environment.status !== 'online' ||
        environment.system_account !== node.target_snapshot.system_account)) {
      invalidate('子会话环境已离线或不可用。')
    } else if (node && (!original || original.status !== 'online' || !original.connection_generation ||
        original.connection_generation !== environment?.connection_generation)) {
      invalidate('子环境连接代次已变化或缺失，请重新打开差异。')
    } else if (copy && !renderCopy) {
      invalidate('父会话当前不可用，已清除待确认的副本。')
    } else if (copy && copy.generation !== parentGeneration) {
      invalidate('父会话连接代次已变化，已清除待确认的副本。')
    }
  }

  useLayoutEffect(() => {
    if (!opened || error) return
    const request = new AbortController()
    const { signal } = request
    async function load() {
      const child = await readResultChild(sessionId, result, signal)
      if (signal.aborted) return
      if (child === 'expired') return onSessionExpired()
      if (!child || child === 'forbidden') {
        setError('委派节点不存在、已变化或无权查看。')
        return
      }
      const detail = await readChildDetail(child, signal, readHistory)
      if (signal.aborted) return
      if (detail === 'expired') return onSessionExpired()
      if (detail === 'missing') return setError('子会话不存在或无权查看。')
      setNode(child)
    }
    void load().catch(() => {
      if (!signal.aborted) setError('无法核对子会话详情，请重试。')
    })
    return () => request.abort()
  }, [opened, error, sessionId, result.id, result.requestId, result.childId, result.state, readHistory, onSessionExpired])

  return (
    <>
      <Button ref={trigger} onClick={() => setOpened(environments ?? [])}>查看实时差异</Button>
      {copy && renderCopy?.(copy.selection, close)}
      {opened && !copy && (
        <dialog ref={dialog} className={styles.dialog} aria-label="子工作区实时差异" onCancel={close}>
          <header>
            <h2>子工作区 · Git 差异</h2>
            <Button onClick={close}>返回父会话</Button>
          </header>
          <section>
            {error ? <p role="alert">{error}</p> : node && environment ? (
              <>
                <strong>{environment.device_name} · {environment.system_account} · {node.target_snapshot.instance_id}</strong>
                <ChildWorkspace
                  direct
                  node={node}
                  environment={environment}
                  connection={connection}
                  onSessionExpired={onSessionExpired}
                  onCopy={renderCopy && parentGeneration ? range => setCopy({
                    selection: { ...range, device: environment.device_name }, generation: parentGeneration,
                  }) : undefined}
                />
              </>
            ) : <p role="status">正在核对委派和子会话…</p>}
          </section>
        </dialog>
      )}
    </>
  )
}

export function ChildSession({
  node, status, environment, connection, refreshing, readHistory, renderCopy, onSessionExpired,
}: ChildSessionProps) {
  const [copy, setCopy] = useState<{ node: ConfirmedChild; selection: ExcerptSelection } | null>(null)
  const [open, setOpen] = useState(false)
  const [error, setError] = useState('')
  const [history, setHistory] = useState<{ source: ConfirmedChild; content: ReactNode } | null>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const dialog = useChildDialog(open, trigger)

  // Refreshing the confirmed path consumes a pending copy, even if the same child returns.
  if (copy && (!renderCopy || refreshing || copy.node !== node)) setCopy(null)

  function returnToParent() {
    setOpen(false)
    setHistory(null)
  }

  useLayoutEffect(() => {
    if (!open || refreshing) return
    const request = new AbortController()
    const { signal } = request
    async function load() {
      const detail = await readChildDetail(node, signal, readHistory)
      if (signal.aborted) return
      if (detail === 'expired') {
        returnToParent()
        onSessionExpired()
        return
      }
      if (detail === 'missing') {
        returnToParent()
        setError('子会话不存在或无权查看。')
        return
      }
      setHistory({ source: node, content: detail.content })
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

function ChildWorkspace({ direct = false, node, environment, connection, onSessionExpired, onCopy }: Pick<
  ChildSessionProps, 'node' | 'environment' | 'connection' | 'onSessionExpired'
> & { direct?: boolean; onCopy?: CopyExcerpt }) {
  const [expanded, setExpanded] = useState(false)
  const [diff, setDiff] = useState(direct)
  const target = node.target_snapshot
  if (!target.canonical_directory.trim() || !target.instance_id.trim() || !target.system_account.trim() ||
      !environment.id.trim() || !environment.device_name.trim()) {
    return <p role="alert">无法核对子工作区绑定，已停止读取。</p>
  }
  const Panel = diff ? SessionDiff : SessionFiles
  const workspace = (
    <div className={styles.workspace}>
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
    </div>
  )
  if (direct) return workspace
  return (
    <details onToggle={event => setExpanded(event.currentTarget.open)}>
      <summary>子工作区</summary>
      {expanded && (
        <>
          <div className={styles.controls}>
            <Button variant={!diff ? 'primary' : 'secondary'} aria-pressed={!diff} onClick={() => setDiff(false)}>文件</Button>
            <Button variant={diff ? 'primary' : 'secondary'} aria-pressed={diff} onClick={() => setDiff(true)}>Git 差异</Button>
          </div>
          {workspace}
        </>
      )}
    </details>
  )
}
