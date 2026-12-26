import { useCallback, useLayoutEffect, useRef, useState } from 'react'

type Outcome = 'ready' | 'behind' | 'failed'
type Phase = Outcome | 'stale' | 'checking'

// Each mounted login owns one coordinator. A fresh controller identifies a
// selection and a single pass, even when the user switches A → B → A.
export function useChatRecovery(
  selectionEpoch: number,
  connection: 'connecting' | 'connected' | 'reconnecting',
  handshakeFailures: number,
  revalidate: ((signal: AbortSignal) => Promise<boolean>) | undefined,
  invalidate: () => void,
  refresh: () => Promise<Outcome>,
) {
  const [phase, setPhase] = useState<Phase>('ready')
  const [accountReady, setAccountReady] = useState(true)
  const blocked = useRef(false)
  const current = useRef<AbortController | null>(null)
  const changed = useRef(false)
  const channel = useRef(connection)
  const offline = useRef(navigator.onLine === false)

  const suspend = useCallback(() => {
    current.current?.abort()
    current.current = null
    invalidate()
    blocked.current = true
    setAccountReady(false)
    setPhase('stale')
  }, [invalidate])

  const recover = useCallback(async () => {
    if (!revalidate || current.current || offline.current || document.hidden) return
    const controller = new AbortController()
    current.current = controller
    invalidate()
    blocked.current = true
    setAccountReady(false)
    setPhase('checking')
    let verified = false
    let result: Outcome = 'failed'
    try {
      if (!(await revalidate(controller.signal)) || controller.signal.aborted) return
      verified = true
      changed.current = false
      let outcome = await refresh()
      if (outcome === 'failed' || controller.signal.aborted) return
      if (outcome === 'behind' || changed.current) {
        changed.current = false
        outcome = await refresh()
      }
      result = outcome === 'ready' && changed.current ? 'behind' : outcome
    } catch {
      result = 'failed'
    } finally {
      if (current.current === controller) {
        current.current = null
        const next = result === 'ready' && channel.current === 'reconnecting' ? 'stale' : result
        blocked.current = next !== 'ready'
        // A detail failure blocks writes but does not invalidate the login
        // and environment checks that finished in this same recovery pass.
        setAccountReady(verified && channel.current !== 'reconnecting')
        setPhase(next)
      }
    }
  }, [revalidate, invalidate, refresh])

  useLayoutEffect(() => {
    if (!revalidate) return
    const previous = channel.current
    channel.current = connection
    if (connection === 'reconnecting') suspend()
    else if (previous === 'reconnecting') void recover()
  }, [connection, revalidate, recover, suspend])

  const previousFailures = useRef(handshakeFailures)
  useLayoutEffect(() => {
    if (handshakeFailures === previousFailures.current) return
    previousFailures.current = handshakeFailures
    void recover()
  }, [handshakeFailures, recover])

  useLayoutEffect(() => {
    if (!revalidate) return
    const visibility = () => document.hidden ? suspend() : void recover()
    const disconnected = () => {
      offline.current = true
      suspend()
    }
    const connected = () => {
      offline.current = false
      void recover()
    }
    if (document.hidden || offline.current) suspend()
    else if (blocked.current) void recover()
    window.addEventListener('pagehide', suspend)
    window.addEventListener('offline', disconnected)
    window.addEventListener('pageshow', recover)
    window.addEventListener('online', connected)
    document.addEventListener('visibilitychange', visibility)
    return () => {
      current.current?.abort()
      current.current = null
      window.removeEventListener('pagehide', suspend)
      window.removeEventListener('offline', disconnected)
      window.removeEventListener('pageshow', recover)
      window.removeEventListener('online', connected)
      document.removeEventListener('visibilitychange', visibility)
    }
  }, [selectionEpoch, revalidate, recover, suspend])

  function deferRefresh() {
    if (!blocked.current) return false
    changed.current = true
    return true
  }

  return { phase, accountReady, blocked, deferRefresh, recover }
}
