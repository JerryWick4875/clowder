import { useCallback, useEffect, useRef, useState } from 'react'
import type { TargetEnvironment } from './TargetSelection'
import type { DueReminder } from './botChatContract'
import type { ChatSession } from './Chat'

export type Pending = { interaction_id: string; kind: 'permission' | 'question' } & (
  | { delegation_id?: never }
  | { delegation_id: string; parent_session_id: string; controller_epoch: number }
)

export type CapabilityCheck = Pending & { connection_generation: number }

type Activity = {
  session_id: string
  updated_at: number
  phase: 'waiting' | 'running' | 'completed' | 'failed' | 'interrupted' | 'idle' | 'unknown'
  pending: Pending[]
  takeover_checks?: (Pending & { delegation_id: string })[]
  capability_checks?: CapabilityCheck[]
  processing_count: number
  needs_verification: boolean
}

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value)
}

function id(value: unknown) {
  return typeof value === 'string' && value.trim().length > 0
}

function validPending(value: unknown): value is Pending {
  if (!record(value) || !id(value.interaction_id) ||
      (value.kind !== 'permission' && value.kind !== 'question')) return false
  if (!('delegation_id' in value || 'parent_session_id' in value || 'controller_epoch' in value)) return true
  return id(value.delegation_id) && id(value.parent_session_id) && typeof value.controller_epoch === 'number' &&
    Number.isSafeInteger(value.controller_epoch) && value.controller_epoch > 0
}

function validActivity(item: unknown): item is Activity {
  return record(item) && id(item.session_id) && Number.isSafeInteger(item.updated_at) &&
    typeof item.phase === 'string' &&
    ['waiting', 'running', 'completed', 'failed', 'interrupted', 'idle', 'unknown'].includes(item.phase) &&
    typeof item.processing_count === 'number' && Number.isSafeInteger(item.processing_count) &&
    item.processing_count >= 0 && typeof item.needs_verification === 'boolean' &&
    Array.isArray(item.pending) && item.pending.every(validPending) &&
    (item.takeover_checks === undefined || (Array.isArray(item.takeover_checks) &&
      item.takeover_checks.every((check) => validPending(check) && !!check.delegation_id))) &&
    (item.capability_checks === undefined || (Array.isArray(item.capability_checks) &&
      item.capability_checks.every((check) => validPending(check) && 'connection_generation' in check &&
        typeof check.connection_generation === 'number' && Number.isSafeInteger(check.connection_generation) &&
        check.connection_generation > 0))) &&
    (item.phase === 'waiting') === (item.pending.length > 0)
}

function validReminder(value: unknown): value is DueReminder {
  return record(value) && id(value.bot_id) && id(value.name) && id(value.environment_id) &&
    (value.status === 'enabled' || value.status === 'disabled') &&
    typeof value.revision === 'number' && Number.isSafeInteger(value.revision) && value.revision > 0 &&
    typeof value.due_at === 'number' && Number.isSafeInteger(value.due_at) &&
    value.due_at > 0 && value.due_at <= 253402300799 && value.due_at % 60 === 0
}

function parseActivity(data: unknown) {
  if (!record(data) || !Array.isArray(data.items) || !data.items.every(validActivity)) {
    throw new Error('Invalid session activity')
  }
  const reminders = Array.isArray(data.due_reminders) ? data.due_reminders.filter(validReminder) : []
  return { byId: new Map(data.items.map((item) => [item.session_id, item])), reminders }
}

export async function verifyInteraction(session: string, item: CapabilityCheck, csrfToken: string) {
  try {
    const response = await fetch(
      `/api/sessions/${encodeURIComponent(session)}/interactions/${encodeURIComponent(item.interaction_id)}/check`,
      {
        method: 'POST', credentials: 'same-origin',
        headers: {
          'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken,
          ...(item.delegation_id ? { 'X-Controller-Epoch': String(item.controller_epoch) } : {}),
        },
        body: JSON.stringify({ connection_generation: item.connection_generation }),
      },
    )
    return response.status
  } catch {
    return 0
  }
}

export const groups = {
  verify: '待核对',
  waiting: '等待处理',
  running: '运行中',
  ended: '已结束',
  failed: '异常',
  idle: '空闲',
  unknown: '未知',
  unchecked: '未核对',
} as const

export function group(session: ChatSession, item?: Activity): keyof typeof groups {
  if (!item) return session.needs_verification ? 'verify' : 'unchecked'
  if (item.needs_verification) return 'verify'
  if (item.phase === 'completed' || item.phase === 'interrupted') return 'ended'
  return item.phase
}

export function useSessionActivity(
  enabled: boolean,
  expire: () => void,
  sessions: ChatSession[] | null,
  environments: TargetEnvironment[] | null,
) {
  const [{ byId, reminders }, setSnapshot] = useState<{
    byId: ReadonlyMap<string, Activity>
    reminders: DueReminder[]
  }>({ byId: new Map(), reminders: [] })
  const [phase, setPhase] = useState<'loading' | 'stale' | 'ready' | 'failed'>('loading')
  const request = useRef<(() => void) | null>(null)
  const refresh = useCallback(() => request.current?.(), [])

  // A directory may be reissued unchanged during recovery. The restart
  // below already reads once, so only notify an existing reader here.
  const availability = JSON.stringify(environments?.map((env) => [env.id, env.status, env.connection_generation]))
  useEffect(() => {
    if (enabled) refresh()
  }, [availability, enabled, refresh])

  useEffect(() => {
    if (!enabled) return
    const controller = new AbortController()
    const { signal } = controller
    let reading = false
    // All events during this pass invalidate the same result and request
    // a single follow-up, including events received while parsing the body.
    let changed = false
    async function read() {
      if (reading) {
        changed = true
        setPhase('stale')
        return
      }
      reading = true
      setPhase((previous) => previous === 'loading' ? previous : 'stale')
      do {
        changed = false
        try {
          const response = await fetch('/api/session-activity', { credentials: 'same-origin', signal })
          if (signal.aborted || changed) continue
          if (response.status === 401) {
            expire()
            return
          }
          if (!response.ok) throw new Error('Activity unavailable')
          const snapshot = parseActivity(await response.json())
          if (signal.aborted || changed) continue
          setSnapshot(snapshot)
          setPhase('ready')
        } catch {
          if (!signal.aborted && !changed) setPhase('failed')
        }
      } while (changed && !signal.aborted)
      reading = false
    }
    request.current = read
    void read()
    const timer = window.setInterval(() => {
      if (!document.hidden && !reading) void read()
    }, 15_000)
    return () => {
      window.clearInterval(timer)
      request.current = null
      controller.abort()
    }
  }, [enabled, expire])
  const ids = new Set(sessions?.map((session) => session.id))
  const missing = sessions !== null && Array.from(byId.keys()).some((id) => !ids.has(id))
  return {
    byId, reminders, refresh, missing,
    phase: enabled ? phase : 'stale',
    stale: missing || !enabled || phase !== 'ready',
  }
}
