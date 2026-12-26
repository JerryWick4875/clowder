import { Badge, Button, Dialog, Textarea } from '@clowder/ui'
import { Workflow } from 'lucide-react'
import { useLayoutEffect, useRef, useState, type ComponentProps } from 'react'
import { TargetSelection, type ChatTarget } from './TargetSelection'
import { CAPABILITY_LABEL, STATE_LABEL, type CapabilityEntry } from './TargetCapabilityMatrix'
import styles from './App.module.css'

type Capability = keyof typeof CAPABILITY_LABEL
type Capabilities = Record<Exclude<Capability, 'permission' | 'question'>, CapabilityEntry> & {
  interactions: { permission: CapabilityEntry; question: CapabilityEntry }
  tool_source: 'projection' | 'catalog_cache'
}

function targetSpec(target: ChatTarget) {
  return {
    environment_id: target.environmentId,
    instance_id: target.instanceId,
    directory: target.directory,
    system_account: target.systemAccount,
    provider_id: target.model.provider_id,
    model_id: target.model.id,
    variant: target.model.variant,
  }
}

type ResolvedTarget = ReturnType<typeof targetSpec> & {
  canonical_directory: string
  connection_generation: number
  tool: string
  status: 'online'
  catalog_digest: string
  supports_delegation: true
  capabilities: Capabilities
}

export interface DelegationPreviewSnapshot {
  parentSessionId: string
  targetHandle: string
  expiresAt: number
  resolvedTarget: ResolvedTarget
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

const capabilityKeys = Object.keys(CAPABILITY_LABEL) as Capability[]
function matchesTarget(value: unknown, target: ChatTarget, tool: string): value is ResolvedTarget {
  if (!isRecord(value) || !isRecord(value.capabilities)) return false
  const caps = value.capabilities
  const expected = {
    ...targetSpec(target), canonical_directory: target.canonicalDirectory,
    connection_generation: target.connectionGeneration, tool,
    status: 'online', supports_delegation: true,
  }
  if (Object.entries(expected).some(([key, field]) => value[key] !== field) ||
      typeof value.catalog_digest !== 'string' || !/^[a-f0-9]{64}$/.test(value.catalog_digest) ||
      (caps.tool_source !== 'projection' && caps.tool_source !== 'catalog_cache')) return false

  return capabilityKeys.every((key) => {
    const group = key === 'permission' || key === 'question' ? caps.interactions : caps
    if (!isRecord(group)) return false
    const entry = group[key]
    if (!isRecord(entry)) return false
    if (entry.state === 'blocked') return entry.source === 'unknown'
    return caps.tool_source === 'projection' &&
      (entry.state === 'supported' || entry.state === 'unsupported') &&
      (entry.source === 'probe' || entry.source === 'adapter_projection')
  })
}

interface PreviewProps {
  parentSessionId: string
  csrfToken: string
  onSessionExpired: () => void
  onConfirm?: (preview: DelegationPreviewSnapshot, task: string) => void
  onPreviewChange?: (preview: DelegationPreviewSnapshot | null) => void
}

export function DelegationPreview({
  parentSessionId, onPreviewChange, ...props
}: PreviewProps & Pick<ComponentProps<typeof TargetSelection>, 'connection' | 'environments'>) {
  return (
    <Dialog key={parentSessionId} trigger={<><Workflow aria-hidden />委派</>} title="核对委派目标"
      description="选择运行环境和工具，校验目录后选择模型。核对目标后，确认派发才会创建子任务。">
      <TargetSelection {...props} renderDelegationPreview={(target, tool) => (
        <Preview key={JSON.stringify([target, tool])} tool={tool} {...props} parentSessionId={parentSessionId} target={target}
          onPreviewChange={onPreviewChange} />
      )} />
    </Dialog>
  )
}

function Preview({
  target, tool, parentSessionId, csrfToken, onSessionExpired, onPreviewChange, onConfirm,
}: PreviewProps & { target: ChatTarget; tool: string }) {
  const [task, setTask] = useState('')
  const bytes = new TextEncoder().encode(task).byteLength
  const message = useRef<HTMLDivElement>(null)
  const [snapshot, setSnapshot] = useState<DelegationPreviewSnapshot | null>(null)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [offline, setOffline] = useState(!navigator.onLine)
  const sequence = useRef(0)

  useLayoutEffect(() => {
    message.current?.scrollIntoView?.({ block: 'nearest' })
  }, [error, snapshot])

  useLayoutEffect(() => {
    function disconnect() {
      sequence.current++
      setOffline(true)
      setBusy(false)
      setSnapshot(null)
      setError('网络已断开，恢复连接后请重新核对。')
    }
    const reconnect = () => setOffline(false)
    window.addEventListener('offline', disconnect)
    window.addEventListener('online', reconnect)
    return () => {
      sequence.current++
      window.removeEventListener('offline', disconnect)
      window.removeEventListener('online', reconnect)
    }
  }, [])
  function expire() {
    setSnapshot(null)
    setError('预览已过期，请重新核对目标。')
  }

  useLayoutEffect(() => {
    if (!snapshot) return
    const deadline = snapshot.expiresAt * 1000
    const remaining = deadline - Date.now()
    if (remaining <= 0) return expire()
    const check = () => { if (Date.now() >= deadline) expire() }
    const timer = window.setTimeout(expire, Math.min(remaining, 120_000))
    document.addEventListener('visibilitychange', check)
    onPreviewChange?.(snapshot)
    return () => {
      window.clearTimeout(timer)
      document.removeEventListener('visibilitychange', check)
      onPreviewChange?.(null)
    }
  }, [snapshot, onPreviewChange])

  async function resolve() {
    if (offline || busy) return
    const request = ++sequence.current
    setSnapshot(null)
    setError('')
    setBusy(true)
    try {
      const response = await fetch('/api/delegations/target/resolve', {
        method: 'POST', credentials: 'same-origin', cache: 'no-store',
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ parent_session_id: parentSessionId, target: targetSpec(target) }),
      })
      if (request !== sequence.current) return
      if (response.status === 401) return onSessionExpired()
      if (response.status === 429) {
        const seconds = Number(response.headers.get('Retry-After'))
        return setError(Number.isSafeInteger(seconds) && seconds > 0
          ? `核对过于频繁，请在 ${seconds} 秒后重试。`
          : '核对过于频繁，请稍后重试。')
      }
      const data: unknown = await response.json()
      if (request !== sequence.current) return
      if (isRecord(data) && data.error === 'capability_unsupported') {
        return setError('该目标不支持委派，请更换实例。')
      }
      if (response.status !== 200 || !isRecord(data) ||
          typeof data.target_handle !== 'string' || !/^th_[A-Za-z0-9_-]{43}$/.test(data.target_handle) ||
          typeof data.expires_at !== 'number' || !Number.isSafeInteger(data.expires_at) ||
          !matchesTarget(data.resolved_target, target, tool)) {
        return setError('无法核对委派目标，请检查权限并重新校验目录。')
      }
      setSnapshot({ parentSessionId, targetHandle: data.target_handle,
        expiresAt: data.expires_at, resolvedTarget: data.resolved_target })
    } catch {
      if (request === sequence.current) setError('核对失败，请检查连接后重试。')
    } finally {
      if (request === sequence.current) setBusy(false)
    }
  }

  const result = snapshot?.resolvedTarget
  return (
    <>
      <Button variant="primary" busy={busy} disabled={offline} onClick={resolve}>核对目标</Button>
      {error && <div ref={message} role="alert" className={styles.error}>{error}</div>}
      {snapshot && result && (
        <div ref={message} className={styles.capabilityMatrixGroup} role="status">
          <div className={styles.statusRow}>
            <Badge tone="success">委派目标已核对</Badge>
            <span>有效至 {new Date(snapshot.expiresAt * 1000).toLocaleTimeString()}</span>
          </div>
          <div className={styles.environmentMeta}>
            <strong>{target.deviceName} · {result.system_account} · {target.toolLabel} · {result.instance_id}</strong>
            <span className={styles.directoryPath}>{result.canonical_directory}</span>
            <span>{result.provider_id} / {result.model_id}{result.variant && ` / ${result.variant}`}</span>
          </div>
          {Object.entries(STATE_LABEL).map(([state, label]) => {
            const labels = capabilityKeys.filter((key) => {
              const caps = result.capabilities
              const entry = key === 'permission' || key === 'question' ? caps.interactions[key] : caps[key]
              return entry.state === state
            }).map((key) => CAPABILITY_LABEL[key])
            return labels.length > 0 && <span key={state}>{label}　{labels.join('、')}</span>
          })}
        </div>
      )}
      {snapshot && onConfirm && (
        <>
          <Textarea label="委派任务" rows={3} value={task}
            onChange={(event) => setTask(event.target.value)} />
          <span role="status">{bytes} / 6000 字节{bytes > 6000 && '，请缩短任务'}</span>
          <Button variant="primary" disabled={!task.trim() || bytes > 6000}
            onClick={() => {
              if (Date.now() >= snapshot.expiresAt * 1000) return expire()
              if (navigator.onLine && task.trim() && bytes <= 6000) onConfirm(snapshot, task)
            }}>确认派发</Button>
        </>
      )}
    </>
  )
}
