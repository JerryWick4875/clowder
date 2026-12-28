import { Button, Input } from '@clowder/ui'
import { ListFilter } from 'lucide-react'
import { useEffect, useState } from 'react'
import type { ChatSession } from './Chat'
import { group, groups, type useSessionActivity } from './useSessionActivity'
import styles from './SessionFilter.module.css'

const initial = { query: '', device: '', bot: 'all', status: '', archived: false }
type Filters = typeof initial

function botChoice(id: string | null) {
  return id === null ? 'regular' : 'bot:' + id
}

function filterSessions(sessions: ChatSession[], { query, device, bot }: Filters) {
  const text = query.trim().toLowerCase()
  if (!text && !device && bot === 'all') return sessions
  return sessions.filter((session) =>
    (!device || device === session.environment_id) &&
    (bot === 'all' || bot === botChoice(session.bot_id)) &&
    (!text || session.id.toLowerCase().includes(text) || session.first_message?.toLowerCase().includes(text) ||
      session.organization?.title?.toLowerCase().includes(text)),
  )
}

function botLabels(data: unknown) {
  const names = new Map<string, string>()
  if (data && typeof data === 'object' && 'bots' in data && Array.isArray(data.bots)) {
    for (const bot of data.bots) {
      if (typeof bot?.id !== 'string' || typeof bot.name !== 'string' || !bot.name.trim()) continue
      if (bot.status === 'enabled') names.set(bot.id, bot.name)
      if (bot.status === 'deleted') names.set(bot.id, '已删除 · ' + bot.name)
      if (bot.status === 'disabled') names.set(bot.id, '已禁用 · ' + bot.name)
    }
  }
  return names
}

export function useSessionFilter(
  sessions: ChatSession[] | null,
  onSessionExpired: () => void,
  activity: ReturnType<typeof useSessionActivity>,
) {
  const [value, setValue] = useState(initial)
  // A native select falls back to its first option when the directory drops an ID.
  // Keep filtering in sync before paint, without clearing the other conditions.
  if (sessions) {
    const missingDevice = value.device && !sessions.some((s) => s.environment_id === value.device)
    const missingBot = value.bot.startsWith('bot:') && !sessions.some((s) => botChoice(s.bot_id) === value.bot)
    if (missingDevice || missingBot) {
      setValue({
        ...value,
        device: missingDevice ? initial.device : value.device,
        bot: missingBot ? initial.bot : value.bot,
      })
    }
  }
  const [names, setNames] = useState<Map<string, string> | null>(null)
  const [needsLabels, setNeedsLabels] = useState(false)
  // Keep the single batch read alive across directory refreshes until logout unmounts Chat.
  useEffect(() => {
    if (sessions?.some((session) => session.bot_id !== null)) setNeedsLabels(true)
  }, [sessions])
  useEffect(() => {
    if (!needsLabels) return
    let cancelled = false
    async function load() {
      try {
        const response = await fetch('/api/bots', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        const labels = response.ok ? botLabels(await response.json()) : new Map<string, string>()
        if (!cancelled) setNames(labels)
      } catch {
        if (!cancelled) setNames(new Map())
      }
    }
    void load()
    return () => {
      cancelled = true
    }
  }, [needsLabels, onSessionExpired])

  function botLabel(id: string) {
    return names ? names.get(id) ?? '身份不可用' : '正在核对…'
  }
  const matches = filterSessions(sessions ?? [], value)
  const visible = []
  const counts = new Map<string, number>()
  // Until a snapshot arrives, zero actionable tasks would be misleading.
  if (activity.byId.size) {
    for (const key of Object.keys(groups)) counts.set(key, 0)
  }
  let total = 0
  for (const session of matches) {
    const item = activity.byId.get(session.id)
    const status = group(session, item)
    const archived = session.organization?.archived
    const ended = status === 'ended' && item?.processing_count === 0 && !item.capability_checks?.length
    // Keep archived work discoverable in both views until it has a verified end.
    const hide = activity.phase === 'loading' ? !session.needs_verification : ended && activity.phase !== 'failed'
    if (value.archived ? !archived : archived && hide) continue
    total++
    if (!value.status || status === value.status) visible.push({ session, item, status, ended })
    counts.set(status, (counts.get(status) ?? 0) + 1)
  }
  // Only order these rows. The inbox follows the server directory, independent of pins.
  visible.sort((a, b) =>
    (value.archived ? 0 : Number(b.session.organization?.pinned === true) - Number(a.session.organization?.pinned === true)) ||
    (b.item?.updated_at ?? b.session.updated_at) - (a.item?.updated_at ?? a.session.updated_at) ||
    (!activity.byId.size ? 0 : a.session.id < b.session.id ? -1 : a.session.id > b.session.id ? 1 : 0),
  )
  counts.set('', total)
  return {
    botLabel,
    visible,
    controls: sessions && (
      <SessionFilter
        counts={counts} sessions={sessions} count={visible.length}
        botLabel={botLabel} value={value} onChange={setValue}
      />
    ),
  }
}

function SessionFilter({ sessions, count, botLabel, value, onChange, counts }: {
  counts: Map<string, number>
  sessions: ChatSession[]
  count: number
  botLabel: (id: string) => string
  value: Filters
  onChange: (filters: Filters) => void
}) {
  const [expanded, setExpanded] = useState(false)
  const devices = new Map<string, string>()
  const bots = new Set<string>()
  for (const session of sessions) {
    devices.set(session.environment_id, session.device_name + ' · ' + session.system_account)
    if (session.bot_id) bots.add(session.bot_id)
  }
  return (
    <div className={styles.filter}>
      <div className={styles.row}>
        <Input
          label="搜索会话"
          type="search"
          placeholder="标题、首条消息或 ID"
          value={value.query}
          onChange={(event) => onChange({ ...value, query: event.target.value })}
        />
        <Button
          aria-label="筛选设备和 Bot"
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        >
          <ListFilter aria-hidden />筛选
        </Button>
      </div>
      <div className={styles.row}>
        <select
          className={styles.status}
          aria-label="任务状态"
          value={value.status}
          onChange={(e) => onChange({ ...value, status: e.target.value })}
        >
          <option value="">全部状态 · {counts.get('')}</option>
          {Object.entries(groups).map(([key, name]) => (counts.has(key) || key === value.status) && (
            <option key={key} value={key}>{name} · {counts.get(key) ?? 0}</option>
          ))}
        </select>
        {(value.archived || sessions.some((s) => s.organization?.archived !== undefined)) && (
          <Button aria-pressed={value.archived} variant={value.archived ? 'primary' : 'secondary'}
            onClick={() => onChange({ ...value, archived: !value.archived })}>
            归档区
          </Button>
        )}
      </div>
      {(value.archived || value.status || value.query || value.device || value.bot !== 'all') && (
        <div className={styles.results}>
          <span aria-live="polite">{count ? `匹配 ${count} 条会话` : '没有匹配的会话'}</span>
          <Button variant="quiet" onClick={() => onChange(initial)}>清空筛选</Button>
        </div>
      )}
      {expanded && (
        <>
          {/* Native menus stay operable inside a modal session navigator. */}
          <label>
            设备
            <select value={value.device} onChange={(e) => onChange({ ...value, device: e.target.value })}>
              <option value="">全部设备</option>
              {Array.from(devices, ([id, label]) => (
                <option key={id} value={id}>{label} · {id}</option>
              ))}
            </select>
          </label>
          <label>
            Bot
            <select value={value.bot} onChange={(e) => onChange({ ...value, bot: e.target.value })}>
              <option value="all">全部会话</option>
              <option value="regular">普通会话</option>
              {Array.from(bots, (id) => (
                <option key={id} value={botChoice(id)}>{botLabel(id)} · {id}</option>
              ))}
            </select>
          </label>
        </>
      )}
    </div>
  )
}
