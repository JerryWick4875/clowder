import { Badge, Button } from '@clowder/ui'
import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import type { ConfirmedChild } from './DelegationTree'
import type { TargetEnvironment } from './TargetSelection'
import styles from './ChildSession.module.css'

interface ChildSessionProps {
  node: ConfirmedChild
  environment: TargetEnvironment
  refreshing: boolean
  status: string
  readHistory: (data: unknown, node: ConfirmedChild) => ReactNode
  onSessionExpired: () => void
}

export function ChildSession({ node, status, environment, refreshing, readHistory, onSessionExpired }: ChildSessionProps) {
  const [open, setOpen] = useState(false)
  const [error, setError] = useState('')
  const [history, setHistory] = useState<{ source: ConfirmedChild; content: ReactNode } | null>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const dialog = useRef<HTMLDialogElement>(null)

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
            {!refreshing && history?.source === node ? history.content : <p role="status">正在加载子会话…</p>}
          </section>
        </dialog>
      )}
    </>
  )
}
