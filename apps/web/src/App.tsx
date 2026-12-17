import { useCallback, useEffect, useState, type FormEvent } from 'react'
import { Badge, Button, Empty, Input, Switch, useDocumentTheme } from '@clowder/ui'
import styles from './App.module.css'

interface Account {
  username: string
}

interface Environment {
  id: string
  name: string
}

export interface AppLocation {
  protocol: string
  host: string
}

type Phase = 'checking' | 'unavailable' | 'login' | 'ready'
type Connection = 'connecting' | 'connected' | 'reconnecting'

const CONNECTION_LABEL: Record<Connection, string> = {
  connecting: '正在连接实时通道…',
  connected: '实时连接正常',
  reconnecting: '实时连接已断开，正在重连…',
}

const SYSTEM_FAULT = '服务暂时不可用，请稍后重试。'
const ENVIRONMENT_FAULT = '服务暂时不可用，无法加载运行环境，请稍后重试。'
const LOGOUT_FAULT = '服务暂时不可用，退出失败，请稍后重试。'
const CONNECTION_ERROR = '无法连接服务器，请确认服务已启动且网络连接正常'
const SESSION_EXPIRED = '登录已失效，请重新登录'

function websocketUrl(location: AppLocation) {
  // The formal entry only ever connects over TLS.
  return 'wss://' + location.host + '/api/ws'
}

function parseEnvironments(value: unknown): Environment[] {
  if (!value || typeof value !== 'object' || !Array.isArray((value as { environments?: unknown }).environments)) {
    return []
  }
  return (value as { environments: unknown[] }).environments.flatMap((entry) => {
    if (!entry || typeof entry !== 'object') return []
    const item = entry as { id?: unknown; name?: unknown }
    if (typeof item.id !== 'string' || typeof item.name !== 'string') return []
    return [{ id: item.id, name: item.name }]
  })
}

function Brand() {
  return (
    <div className={styles.brand}>
      <svg width="30" height="30" viewBox="0 0 32 32" fill="currentColor" aria-hidden="true">
        <path d="M3 5q0-3 3-1l6 4h8l6-4q3-2 3 1v14q0 10-13 10T3 19Z" />
        <path
          d="M11 16v3m10-3v3"
          stroke="var(--surface)"
          strokeWidth="3"
          strokeLinecap="round"
        />
      </svg>
      Clowder
    </div>
  )
}

function HttpsRequired() {
  return (
    <div className={styles.page}>
      <header className={styles.bar}>
        <Brand />
      </header>
      <main className={styles.content}>
        <div className={styles.eyebrow}>Web 工作台</div>
        <h1>请通过可信 HTTPS 打开 Clowder</h1>
        <p>
          当前地址不使用 HTTPS。请改用由可信证书保护的 https:// 地址访问；Clowder 不会在明文连接上显示登录表单，也不会发送账号、密码或实时连接请求。
        </p>
      </main>
    </div>
  )
}

export function App({ location = window.location }: { location?: AppLocation } = {}) {
  if (location.protocol !== 'https:') {
    return <HttpsRequired />
  }
  return <SecureApp location={location} />
}

function SecureApp({ location }: { location: AppLocation }) {
  const [dark, setDark] = useState(false)
  const [phase, setPhase] = useState<Phase>('checking')
  const [sessionCheck, setSessionCheck] = useState(0)
  const [faultMessage, setFaultMessage] = useState(SYSTEM_FAULT)
  const [account, setAccount] = useState<Account | null>(null)
  const [csrfToken, setCsrfToken] = useState('')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [submitting, setSubmitting] = useState(false)
  const [loginError, setLoginError] = useState('')
  const [notice, setNotice] = useState('')
  const [environments, setEnvironments] = useState<Environment[] | null>(null)
  const [environmentError, setEnvironmentError] = useState('')
  const [reloadEnvironments, setReloadEnvironments] = useState(0)
  const [connection, setConnection] = useState<Connection>('connecting')
  const [loggingOut, setLoggingOut] = useState(false)
  const [logoutError, setLogoutError] = useState('')

  useDocumentTheme(dark ? 'dark' : 'light')

  const expireSession = useCallback(() => {
    setPhase('login')
    setAccount(null)
    setCsrfToken('')
    setEnvironments(null)
    setEnvironmentError('')
    setConnection('connecting')
    setLogoutError('')
    setNotice(SESSION_EXPIRED)
  }, [])

  useEffect(() => {
    let cancelled = false
    async function checkSession() {
      try {
        const response = await fetch('/api/auth/session', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.ok) {
          const data = (await response.json()) as {
            account?: { username?: unknown }
            csrf_token?: unknown
          }
          if (cancelled) return
          if (typeof data.account?.username === 'string' && typeof data.csrf_token === 'string') {
            setAccount({ username: data.account.username })
            setCsrfToken(data.csrf_token)
            setFaultMessage(SYSTEM_FAULT)
            setNotice('')
            setPhase('ready')
            return
          }
          setFaultMessage(SYSTEM_FAULT)
          setPhase('unavailable')
          return
        }
        if (response.status === 401) {
          setFaultMessage(SYSTEM_FAULT)
          setPhase('login')
          return
        }
        setFaultMessage(SYSTEM_FAULT)
        setPhase('unavailable')
      } catch {
        if (cancelled) return
        setFaultMessage(SYSTEM_FAULT)
        setPhase('unavailable')
      }
    }
    void checkSession()
    return () => {
      cancelled = true
    }
  }, [sessionCheck])

  useEffect(() => {
    if (phase !== 'ready' || !account) return
    let cancelled = false
    setEnvironments(null)
    setEnvironmentError('')
    async function loadEnvironments() {
      try {
        const response = await fetch('/api/environments', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          expireSession()
          return
        }
        if (!response.ok) {
          setEnvironmentError(ENVIRONMENT_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (cancelled) return
        setEnvironments(parseEnvironments(data))
      } catch {
        if (cancelled) return
        setEnvironmentError(ENVIRONMENT_FAULT)
      }
    }
    void loadEnvironments()
    return () => {
      cancelled = true
    }
  }, [phase, account, reloadEnvironments, expireSession])

  useEffect(() => {
    if (phase !== 'ready' || !account) return
    let disposed = false
    let retryTimer: number | undefined
    let socket: WebSocket | null = null

    function connect() {
      if (disposed) return
      const next = new WebSocket(websocketUrl(location))
      socket = next
      next.onopen = () => {
        if (!disposed) setConnection('connected')
      }
      next.onclose = (event) => {
        if (disposed) return
        if (event.code === 4401) {
          disposed = true
          expireSession()
          return
        }
        // 1011 and other close codes are transient transport/server faults: keep the
        // session and reconnect, only expiring when the session endpoint reports 401.
        setConnection('reconnecting')
        retryTimer = window.setTimeout(async () => {
          if (disposed) return
          try {
            const response = await fetch('/api/auth/session', { credentials: 'same-origin' })
            if (disposed) return
            if (response.status === 401) {
              disposed = true
              expireSession()
              return
            }
          } catch {
            // The server may still be unreachable; retry the WebSocket below.
          }
          if (!disposed) connect()
        }, 1000)
      }
      next.onerror = () => {
        // Browsers deliver a close event after an error; reconnect is handled there.
      }
    }

    connect()
    return () => {
      disposed = true
      if (retryTimer !== undefined) window.clearTimeout(retryTimer)
      if (socket) {
        socket.onopen = null
        socket.onmessage = null
        socket.onclose = null
        socket.onerror = null
        socket.close()
      }
    }
  }, [phase, account, expireSession, location])

  async function handleLogin(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setSubmitting(true)
    setLoginError('')
    setNotice('')
    try {
      const response = await fetch('/api/auth/login', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username, password }),
      })
      if (response.ok) {
        const data = (await response.json()) as {
          account?: { username?: unknown }
          csrf_token?: unknown
        }
        setPassword('')
        setAccount({
          username:
            typeof data.account?.username === 'string' ? data.account.username : username,
        })
        setCsrfToken(typeof data.csrf_token === 'string' ? data.csrf_token : '')
        setConnection('connecting')
        setLogoutError('')
        setPhase('ready')
        return
      }
      if (response.status === 401) {
        setLoginError('账号或密码不正确')
      } else if (response.status === 429) {
        setLoginError('尝试次数过多，请稍后再试')
      } else {
        setLoginError('服务暂时不可用，登录失败，请稍后重试。')
      }
      setPassword('')
    } catch {
      setLoginError(CONNECTION_ERROR)
      setPassword('')
    } finally {
      setSubmitting(false)
    }
  }

  async function handleLogout() {
    setLoggingOut(true)
    setLogoutError('')
    try {
      const response = await fetch('/api/auth/logout', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (response.ok || response.status === 401) {
        setPhase('login')
        setAccount(null)
        setCsrfToken('')
        setEnvironments(null)
        setEnvironmentError('')
        setConnection('connecting')
        setNotice('已退出登录')
      } else {
        setLogoutError(LOGOUT_FAULT)
      }
    } catch {
      setLogoutError(LOGOUT_FAULT)
    } finally {
      setLoggingOut(false)
    }
  }

  function retrySessionCheck() {
    setFaultMessage(SYSTEM_FAULT)
    setPhase('checking')
    setSessionCheck((value) => value + 1)
  }

  if (phase === 'checking') {
    return (
      <div className={styles.page}>
        <header className={styles.bar}>
          <Brand />
          <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
        </header>
        <main className={styles.content}>
          <p className={styles.note}>正在检查登录状态…</p>
        </main>
      </div>
    )
  }

  if (phase === 'unavailable') {
    return (
      <div className={styles.page}>
        <header className={styles.bar}>
          <Brand />
          <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
        </header>
        <main className={styles.content}>
          <div className={styles.eyebrow}>Web 工作台</div>
          <h1>无法连接 Clowder</h1>
          <p role="alert" className={styles.error}>
            {faultMessage}
          </p>
          <Button onClick={retrySessionCheck}>重试</Button>
        </main>
      </div>
    )
  }

  if (phase === 'login' || !account) {
    return (
      <div className={styles.page}>
        <header className={styles.bar}>
          <Brand />
          <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
        </header>
        <main className={styles.content}>
          <div className={styles.eyebrow}>Web 工作台</div>
          <h1>登录 Clowder</h1>
          <p>使用本机初始化的账号登录。密码只在本次请求中发送给已配置 HTTPS 的中心服务。</p>
          <div className={styles.panel}>
            {notice && (
              <p role="status" className={styles.notice}>
                {notice}
              </p>
            )}
            <form className={styles.form} onSubmit={handleLogin}>
              <Input
                label="账号"
                name="username"
                autoComplete="username"
                value={username}
                onChange={(event) => setUsername(event.target.value)}
                disabled={submitting}
              />
              <Input
                label="密码"
                name="password"
                type="password"
                autoComplete="current-password"
                value={password}
                onChange={(event) => setPassword(event.target.value)}
                disabled={submitting}
              />
              {loginError && (
                <p role="alert" className={styles.error}>
                  {loginError}
                </p>
              )}
              <Button type="submit" variant="primary" busy={submitting}>
                登录
              </Button>
            </form>
          </div>
        </main>
      </div>
    )
  }

  const connectionTone =
    connection === 'connected' ? 'success' : connection === 'reconnecting' ? 'warning' : 'neutral'

  return (
    <div className={styles.page}>
      <header className={styles.bar}>
        <Brand />
        <div className={styles.accountBar}>
          <span className={styles.username}>{account.username}</span>
          <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
          <Button onClick={handleLogout} busy={loggingOut}>
            退出登录
          </Button>
        </div>
      </header>
      <main className={styles.content}>
        <div className={styles.eyebrow}>Web 工作台</div>
        <h1>运行环境</h1>
        <p>每个运行环境对应一台设备和该设备上的一个系统账号。</p>
        <section className={styles.panel} aria-label="运行环境">
          <div className={styles.statusRow}>
            <span>实时连接</span>
            <span role="status" className={styles.connection} data-state={connection}>
              <Badge tone={connectionTone}>{CONNECTION_LABEL[connection]}</Badge>
            </span>
          </div>
          {logoutError && (
            <p role="alert" className={styles.error}>
              {logoutError}
            </p>
          )}
          {environmentError ? (
            <div className={styles.environmentError}>
              <p role="alert" className={styles.error}>
                {environmentError}
              </p>
              <Button onClick={() => setReloadEnvironments((value) => value + 1)}>重试</Button>
            </div>
          ) : environments === null ? (
            <p className={styles.note}>正在加载运行环境…</p>
          ) : environments.length === 0 ? (
            <Empty title="暂无运行环境">
              <span>还没有运行环境接入。后续可在这里连接 Daemon。</span>
            </Empty>
          ) : (
            <ul className={styles.environments}>
              {environments.map((environment) => (
                <li key={environment.id}>
                  <strong>{environment.name}</strong>
                  <code>{environment.id}</code>
                </li>
              ))}
            </ul>
          )}
        </section>
        <p className={styles.note}>当前登录账号：{account.username}。连接状态会随服务端会话变化更新。</p>
      </main>
    </div>
  )
}
