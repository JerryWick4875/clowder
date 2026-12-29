import { useCallback, useEffect, useRef, useState } from 'react'
import { Dialog, Switch } from '@clowder/ui'
import type { useSessionActivity } from './useSessionActivity'

function readPermission(): NotificationPermission | 'unsupported' {
  try {
    if (typeof window.Notification?.requestPermission === 'function') {
      const permission = Notification.permission
      if (permission === 'granted' || permission === 'denied' || permission === 'default') return permission
    }
  } catch {
    // Some embedded browsers block access to the API.
  }
  return 'unsupported'
}

const guidance = {
  unsupported: '当前浏览器不支持系统提醒，请在会话列表查看待办。',
  denied: '浏览器已拒绝通知，请在网站设置中允许后再开启。',
  default: '尚未授权，开启时将请求通知权限。',
  granted: '浏览器已允许通知，可手动开启或关闭提醒。',
}

const key = 'clowder.reminders'
const unavailable = '无法保存提醒设置，请允许浏览器使用本地存储。'

async function digest(value: string) {
  const bytes = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(value))
  return btoa(String.fromCharCode(...new Uint8Array(bytes)))
}

function foreground() {
  return !document.hidden && navigator.onLine !== false
}

async function notificationWorker(signal: AbortSignal) {
  try {
    const registration = await navigator.serviceWorker?.register('/reminders/worker.js')
    if (!registration || typeof registration.showNotification !== 'function') return null
    // The dedicated scope excludes the workbench, so container.ready won't resolve here.
    const worker = registration.active ?? registration.waiting ?? registration.installing
    if (!worker) return null
    if (worker.state === 'activated') return registration
    return await new Promise<ServiceWorkerRegistration | null>((resolve) => {
      const check = () => {
        if (!signal.aborted && worker.state !== 'activated' && worker.state !== 'redundant') return
        signal.removeEventListener('abort', check)
        worker.removeEventListener('statechange', check)
        resolve(worker.state === 'activated' ? registration : null)
      }
      signal.addEventListener('abort', check)
      worker.addEventListener('statechange', check)
      check()
    })
  } catch {
    // Private windows may block registration but still support direct notifications.
  }
  return null
}

export type Remind = (id: string, signal: AbortSignal) => Promise<void>

export function usePendingReminders({ byId, stale }: ReturnType<typeof useSessionActivity>, remind?: Remind) {
  // Chat is mounted for one login. Keep its baseline through recovery and permission changes.
  const history = useRef(new Set<string>())
  const last = useRef<typeof byId | null>(null)
  useEffect(() => {
    // Recovery may briefly expose the previous snapshot before the fresh read.
    if (stale || last.current === byId) return
    const baseline = !last.current
    last.current = byId
    const seen = history.current
    const controller = new AbortController()
    const { signal } = controller
    for (const { session_id, pending } of byId.values()) {
      for (const { interaction_id } of pending) {
        const id = JSON.stringify([session_id, interaction_id])
        if (seen.has(id)) continue
        if (baseline || !remind) seen.add(id)
        else void remind(id, signal).then(() => {
          // A superseding snapshot can still contain the same valid interaction.
          if (!signal.aborted && foreground()) seen.add(id)
        })
      }
    }
    return () => controller.abort()
  }, [byId, stale, remind])
}

export function useBrowserReminders(username?: string) {
  const owner = useRef('')
  const previousOwner = useRef('')
  const [ready, setReady] = useState(false)
  const [enabled, setEnabled] = useState(false)
  const [revoked, setRevoked] = useState(false)
  const [permission, setPermission] = useState<ReturnType<typeof readPermission>>('unsupported')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')

  // Before authentication or hashing finishes, only invalidate the owner observed
  // when the request started. A late 401 must not erase a newer account's choice.
  const rememberReminderOwner = useCallback(() => {
    try {
      const saved = localStorage.getItem(key) ?? ''
      previousOwner.current = saved.slice(0, saved.indexOf(':') + 1)
    } catch {
      previousOwner.current = ''
    }
  }, [])

  const clearReminders = useCallback(() => {
    const prefix = owner.current || previousOwner.current
    try {
      if (prefix && localStorage.getItem(key)?.startsWith(prefix)) {
        localStorage.removeItem(key)
      }
    } catch {
      setError(unavailable)
    }
    owner.current = ''
    previousOwner.current = ''
  }, [])

  const refresh = useCallback(() => {
    const current = readPermission()
    setPermission(current)
    try {
      const selected = localStorage.getItem(key) === owner.current + 'on'
      setEnabled(selected && current === 'granted')
      if (selected) {
        setRevoked(current !== 'granted')
        if (current !== 'granted') localStorage.removeItem(key)
      }
      setReady(true)
    } catch {
      setReady(false)
      setEnabled(false)
      setError(unavailable)
    }
  }, [])

  useEffect(() => {
    if (!username) return
    setPermission(readPermission())
    const controller = new AbortController()
    const { signal } = controller
    async function observe(name: string) {
      try {
        // Scope the single browser preference without storing a username or login data.
        const prefix = await digest(name)
        if (signal.aborted) return
        owner.current = prefix + ':'
      } catch {
        setError('无法区分当前账号，请使用支持安全存储的浏览器。')
        return
      }
      refresh()
      window.addEventListener('storage', refresh, { signal })
      window.addEventListener('focus', refresh, { signal })
      window.addEventListener('pageshow', refresh, { signal })
      document.addEventListener('visibilitychange', refresh, { signal })
      try {
        const status = await navigator.permissions?.query({ name: 'notifications' })
        status?.addEventListener('change', refresh, { signal })
      } catch {
        // Focus and visibility events cover browsers without notification queries.
      }
    }
    void observe(username)
    return () => {
      controller.abort()
      owner.current = ''
      previousOwner.current = ''
    }
  }, [username, refresh])

  async function change(next: boolean) {
    const prefix = owner.current
    if (!prefix) return
    setBusy(true)
    setError('')
    setRevoked(false)
    try {
      if (!next) {
        if (localStorage.getItem(key) === prefix + 'on') localStorage.removeItem(key)
        return
      }
      const current = readPermission()
      if (current === 'granted') {
        localStorage.setItem(key, prefix + 'on')
        return
      }
      if (current !== 'default') return

      // A newer choice or logout in any tab supersedes this permission prompt.
      const request = prefix + crypto.randomUUID()
      localStorage.setItem(key, request)
      try {
        const result = await Notification.requestPermission()
        if (owner.current !== prefix || localStorage.getItem(key) !== request) return
        if (result === 'granted' && readPermission() === 'granted') localStorage.setItem(key, prefix + 'on')
      } finally {
        if (localStorage.getItem(key) === request) localStorage.removeItem(key)
      }
    } catch {
      setError('无法更改提醒，请检查网站设置后重试。')
    } finally {
      if (owner.current === prefix) refresh()
      setBusy(false)
    }
  }

  const remind = useCallback<Remind>(async (id, signal) => {
    const prefix = owner.current
    if (!prefix) return
    const failed = () => {
      if (!signal.aborted && owner.current === prefix) setError('本次未能发送提醒，请在会话列表查看待办。')
    }
    try {
      const marker = key + '.' + await digest(prefix + id)
      const registration = await notificationWorker(signal)
      if (signal.aborted) return
      // Serialize the check and claim across tabs. Record the attempt before
      // handing off to the browser, which cannot confirm system delivery.
      await navigator.locks.request(marker, { signal }, () => {
        if (signal.aborted || !foreground() ||
            owner.current !== prefix || localStorage.getItem(key) !== prefix + 'on' ||
            localStorage.getItem(marker) !== null) return
        if (readPermission() !== 'granted') {
          refresh()
          return
        }
        localStorage.setItem(marker, '1')
        const title = 'Clowder 有新待办'
        if (registration) return registration.showNotification(title)
        const notification = new Notification(title)
        notification.onclick = (event) => {
          event.preventDefault()
          window.open('/inbox', '_blank', 'noopener')
        }
        notification.onerror = failed
      })
    } catch {
      failed()
    }
  }, [refresh])

  const reminderSettings = (
    <Dialog
      trigger="系统提醒"
      title="系统提醒"
      description="开启后，工作台运行时只会提示「Clowder 有新待办」。浏览器无法协调多个标签页或显示通知时，请在会话列表查看待办。"
    >
      <p role="status">
        {revoked && permission !== 'granted' && '通知权限已收回，提醒已关闭。'}
        {busy ? '正在请求通知权限…' : guidance[permission]}
        {permission !== 'unsupported' && error}
      </p>
      <Switch
        label="在本浏览器开启"
        checked={enabled}
        onCheckedChange={change}
        disabled={!ready || busy || permission === 'unsupported' || permission === 'denied'}
      />
    </Dialog>
  )
  return { reminderSettings, rememberReminderOwner, clearReminders, remind: enabled ? remind : undefined }
}
