import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent, type ReactNode, type Ref } from 'react'
import { AlertDialog, Badge, Button, Empty, Input, Switch, useDocumentTheme } from '@clowder/ui'
import { Bot, BookOpenCheck, KeyRound, MessagesSquare, Server, Wifi, WifiOff } from 'lucide-react'
import { Chat, type BotChatEntry, type BotChatSelection, type ChatEventMessage } from './Chat'
import { useFileDraftGuard } from './FileDraft'
import { useNarrowLayout } from './ChatNavigation'
import { TargetSelection, type ChatTarget } from './TargetSelection'
import type { PatchIndex } from './DevelopmentPatch'
import { TicketPreview } from './TicketPreview'
import { TokenManagement } from './TokenManagement'
import { BotManagement } from './BotManagement'
import { BotSessionPicker } from './BotSessionPicker'
import { DeviceConfirmation } from './DeviceConfirmation'
import { useBrowserReminders } from './BrowserReminders'
import { parseRoute, ROUTE_PATHS, type AppRoute } from './routes'
import { checkLanWeb, lanAddress } from './lanWeb'
import styles from './App.module.css'

interface Account {
  username: string
  trial?: { batch?: number[]; repo: string; revision: string; binding: boolean; creation: boolean; release: boolean; sandbox: boolean; publicRead: boolean; development: boolean; patch: boolean }
}

function ticketTrial(value: unknown) {
  if (isRecord(value) && typeof value.repo === 'string' && value.repo &&
      typeof value.revision === 'string' && value.revision) {
    const batch = Array.isArray(value.batch_v1) && value.batch_v1.length && value.batch_v1.every(Number.isSafeInteger)
      ? value.batch_v1 as number[] : undefined
    return { batch, publicRead: value.public_read_v1 === true, repo: value.repo, revision: value.revision, development: value.development_v1 === true,
      patch: value.development_patch_v1 === true && value.development_v1 === true,
      release: value.worktree_release_v1 === true && value.task_worktree_v1 === true,
      creation: value.task_worktree_v1 === true, binding: value.binding === true, sandbox: value.sandbox === true }
  }
}

type EnvironmentStatus = 'online' | 'offline' | 'revoked'

interface Environment {
  id: string
  name: string
  device_name: string
  system_account: string
  status: EnvironmentStatus
  schedulable: boolean
  connection_generation: number | null
}

type InvitationStatus =
  | 'pending'
  | 'claimed'
  | 'approved'
  | 'consumed'
  | 'rejected'
  | 'expired'

interface Invitation {
  id: string
  status: InvitationStatus
  device_name: string | null
  system_account: string | null
  created_at: number
  expires_at: number
  environment_id: string | null
}

interface CreatedInvitation {
  id: string
  code: string
  expires_at: number
}

export interface AppLocation {
  protocol: string
  host: string
  pathname?: string
}

type Phase = 'checking' | 'unavailable' | 'login' | 'ready'
type Connection = 'connecting' | 'connected' | 'reconnecting'

const CONNECTION_LABEL: Record<Connection, string> = {
  connecting: '正在连接实时通道…',
  connected: '实时连接正常',
  reconnecting: '实时连接已断开，正在重连…',
}

const ENVIRONMENT_STATUS_LABEL: Record<EnvironmentStatus, string> = {
  online: '在线',
  offline: '离线',
  revoked: '已撤销',
}

const ENVIRONMENT_STATUS_TONE: Record<EnvironmentStatus, 'success' | 'warning' | 'danger'> = {
  online: 'success',
  offline: 'warning',
  revoked: 'danger',
}

const INVITATION_STATUS_LABEL: Record<InvitationStatus, string> = {
  pending: '等待 Daemon 接入',
  claimed: '待核对确认',
  approved: '已批准，等待 Daemon 完成接入',
  consumed: '已完成',
  rejected: '已拒绝',
  expired: '已过期',
}

const INVITATION_STATUS_TONE: Record<
  InvitationStatus,
  'neutral' | 'accent' | 'success' | 'warning' | 'danger'
> = {
  pending: 'neutral',
  claimed: 'accent',
  approved: 'warning',
  consumed: 'success',
  rejected: 'danger',
  expired: 'neutral',
}

const SYSTEM_FAULT = '服务暂时不可用，请稍后重试。'
const ENVIRONMENT_FAULT = '服务暂时不可用，无法加载运行环境，请稍后重试。'
const INVITATION_LOAD_FAULT = '服务暂时不可用，无法加载配对邀请，请稍后重试。'
const INVITATION_CREATE_FAULT = '服务暂时不可用，创建接入邀请失败，请稍后重试。'
const INVITATION_ACTION_FAULT = '服务暂时不可用，处理配对邀请失败，请稍后重试。'
const INVITATION_UNAVAILABLE = '邀请已失效、已被处理或已过期，请刷新后重试。'
const REVOKE_FAULT = '服务暂时不可用，撤销运行环境失败，请稍后重试。'
const ENVIRONMENT_NOT_FOUND = '运行环境不存在或已被移除，请刷新后重试。'
const LOGOUT_FAULT = '服务暂时不可用，退出失败，请稍后重试。'
const CONNECTION_ERROR = '无法连接服务器，请确认服务已启动且网络连接正常'
const SESSION_EXPIRED = '登录已失效，请重新登录'

function websocketUrl(location: AppLocation) {
  return (location.protocol === 'http:' ? 'ws://' : 'wss://') + location.host + '/api/ws'
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function parseEnvironmentStatus(value: unknown): EnvironmentStatus {
  return value === 'online' || value === 'revoked' ? value : 'offline'
}

function parseEnvironmentList(value: unknown): Environment[] {
  if (!isRecord(value) || !Array.isArray(value.environments)) return []
  return value.environments.flatMap((entry) => {
    if (!isRecord(entry)) return []
    if (typeof entry.id !== 'string' || typeof entry.name !== 'string') return []
    const status = parseEnvironmentStatus(entry.status)
    const deviceName = typeof entry.device_name === 'string' ? entry.device_name : entry.name
    const systemAccount = typeof entry.system_account === 'string' ? entry.system_account : ''
    return [
      {
        id: entry.id,
        name: entry.name,
        device_name: deviceName,
        system_account: systemAccount,
        status,
        schedulable: status === 'online' && entry.schedulable === true,
        connection_generation:
          typeof entry.connection_generation === 'number' ? entry.connection_generation : null,
      },
    ]
  })
}

function parseInvitationStatus(value: unknown): InvitationStatus | null {
  switch (value) {
    case 'pending':
    case 'claimed':
    case 'approved':
    case 'consumed':
    case 'rejected':
    case 'expired':
      return value
    default:
      return null
  }
}

function parseInvitationList(value: unknown): Invitation[] {
  if (!isRecord(value) || !Array.isArray(value.invitations)) return []
  return value.invitations.flatMap((entry) => {
    if (!isRecord(entry) || typeof entry.id !== 'string') return []
    const status = parseInvitationStatus(entry.status)
    if (!status) return []
    return [
      {
        id: entry.id,
        status,
        device_name: typeof entry.device_name === 'string' ? entry.device_name : null,
        system_account: typeof entry.system_account === 'string' ? entry.system_account : null,
        created_at: typeof entry.created_at === 'number' ? entry.created_at : 0,
        expires_at: typeof entry.expires_at === 'number' ? entry.expires_at : 0,
        environment_id: typeof entry.environment_id === 'string' ? entry.environment_id : null,
      },
    ]
  })
}

function parseCreatedInvitation(value: unknown): CreatedInvitation | null {
  if (!isRecord(value) || typeof value.code !== 'string') return null
  const invitation = value.invitation
  if (!isRecord(invitation) || typeof invitation.id !== 'string') return null
  return {
    id: invitation.id,
    code: value.code,
    expires_at: typeof invitation.expires_at === 'number' ? invitation.expires_at : 0,
  }
}

function pairingHint(invitations: Invitation[] | null) {
  if (invitations?.some((item) => item.status === 'claimed')) {
    return '设备已认领邀请。请核对设备名与系统账号，确认相符后再批准。'
  }
  if (invitations?.some((item) => item.status === 'approved')) {
    return '已批准，设备尚未上线。请等目标设备完成配对，再启动 Daemon。'
  }
  if (invitations?.some((item) => item.status === 'pending')) {
    return '等待目标设备认领。请用目标系统账号运行配对命令。'
  }
  return '先配对一台设备，接入要运行 Agent 的系统账号。'
}

function PairingGuide({ server, expanded }: { server: string; expanded: boolean }) {
  const command = String.raw`set +x
read -r -p '安装根绝对路径 ' CLOWDER
{ read -rs -p '邀请代码 ' invite && printf '%s\n' "$invite"; } | \
  "$CLOWDER/bin/clowder-daemon" pair \
    --server '${server.replaceAll("'", "'\\''")}' \
    --ca-cert "$HOME/clowder-self/ca.pem" \
    --device "$(hostname)" --account "$(id -un)" \
    --state-dir "$HOME/clowder-self/daemon-state"`

  return (
    <details className={styles.pairingGuide} open={expanded}>
      <summary>在目标设备上配对 · Linux / Bash</summary>
      <p>服务地址 <code>{server}</code>。请确认目标设备能通过此地址访问服务，并信任对应的 CA。</p>
      <p>在目标设备上用运行工具的系统账号打开终端。核对路径后运行示例，只在提示时输入一次性邀请代码。</p>
      <pre aria-label="配对命令示例"><code>{command}</code></pre>
    </details>
  )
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
          此页未启用登录和实时连接。请使用受可信证书保护的 https:// 地址访问。
        </p>
      </main>
    </div>
  )
}

export function App({ location = window.location }: { location?: AppLocation } = {}) {
  const key = location.protocol + '//' + location.host
  if (location.protocol === 'https:') return <Workspace key={key} location={location} pairingServer={key} />
  if (location.protocol !== 'http:' || !lanAddress(location.host)) return <HttpsRequired />
  return <LanEntry key={key} location={location} />
}

function LanEntry({ location }: { location: AppLocation }) {
  const [phase, setPhase] = useState<'confirm' | 'checking' | 'failed' | 'cancelled'>('confirm')
  const [server, setServer] = useState<string | null>()
  useEffect(() => {
    if (phase !== 'checking') return
    const controller = new AbortController()
    const { signal } = controller
    void checkLanWeb(location.host, signal).then(
      result => { if (!signal.aborted) setServer(result) },
      () => { if (!signal.aborted) setPhase('failed') },
    )
    return () => controller.abort()
  }, [phase, location.host])

  if (phase === 'cancelled') return <HttpsRequired />
  if (server !== undefined) return <Workspace location={location} pairingServer={server} />
  return (
    <div className={styles.page}>
      <header className={styles.bar}><Brand /></header>
      <main className={styles.content}>
        <div className={styles.eyebrow}>局域网 · {location.host}</div>
        <h1>当前连接未加密</h1>
        <p>同网的人可能看到或篡改你的密码、登录会话和工作数据。只在你信任的局域网内继续。</p>
        {phase === 'failed' && <p role="alert">无法确认服务已开启局域网访问，请核对地址或改用 HTTPS。</p>}
        <div className={styles.rowActions}>
          <Button variant="primary" busy={phase === 'checking'} onClick={() => setPhase('checking')}>
            {phase === 'checking' ? '正在核对服务…' : '了解风险，继续'}
          </Button>
          <Button onClick={() => setPhase('cancelled')}>取消</Button>
        </div>
      </main>
    </div>
  )
}

interface Entry {
  location: AppLocation
  pairingServer: string | null
}

function Workspace({ location, pairingServer }: Entry) {
  const [login, setLogin] = useState({ epoch: 0, notice: '' })
  const [dark, setDark] = useState(false)
  // Remount all private state together. Late callbacks belong to the old login.
  const endLogin = useCallback((notice: string) => {
    setLogin((current) => current === login ? { epoch: login.epoch + 1, notice } : current)
  }, [login])
  return (
    <Workbench
      pairingServer={pairingServer}
      key={login.epoch}
      location={location}
      initialNotice={login.notice}
      endLogin={endLogin}
      dark={dark}
      setDark={setDark}
    />
  )
}

function AccountActions({ chat, notice, triggerRef, children }: {
  triggerRef: Ref<HTMLButtonElement>
  chat: boolean
  notice: string
  children: ReactNode
}) {
  const narrow = useNarrowLayout()
  const compact = chat && narrow
  const [expanded, setExpanded] = useState(false)
  useEffect(() => setExpanded(false), [compact])

  return (
    <>
      {compact && (
        <Button ref={triggerRef} aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
          管理
          {notice && <span className={styles.warning}>{notice}</span>}
        </Button>
      )}
      {(!compact || expanded) && (
        <div className={styles.accountBar}>
          {children}
          {chat && !compact && notice && <span className={styles.warning}>{notice}</span>}
        </div>
      )}
    </>
  )
}

function Workbench({ location, pairingServer, initialNotice, endLogin, dark, setDark }: Entry & {
  initialNotice: string
  endLogin: (notice: string) => void
  dark: boolean
  setDark: (dark: boolean) => void
}) {
  const http = location.protocol === 'http:'
  const [requestedRoute, setRoute] = useState<AppRoute>(() =>
    initialNotice ? 'chat' : parseRoute(location.pathname ?? window.location.pathname),
  )
  const [account, setAccount] = useState<Account | null>(null)
  const [patchIndex, setPatchIndex] = useState<(PatchIndex & { revision: string }) | null>(null)
  const trial = http ? undefined : account?.trial
  const route = (http && (requestedRoute === 'tokens' || requestedRoute === 'device')) ||
    (!trial && requestedRoute === 'ticket') ? 'chat' : requestedRoute
  const [managing, setManaging] = useState(false)
  const pairingPanel = useRef<HTMLElement>(null)
  const pairingSource = useRef<HTMLButtonElement>(null)
  const managementTrigger = useRef<HTMLButtonElement>(null)
  const returnSource = useRef<HTMLButtonElement>(null)

  function rememberReturn(button: HTMLButtonElement) {
    returnSource.current = document.activeElement === button ? button : null
  }

  useLayoutEffect(() => {
    const source = returnSource.current
    returnSource.current = null
    if (pairingSource.current) {
      if (managing) {
        pairingPanel.current?.focus()
        return
      }
      if (source && pairingSource.current.isConnected) pairingSource.current.focus()
      pairingSource.current = null
    }
    if (source && !source.isConnected && document.activeElement === document.body) {
      managementTrigger.current?.focus({ preventScroll: true })
    }
  }, [route, managing])

  const [phase, setPhase] = useState<Phase>(initialNotice ? 'login' : 'checking')
  const [sessionCheck, setSessionCheck] = useState(0)
  const [faultMessage, setFaultMessage] = useState(SYSTEM_FAULT)
  const [csrfToken, setCsrfToken] = useState('')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [submitting, setSubmitting] = useState(false)
  const [loginError, setLoginError] = useState('')
  const [notice, setNotice] = useState(initialNotice)
  const [environments, setEnvironments] = useState<Environment[] | null>(null)
  const [environmentError, setEnvironmentError] = useState('')
  const [environmentActionError, setEnvironmentActionError] = useState('')
  const [reloadEnvironments, setReloadEnvironments] = useState(0)
  const [invitations, setInvitations] = useState<Invitation[] | null>(null)
  const [invitationError, setInvitationError] = useState('')
  const [invitationActionError, setInvitationActionError] = useState('')
  const [reloadInvitations, setReloadInvitations] = useState(0)
  const [createdInvitation, setCreatedInvitation] = useState<CreatedInvitation | null>(null)
  const [creatingInvitation, setCreatingInvitation] = useState(false)
  const [invitationActionBusy, setInvitationActionBusy] = useState<string | null>(null)
  const [revokingId, setRevokingId] = useState<string | null>(null)
  const [connection, setConnection] = useState<Connection>('connecting')
  const [chatTarget, setChatTarget] = useState<ChatTarget | null>(null)
  const [botEntry, setBotEntry] = useState<BotChatEntry>({ mode: 'normal' })
  const [chatEvents, setChatEvents] = useState<ChatEventMessage[]>([])
  const chatEventNonce = useRef(0)
  const [chatResync, setChatResync] = useState(0)
  const [handshakeFailures, setHandshakeFailures] = useState(0)
  const consumeChatEvents = useCallback((throughNonce: number) => {
    setChatEvents((current) => {
      if (current.length === 0) return current
      const next = current.filter((item) => item.nonce > throughNonce)
      return next.length === current.length ? current : next
    })
  }, [])
  const { guard, canLeave } = useFileDraftGuard()
  const [loggingOut, setLoggingOut] = useState(false)
  const [logoutError, setLogoutError] = useState('')
  // Incremented whenever the realtime channel delivers a directory snapshot.
  // A REST request that started before a newer WSS update must be discarded.
  const directoryEpoch = useRef(0)
  const environmentRead = useRef(0)

  useEffect(() => {
    if (createdInvitation && invitations?.some(
      (item) => item.id === createdInvitation.id && item.status !== 'pending',
    )) {
      setCreatedInvitation(null)
    }
  }, [createdInvitation, invitations])

  useDocumentTheme(dark ? 'dark' : 'light')

  const navigate = useCallback((next: AppRoute, nextManaging = false) => {
    setRoute(next)
    const managingForEntry = next === 'chat' && nextManaging
    setManaging(managingForEntry)
    const path = ROUTE_PATHS[next]
    const state = { managing: managingForEntry }
    if (window.location.pathname !== path) {
      window.history.pushState(state, '', path)
    } else {
      window.history.replaceState(state, '', path)
    }
  }, [])

  useEffect(() => {
    function handlePopState(event: PopStateEvent) {
      const next = parseRoute(window.location.pathname)
      setRoute(next)
      setManaging(next === 'chat' && isRecord(event.state) && event.state.managing === true)
    }
    window.addEventListener('popstate', handlePopState)
    return () => window.removeEventListener('popstate', handlePopState)
  }, [])

  const { reminderSettings, rememberReminderOwner, clearReminders, remind } = useBrowserReminders(http ? undefined : account?.username)
  const expireSession = useCallback(() => {
    clearReminders()
    endLogin(SESSION_EXPIRED)
  }, [clearReminders, endLogin])

  // The Bot entry replaces the normal target selection. A previously validated
  // target is dropped on entry so a stale selection can neither bypass the
  // explicit Bot choice nor leak into the Bot payload (which never carries
  // target fields).
  const changeBotEntry = useCallback((next: BotChatEntry) => {
    setBotEntry(next)
    if (next.mode !== 'normal') setChatTarget(null)
  }, [])

  const changeBotSelection = useCallback((selection: BotChatSelection | null) => {
    setBotEntry(selection ? { mode: 'ready', selection } : { mode: 'picking' })
  }, [])

  useEffect(() => {
    if (initialNotice) {
      window.history.replaceState({ managing: false }, '', ROUTE_PATHS.chat)
      return
    }
    let cancelled = false
    async function checkSession() {
      rememberReminderOwner()
      try {
        const response = await fetch('/api/auth/session', { credentials: 'same-origin', redirect: 'error' })
        if (cancelled) return
        if (response.ok) {
          const data = (await response.json()) as {
            account?: { username?: unknown; ticket_trial?: unknown }
            csrf_token?: unknown
          }
          if (cancelled) return
          if (typeof data.account?.username === 'string' && typeof data.csrf_token === 'string') {
            setAccount({ username: data.account.username, trial: ticketTrial(data.account.ticket_trial) })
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
          clearReminders()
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
  }, [sessionCheck, initialNotice, rememberReminderOwner, clearReminders])

  useEffect(() => {
    if (phase !== 'ready' || !account) return
    let cancelled = false
    const requestEpoch = directoryEpoch.current
    const read = ++environmentRead.current
    const superseded = () =>
      cancelled || directoryEpoch.current !== requestEpoch || environmentRead.current !== read
    setEnvironments(null)
    setEnvironmentError('')
    async function loadEnvironments() {
      try {
        const response = await fetch('/api/environments', { credentials: 'same-origin' })
        if (superseded()) return
        if (response.status === 401) {
          expireSession()
          return
        }
        if (!response.ok) {
          setEnvironmentError(ENVIRONMENT_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (superseded()) return
        setEnvironments(parseEnvironmentList(data))
      } catch {
        if (superseded()) return
        setEnvironmentError(ENVIRONMENT_FAULT)
      }
    }
    void loadEnvironments()
    return () => {
      cancelled = true
    }
  }, [phase, account, reloadEnvironments, expireSession])

  const verifyLogin = useCallback(async (signal: AbortSignal, expected?: Account['trial']) => {
    const options = { credentials: 'same-origin', redirect: 'error', signal } as const
    const response = await fetch('/api/auth/session', options)
    signal.throwIfAborted()
    if (response.status === 401) {
      expireSession()
      return false
    }
    if (!response.ok) return false
    const session: unknown = await response.json()
    signal.throwIfAborted()
    if (!isRecord(session) || !isRecord(session.account) ||
        typeof session.account.username !== 'string' || typeof session.csrf_token !== 'string') return false
    if (session.account.username !== account?.username || session.csrf_token !== csrfToken) {
      expireSession()
      return false
    }
    const current = ticketTrial(session.account.ticket_trial)
    return !expected || (current?.repo === expected.repo && current.revision === expected.revision && current.publicRead === expected.publicRead &&
      JSON.stringify(current.batch) === JSON.stringify(expected.batch) && current.creation === expected.creation && current.release === expected.release && current.binding === expected.binding && current.sandbox === expected.sandbox && current.development === expected.development && current.patch === expected.patch)
  }, [account, csrfToken, expireSession])

  const verifyTrial = useCallback((signal: AbortSignal) => verifyLogin(signal, trial), [verifyLogin, trial])

  const revalidate = useCallback(async (signal: AbortSignal) => {
    if (!await verifyLogin(signal)) return false
    const options = { credentials: 'same-origin', redirect: 'error', signal } as const
    const epoch = directoryEpoch.current
    const read = ++environmentRead.current
    const directory = await fetch('/api/environments', options)
    signal.throwIfAborted()
    if (directory.status === 401) {
      expireSession()
      return false
    }
    if (epoch !== directoryEpoch.current) return true
    if (read !== environmentRead.current) return false
    if (!directory.ok) return false
    const data: unknown = await directory.json()
    signal.throwIfAborted()
    if (epoch !== directoryEpoch.current) return true
    if (read !== environmentRead.current) return false
    if (!isRecord(data) || !Array.isArray(data.environments)) return false
    setEnvironments(parseEnvironmentList(data))
    setEnvironmentError('')
    return true
  }, [verifyLogin, expireSession])

  useEffect(() => {
    if (phase !== 'ready' || !account || !pairingServer) return
    let cancelled = false
    const requestEpoch = directoryEpoch.current
    setInvitations(null)
    setInvitationError('')
    async function loadInvitations() {
      try {
        const response = await fetch('/api/pairing', { credentials: 'same-origin' })
        if (cancelled || directoryEpoch.current !== requestEpoch) return
        if (response.status === 401) {
          expireSession()
          return
        }
        if (!response.ok) {
          setInvitationError(INVITATION_LOAD_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (cancelled || directoryEpoch.current !== requestEpoch) return
        setInvitations(parseInvitationList(data))
      } catch {
        if (cancelled || directoryEpoch.current !== requestEpoch) return
        setInvitationError(INVITATION_LOAD_FAULT)
      }
    }
    void loadInvitations()
    return () => {
      cancelled = true
    }
  }, [phase, account, reloadInvitations, expireSession, pairingServer])

  useEffect(() => {
    if (phase !== 'ready' || !account) return
    let disposed = false
    let retryTimer: number | undefined
    let socket: WebSocket | null = null

    function connect() {
      if (disposed) return
      const next = new WebSocket(websocketUrl(location))
      socket = next
      let opened = false
      next.onopen = () => {
        if (disposed || next !== socket) return
        opened = true
        setConnection('connected')
      }
      next.onmessage = (event) => {
        if (disposed || next !== socket || typeof event.data !== 'string') return
        try {
          const message: unknown = JSON.parse(event.data)
          if (!isRecord(message)) return
          if (message.type === 'chat_event') {
            chatEventNonce.current += 1
            const nonce = chatEventNonce.current
            setChatEvents((current) => [...current, { nonce, data: message }])
            return
          }
          if (message.type === 'chat_resync') {
            setChatResync((value) => value + 1)
            return
          }
          if (message.type !== 'directory') return
          directoryEpoch.current += 1
          if (Array.isArray(message.environments)) {
            setEnvironments(parseEnvironmentList({ environments: message.environments }))
            setEnvironmentError('')
          }
          if (pairingServer && Array.isArray(message.invitations)) {
            setInvitations(parseInvitationList({ invitations: message.invitations }))
            setInvitationError('')
          }
        } catch {
          // Ignore malformed frames; the REST snapshot remains the fallback.
        }
      }
      next.onclose = (event) => {
        if (disposed || next !== socket) return
        socket = null
        if (event.code === 4401) {
          disposed = true
          expireSession()
          return
        }
        // A failed handshake has no open event. Ask the same foreground
        // check to verify the login, including account and session changes.
        setConnection('reconnecting')
        if (!opened) setHandshakeFailures((value) => value + 1)
        retryTimer = window.setTimeout(connect, 1000)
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
  }, [phase, account, expireSession, location, pairingServer])

  async function handleLogin(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setSubmitting(true)
    setLoginError('')
    setNotice('')
    try {
      const response = await fetch('/api/auth/login', {
        redirect: 'error',
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username, password }),
      })
      if (response.ok) {
        const data = (await response.json()) as {
          account?: { username?: unknown; ticket_trial?: unknown }
          csrf_token?: unknown
        }
        setPassword('')
        setAccount({
          trial: ticketTrial(data.account?.ticket_trial),
          username:
            typeof data.account?.username === 'string' ? data.account.username : username,
        })
        setCsrfToken(typeof data.csrf_token === 'string' ? data.csrf_token : '')
        setConnection('connecting')
        setLogoutError('')
        setEnvironmentActionError('')
        setInvitationActionError('')
        setCreatedInvitation(null)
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
    if (!canLeave()) return
    rememberReminderOwner()
    setLoggingOut(true)
    setLogoutError('')
    try {
      const response = await fetch('/api/auth/logout', {
        redirect: 'error',
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (response.ok || response.status === 401) {
        clearReminders()
        endLogin('已退出登录')
      } else {
        setLogoutError(LOGOUT_FAULT)
      }
    } catch {
      setLogoutError(LOGOUT_FAULT)
    } finally {
      setLoggingOut(false)
    }
  }

  async function createInvitation() {
    setCreatingInvitation(true)
    setInvitationActionError('')
    try {
      const response = await fetch('/api/pairing/invitations', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (response.status === 401) {
        expireSession()
        return
      }
      if (!response.ok) {
        setInvitationActionError(INVITATION_CREATE_FAULT)
        return
      }
      const data: unknown = await response.json()
      const created = parseCreatedInvitation(data)
      if (!created) {
        setInvitationActionError(INVITATION_CREATE_FAULT)
        return
      }
      setCreatedInvitation(created)
      setReloadInvitations((value) => value + 1)
    } catch {
      setInvitationActionError(INVITATION_CREATE_FAULT)
    } finally {
      setCreatingInvitation(false)
    }
  }

  async function submitInvitationAction(id: string, action: 'approve' | 'reject') {
    setInvitationActionBusy(`${id}:${action}`)
    setInvitationActionError('')
    try {
      const response = await fetch(`/api/pairing/${id}/${action}`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (response.status === 401) {
        expireSession()
        return
      }
      if (response.status === 409 || response.status === 404) {
        setInvitationActionError(INVITATION_UNAVAILABLE)
        setReloadInvitations((value) => value + 1)
        return
      }
      if (!response.ok) {
        setInvitationActionError(INVITATION_ACTION_FAULT)
        return
      }
      setReloadInvitations((value) => value + 1)
      setReloadEnvironments((value) => value + 1)
    } catch {
      setInvitationActionError(INVITATION_ACTION_FAULT)
    } finally {
      setInvitationActionBusy(null)
    }
  }

  async function revokeEnvironment(id: string) {
    setRevokingId(id)
    setEnvironmentActionError('')
    try {
      const response = await fetch(`/api/environments/${id}/revoke`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (response.status === 401) {
        expireSession()
        return
      }
      if (response.status === 404) {
        setEnvironmentActionError(ENVIRONMENT_NOT_FOUND)
        setReloadEnvironments((value) => value + 1)
        return
      }
      if (!response.ok) {
        setEnvironmentActionError(REVOKE_FAULT)
        return
      }
      setReloadEnvironments((value) => value + 1)
    } catch {
      setEnvironmentActionError(REVOKE_FAULT)
    } finally {
      setRevokingId(null)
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
          <p>{http ? 'HTTP 连接未加密，密码将以明文发送。' : '使用本机初始化的账号登录。密码只在本次请求中发送给已配置 HTTPS 的中心服务。'}</p>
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
                aria-describedby={loginError ? 'login-error' : undefined}
                autoComplete="username"
                value={username}
                onChange={(event) => setUsername(event.target.value)}
                disabled={submitting}
              />
              <Input
                label="密码"
                name="password"
                aria-describedby={loginError ? 'login-error' : undefined}
                type="password"
                autoComplete="current-password"
                value={password}
                onChange={(event) => setPassword(event.target.value)}
                disabled={submitting}
              />
              {loginError && (
                <p id="login-error" role="alert" className={styles.error}>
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

  const nextStep = pairingServer ? pairingHint(invitations) : '要接入设备，请先开启 HTTPS 服务。'
  const managementNotice =
    environmentError || invitationError
      ? '加载失败'
      : invitations?.some((item) => item.status === 'claimed')
        ? '待确认'
        : ''

  return (
    <div className={`${styles.page} ${styles.workspace}`}>
      <header className={styles.bar}>
        <div className={styles.accountBar}>
          <Brand />
          <span role="status" className={styles.connection} data-state={connection}>
            {connection === 'connected' ? <Wifi aria-hidden /> : <WifiOff aria-hidden />}
            {CONNECTION_LABEL[connection]}
          </span>
        </div>
        <AccountActions chat={route === 'chat' && !managing} notice={managementNotice} triggerRef={managementTrigger}>
          <Button
            variant="quiet"
            aria-current={route === 'chat' && managing ? 'page' : undefined}
            onClick={(event) => {
              if (route !== 'chat') {
                navigate('chat', true)
              } else {
                if (managing) rememberReturn(event.currentTarget)
                const nextManaging = !managing
                setManaging(nextManaging)
                window.history.replaceState(
                  { managing: nextManaging },
                  '',
                  window.location.pathname,
                )
              }
            }}
          >
            {route === 'chat' && managing ? (
              <MessagesSquare aria-hidden />
            ) : (
              <Server aria-hidden />
            )}
            {route === 'chat' && managing ? '返回对话' : pairingServer ? '环境与配对' : '运行环境'}
          </Button>
          {trial && <Button
            variant="quiet"
            aria-current={route === 'ticket' ? 'page' : undefined}
            onClick={event => {
              setPatchIndex(null)
              if (route === 'ticket') rememberReturn(event.currentTarget)
              navigate(route === 'ticket' ? 'chat' : 'ticket')
            }}
          >
            {route === 'ticket' ? <MessagesSquare aria-hidden /> : <BookOpenCheck aria-hidden />}
            {route === 'ticket' ? '返回对话' : 'GitHub 选票'}
          </Button>}
          {!http && <Button
            variant="quiet"
            aria-current={route === 'tokens' ? 'page' : undefined}
            onClick={(event) => {
              if (route === 'tokens') {
                rememberReturn(event.currentTarget)
                navigate('chat')
              } else {
                navigate('tokens')
              }
            }}
          >
            {route === 'tokens' ? <MessagesSquare aria-hidden /> : <KeyRound aria-hidden />}
            {route === 'tokens' ? '返回对话' : 'Token 管理'}
          </Button>}
          <Button
            variant="quiet"
            aria-current={route === 'bots' ? 'page' : undefined}
            onClick={(event) => {
              if (route === 'bots') {
                rememberReturn(event.currentTarget)
                navigate('chat')
              } else {
                navigate('bots')
              }
            }}
          >
            {route === 'bots' ? <MessagesSquare aria-hidden /> : <Bot aria-hidden />}
            {route === 'bots' ? '返回对话' : 'Bot 管理'}
          </Button>
          {!http && reminderSettings}
          <span className={styles.username}>{account.username}</span>
          <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
          <Button onClick={handleLogout} busy={loggingOut}>
            退出登录
          </Button>
        </AccountActions>
      </header>
      {http && <div className={styles.lanNotice}>HTTP 未加密 · 无系统提醒，请在「会话」查看待办</div>}
      {logoutError && (
        <p role="alert" className={styles.error}>
          {logoutError}
        </p>
      )}

      <main hidden={route !== 'chat' || managing} className={styles.desk}>
        <Chat
          draftGuard={guard}
          remind={loggingOut ? undefined : remind}
          revalidate={revalidate}
          patchTrial={route === 'chat' && !managing && !loggingOut && trial?.patch
            ? { ...trial, verify: verifyTrial, open: index => {
              setPatchIndex({ ...index, revision: trial.revision })
              navigate('ticket')
            } } : undefined}
          taskTrial={route === 'chat' && !managing && !loggingOut && trial?.binding
            ? { ...trial, verify: verifyTrial } : undefined}
          handshakeFailures={handshakeFailures}
          environments={environments}
          csrfToken={csrfToken}
          connection={connection}
          target={chatTarget}
          targetPanel={
            <TargetSelection
              directChat
              environments={environments}
              csrfToken={csrfToken}
              connection={connection}
              onSessionExpired={expireSession}
              onTargetChange={setChatTarget}
              emptyContent={
                <>
                  <span>{nextStep}</span>
                  {pairingServer && <Button
                    variant="primary"
                    onClick={(event) => {
                      pairingSource.current = event.currentTarget
                      navigate('chat', true)
                    }}
                  >
                    配对设备
                  </Button>}
                </>
              }
            />
          }
          managingBots={route === 'bots'}
          botEntry={botEntry}
          botPanel={
            <BotSessionPicker
              connection={connection}
              environments={environments}
              onSelectionChange={changeBotSelection}
              onExit={() => changeBotEntry({ mode: 'normal' })}
              onSessionExpired={expireSession}
            />
          }
          onBotEntryChange={changeBotEntry}
          chatEvents={chatEvents}
          chatResync={chatResync}
          onChatEventsConsumed={consumeChatEvents}
          onSessionExpired={expireSession}
        />
      </main>
      <main hidden={route !== 'chat' || !managing} className={styles.content}>
        <h1>运行环境</h1>
        <p>每个运行环境对应一台设备和该设备上的一个系统账号。离线或已撤销的目标不能接收新工作。</p>
        <section className={styles.panel} aria-label="运行环境">
          {environmentActionError && (
            <p role="alert" className={styles.error}>
              {environmentActionError}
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
              <span>{nextStep}</span>
            </Empty>
          ) : (
            <ul className={styles.environments}>
              {environments.map((environment) => (
                <li key={environment.id}>
                  <div className={styles.environmentMeta}>
                    <strong>{environment.device_name}</strong>
                    <span>系统账号：{environment.system_account || '未知'}</span>
                    <code>{environment.id}</code>
                    {environment.status === 'offline' && (
                      <span>{pairingServer ? '已配对。请在此设备的对应账号下启动 Daemon，沿用原状态目录。' : nextStep}</span>
                    )}
                    {environment.status === 'online' && (
                      <span>已上线。点「返回对话」选择目标，校验工作目录。</span>
                    )}
                  </div>
                  <div className={styles.rowActions}>
                    <Badge tone={ENVIRONMENT_STATUS_TONE[environment.status]}>
                      {ENVIRONMENT_STATUS_LABEL[environment.status]}
                    </Badge>
                    {environment.status !== 'revoked' && (
                      <AlertDialog
                        trigger={<span>撤销</span>}
                        title={`撤销 ${environment.device_name} / ${environment.system_account || '未知账号'}？`}
                        description={`运行环境 ${environment.id} 撤销后不能接收新工作，需要重新配对才能再次接入。`}
                        confirm="确认撤销"
                        onConfirm={() => {
                          void revokeEnvironment(environment.id)
                        }}
                      />
                    )}
                    {revokingId === environment.id && (
                      <span className={styles.note}>正在撤销…</span>
                    )}
                  </div>
                </li>
              ))}
            </ul>
          )}
        </section>

        {pairingServer && <section
          ref={pairingPanel}
          tabIndex={-1}
          className={`${styles.panel} ${styles.pairingPanel}`}
          aria-label="配对邀请"
        >
          <div className={styles.statusRow}>
            <span>接入邀请</span>
            <Button variant="primary" onClick={createInvitation} busy={creatingInvitation}>
              创建接入邀请
            </Button>
          </div>
          <p className={styles.note}>创建邀请后，请在有效期内完成配对。批准前请核对设备名与系统账号。</p>
          {http && <span className={styles.warning}>一次性邀请代码会以明文传输，同网的人可能看到。</span>}
          <PairingGuide
            server={pairingServer}
            expanded={Boolean(createdInvitation) || (
              environments?.every((item) => item.status === 'revoked') === true &&
              !invitations?.some((item) => item.status === 'claimed' || item.status === 'approved')
            )}
          />
          {invitationActionError && (
            <p role="alert" className={styles.error}>
              {invitationActionError}
            </p>
          )}
          {createdInvitation && (
            <div className={styles.inviteCode}>
              <strong>配对邀请代码（仅显示一次）</strong>
              <code>{createdInvitation.code}</code>
              <span>在有效期内通过标准输入交给目标账号下的 Daemon。不要把它写入日志或 URL。</span>
            </div>
          )}
          {invitationError ? (
            <div className={styles.environmentError}>
              <p role="alert" className={styles.error}>
                {invitationError}
              </p>
              <Button onClick={() => setReloadInvitations((value) => value + 1)}>重试</Button>
            </div>
          ) : invitations === null ? (
            <p className={styles.note}>正在加载配对邀请…</p>
          ) : invitations.length === 0 ? (
            <p className={styles.note}>暂无配对邀请</p>
          ) : (
            <ul className={styles.environments}>
              {invitations.map((invitation) => (
                <li key={invitation.id}>
                  <div className={styles.environmentMeta}>
                    <strong>
                      {invitation.device_name ?? '未认领'}
                      {invitation.device_name && invitation.system_account
                        ? ` · ${invitation.system_account}`
                        : ''}
                    </strong>
                    <Badge tone={INVITATION_STATUS_TONE[invitation.status]}>
                      {INVITATION_STATUS_LABEL[invitation.status]}
                    </Badge>
                    <code>{invitation.id}</code>
                  </div>
                  {invitation.status === 'claimed' && (
                    <div className={styles.rowActions}>
                      <Button
                        variant="primary"
                        onClick={() => {
                          void submitInvitationAction(invitation.id, 'approve')
                        }}
                        busy={invitationActionBusy === `${invitation.id}:approve`}
                        aria-label={`批准 ${invitation.device_name ?? ''} ${invitation.system_account ?? ''}`.trim()}
                      >
                        批准
                      </Button>
                      <Button
                        variant="danger"
                        onClick={() => {
                          void submitInvitationAction(invitation.id, 'reject')
                        }}
                        busy={invitationActionBusy === `${invitation.id}:reject`}
                        aria-label={`拒绝 ${invitation.device_name ?? ''} ${invitation.system_account ?? ''}`.trim()}
                      >
                        拒绝
                      </Button>
                    </div>
                  )}
                </li>
              ))}
            </ul>
          )}
        </section>}
        <p className={styles.note}>
          当前登录账号：{account.username}。连接状态会随服务端会话变化更新。
        </p>
      </main>
      {route === 'ticket' && trial && !loggingOut && (
        <TicketPreview {...trial} live={connection === 'connected' ? environments : null}
          index={patchIndex?.revision === trial.revision ? patchIndex : undefined} csrfToken={csrfToken} revalidate={verifyTrial} />
      )}
      {route === 'tokens' && (
        <main className={styles.content}>
          <TokenManagement csrfToken={csrfToken} onSessionExpired={expireSession} />
        </main>
      )}
      {route === 'bots' && (
        <main className={styles.content}>
          <BotManagement
            environments={environments}
            csrfToken={csrfToken}
            connection={connection}
            onSessionExpired={expireSession}
          />
        </main>
      )}
      {route === 'device' && (
        <DeviceConfirmation csrfToken={csrfToken} onSessionExpired={expireSession} />
      )}
    </div>
  )
}
