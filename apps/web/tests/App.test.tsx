import { webcrypto } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { runInNewContext } from 'node:vm'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { flushSync } from 'react-dom'
import { useLayoutEffect, useRef, useSyncExternalStore, type ReactNode } from 'react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { App } from '../src/App'

class FakeWebSocket {
  static instances: FakeWebSocket[] = []
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  url: string
  readyState = FakeWebSocket.CONNECTING
  onopen: ((event: Event) => void) | null = null
  onmessage: ((event: MessageEvent) => void) | null = null
  onclose: ((event: CloseEvent) => void) | null = null
  onerror: ((event: Event) => void) | null = null
  send = vi.fn()
  close = vi.fn(() => {
    if (this.readyState === FakeWebSocket.CLOSED) return
    this.readyState = FakeWebSocket.CLOSED
    this.onclose?.({ code: 1000, reason: '', wasClean: true } as CloseEvent)
  })

  constructor(url: string) {
    this.url = url
    FakeWebSocket.instances.push(this)
  }

  open() {
    this.readyState = FakeWebSocket.OPEN
    this.onopen?.(new Event('open'))
  }

  serverClose(code: number, reason: string) {
    this.readyState = FakeWebSocket.CLOSED
    this.onclose?.({ code, reason, wasClean: false } as CloseEvent)
  }

  serverMessage(data: unknown) {
    this.onmessage?.({ data: JSON.stringify(data) } as MessageEvent)
  }
}

beforeEach(() => {
  FakeWebSocket.instances = []
  vi.stubGlobal('WebSocket', FakeWebSocket)
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

const session = { account: { username: 'alice' }, csrf_token: 'csrf-token-123' }
const emptyEnvironments = { environments: [] }
const emptyPairing = { invitations: [] }

test('未登录时显示登录表单，错误凭据给出统一提示', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') {
      return json(401, { error: 'invalid_credentials' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  const username = await screen.findByRole('textbox', { name: '账号' })
  const password = screen.getByLabelText('密码')
  expect(screen.queryByText('暂无运行环境')).toBeNull()
  expect(FakeWebSocket.instances).toHaveLength(0)

  await user.type(username, 'alice')
  await user.type(password, 'wrong-password')
  await user.click(screen.getByRole('button', { name: '登录' }))

  expect(await screen.findByRole('alert')).toHaveProperty('textContent', '账号或密码不正确')
  const loginCall = fetchMock.mock.calls.find(([url]) => url === '/api/auth/login')
  expect(loginCall).toBeTruthy()
  expect(JSON.parse(String(loginCall?.[1]?.body))).toEqual({
    username: 'alice',
    password: 'wrong-password',
  })
  expect(loginCall?.[1]?.credentials).toBe('same-origin')
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test('登录成功显示真实的空环境列表和连接状态，退出后停用连接并回到登录页', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') {
      return json(200, session)
    }
    if (url === '/api/environments') {
      expect(init?.credentials).toBe('same-origin')
      return json(200, emptyEnvironments)
    }
    if (url === '/api/pairing') {
      expect(init?.credentials).toBe('same-origin')
      return json(200, emptyPairing)
    }
    if (url === '/api/auth/logout' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      return new Response(null, { status: 204 })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await user.type(await screen.findByRole('textbox', { name: '账号' }), 'alice')
  await user.type(screen.getByLabelText('密码'), 'correct horse battery')
  await user.click(screen.getByRole('button', { name: '登录' }))

  expect(await screen.findByText('暂无运行环境')).toBeTruthy()
  const draft = screen.getByRole('textbox', { name: '消息' })
  await user.type(draft, '保留草稿')
  expect(screen.queryByRole('region', { name: '配对邀请' })).toBeNull()
  await user.click(screen.getByRole('button', { name: '环境与配对' }))
  expect(screen.getByRole('region', { name: '配对邀请' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '返回对话' }))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '保留草稿')
  expect(screen.getByText('alice')).toBeTruthy()
  expect(await screen.findByRole('status')).toHaveProperty('textContent', '正在连接实时通道…')
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  expect(socket.url).toBe('wss://localhost/api/ws')
  socket.open()
  expect(await screen.findByRole('status')).toHaveProperty('textContent', '实时连接正常')

  await user.click(screen.getByRole('button', { name: '退出登录' }))
  expect(socket.close).toHaveBeenCalled()
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
  expect(screen.queryByText('暂无运行环境')).toBeNull()
  expect(screen.queryByRole('button', { name: '退出登录' })).toBeNull()
})

test('刷新时从会话恢复工作台，会话被撤销后回到登录页并提示重新登录', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  expect(await screen.findByText('暂无运行环境')).toBeTruthy()
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  expect(await screen.findByRole('status')).toHaveProperty('textContent', '实时连接正常')

  socket.serverClose(4401, 'session_revoked')
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
  expect(await screen.findByText('登录已失效，请重新登录')).toBeTruthy()
  expect(screen.queryByText('暂无运行环境')).toBeNull()
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(FakeWebSocket.instances).toHaveLength(1)
})

test('实时连接中断时给出重连提示', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await screen.findByText('实时连接正常')

  socket.serverClose(1006, '')
  expect(await screen.findByRole('status')).toHaveProperty(
    'textContent',
    '实时连接已断开，正在重连…',
  )
})

test('非 HTTPS 入口不渲染密码表单、不发认证或 WSS 请求并提示用可信 HTTPS 打开', async () => {
  const fetchMock = vi.fn(async () => json(401, { error: 'unauthenticated' }))
  vi.stubGlobal('fetch', fetchMock)

  render(<App location={{ protocol: 'http:', host: 'localhost:8080' }} />)
  expect(await screen.findByText(/请通过可信 HTTPS 打开 Clowder/)).toBeTruthy()
  expect(screen.queryByRole('textbox', { name: '账号' })).toBeNull()
  expect(screen.queryByLabelText('密码')).toBeNull()
  expect(screen.queryByRole('button', { name: '登录' })).toBeNull()
  expect(fetchMock).not.toHaveBeenCalled()
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test('device confirmation route keeps top navigation exits working', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App location={{ protocol: 'https:', host: 'localhost', pathname: '/device/confirm' }} />)
  expect(await screen.findByRole('main', { name: 'CLI 设备确认' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '环境与配对' }))
  expect(await screen.findByRole('region', { name: '配对邀请' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: 'Token 管理' }))
  expect(await screen.findByText('Token 管理')).toBeTruthy()
})

function reminderWorkspace(username: string) {
  const pending = [{ interaction_id: 'one', kind: 'permission' }]
  vi.stubGlobal('crypto', webcrypto)
  const fallback = targetFetch()
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    if (url === '/api/auth/session') return json(200, { ...session, account: { username } })
    if (url === '/api/auth/logout') return new Response(null, { status: 204 })
    if (url === '/api/sessions') return json(200, { sessions: [{
      id: 's', environment_id: 'env_laptop_alice', device_name: 'laptop', system_account: 'alice',
      instance_id: 'test', directory: '/work', canonical_directory: '/work', provider_id: '', model_id: '', variant: '',
    }] })
    if (url === '/api/session-activity') return json(200, { items: [{
      session_id: 's', updated_at: 1, phase: pending.length ? 'waiting' : 'idle', needs_verification: false, processing_count: 0,
      pending,
    }] })
    return fallback(url, init)
  })
  return { pending, ...render(<App />) }
}

async function openReminders(username = 'alice') {
  window.history.replaceState(null, '', '/')
  const { unmount, pending } = reminderWorkspace(username)
  const user = userEvent.setup()
  await user.click(await screen.findByRole('button', { name: '系统提醒' }))
  const toggle = await screen.findByRole('switch', { name: '在本浏览器开启' })
  return { toggle, user, unmount, pending }
}

async function startReminders() {
  localStorage.clear()
  const show = vi.fn()
  class BrowserNotification {
    static permission = 'granted'
    static requestPermission = vi.fn()
    static latest: BrowserNotification
    onclick?: (event: Event) => void
    constructor(...args: unknown[]) {
      show(...args)
      BrowserNotification.latest = this
    }
  }
  vi.stubGlobal('Notification', BrowserNotification)
  const { toggle, user, pending } = await openReminders()
  await user.click(toggle)
  await user.keyboard('{Escape}')
  const inbox = within(screen.getByRole('region', { name: '集中待办' }))
  expect(inbox.getByText('待办 1')).toBeTruthy()
  const refresh = () => act(async () => {
    FakeWebSocket.instances[0]!.serverMessage({ type: 'chat_resync' })
  })
  return { show, pending, inbox, refresh, user, BrowserNotification }
}

test('系统提醒首次同步只记基线，新增审批只发送通用文案，重复摘要不重发', async () => {
  vi.stubGlobal('navigator', { locks: { request: async (_: string, _options: LockOptions, grant: () => void) => grant() } })
  const { refresh, pending, show, inbox } = await startReminders()
  await refresh()
  expect(show).not.toHaveBeenCalled()
  pending.push({ interaction_id: 'private-item', kind: 'permission' })
  await refresh()
  expect(inbox.getByText('待办 2')).toBeTruthy()
  await waitFor(() => expect(show.mock.calls).toEqual([['Clowder 有新待办']]))
  await refresh()
  expect(show).toHaveBeenCalledTimes(1)
  expect(JSON.stringify(localStorage)).not.toMatch(/alice|private-item/)
  localStorage.clear()
})

test('系统提醒通过 Service Worker 对新待办只展示一次通用文案', async () => {
  const showNotification = vi.fn().mockResolvedValue(undefined)
  const register = vi.fn().mockResolvedValue({ active: { state: 'activated' }, showNotification })
  vi.stubGlobal('navigator', {
    serviceWorker: { register },
    locks: { request: async (_: string, _options: LockOptions, grant: () => void) => grant() },
  })
  const { refresh, pending, show } = await startReminders()
  expect(register).not.toHaveBeenCalled()
  pending.push({ interaction_id: 'private-item', kind: 'permission' })
  await refresh()
  await waitFor(() => expect(showNotification.mock.calls).toEqual([['Clowder 有新待办']]))
  await refresh()
  expect(showNotification).toHaveBeenCalledTimes(1)
  expect(show).not.toHaveBeenCalled()
  localStorage.clear()
})

test.each(['仍有效', '已处理', '撤权'])('Service Worker 首次激活时再次核对待办与授权（%s）', async (state) => {
  const installing = Object.assign(new EventTarget(), { state: 'installing' })
  const showNotification = vi.fn().mockResolvedValue(undefined)
  const register = vi.fn().mockResolvedValue({ installing, showNotification })
  vi.stubGlobal('navigator', {
    serviceWorker: { register },
    locks: { request: async (_: string, _options: LockOptions, grant: () => void) => grant() },
  })
  const { refresh, pending, BrowserNotification, show } = await startReminders()
  pending.push({ interaction_id: 'new', kind: 'permission' })
  await refresh()
  await waitFor(() => expect(register).toHaveBeenCalled())
  expect(showNotification).not.toHaveBeenCalled()
  if (state === '已处理') {
    pending.pop()
    await refresh()
  }
  if (state === '撤权') BrowserNotification.permission = 'denied'
  await act(async () => {
    installing.state = 'activated'
    installing.dispatchEvent(new Event('statechange'))
  })
  expect(showNotification).toHaveBeenCalledTimes(state === '仍有效' ? 1 : 0)
  expect(show).not.toHaveBeenCalled()
  localStorage.clear()
})

test('Service Worker 点击只回同源待办，不使用外部载荷', () => {
  const openWindow = vi.fn().mockResolvedValue(null)
  const close = vi.fn()
  const waitUntil = vi.fn()
  const addEventListener = vi.fn()
  const script = readFileSync('public/reminders/worker.js', 'utf8')
  runInNewContext(script, { self: { addEventListener, clients: { openWindow } } })
  expect(addEventListener.mock.calls.map(([type]) => type)).toEqual(['notificationclick'])
  const click = addEventListener.mock.calls[0]![1]
  click({ notification: { close, data: { url: 'https://example.org/' } }, waitUntil })
  expect(close).toHaveBeenCalledOnce()
  expect(openWindow.mock.calls).toEqual([['/inbox']])
  expect(waitUntil).toHaveBeenCalledWith(openWindow.mock.results[0]!.value)
})

test('Service Worker 注册受限时直接通知点击仍只回同源待办', async () => {
  const open = vi.fn()
  vi.stubGlobal('open', open)
  vi.stubGlobal('navigator', {
    serviceWorker: { register: vi.fn().mockRejectedValue(new Error('blocked')) },
    locks: { request: async (_: string, _options: LockOptions, grant: () => void) => grant() },
  })
  const { refresh, pending, BrowserNotification } = await startReminders()
  pending.push({ interaction_id: 'new', kind: 'permission' })
  await refresh()
  await waitFor(() => expect(BrowserNotification.latest).toBeTruthy())
  BrowserNotification.latest.onclick?.(new Event('click'))
  expect(open.mock.calls).toEqual([['/inbox', '_blank', 'noopener']])
  localStorage.clear()
})

test('窄屏从通知入口启动后显示当前待办，断网隐藏旧操作，重连核对已处理结果', async () => {
  const proto = HTMLDialogElement.prototype
  const shim = typeof proto.showModal !== 'function'
  if (shim) {
    proto.showModal = function () { this.open = true }
    proto.close = function () { this.open = false }
  }
  vi.stubGlobal('matchMedia', () => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() }))
  window.history.replaceState(null, '', '/inbox')
  try {
    const { pending } = reminderWorkspace('alice')
    const inbox = await screen.findByRole('region', { name: '集中待办' })
    expect(window.location.pathname).toBe('/')
    await act(async () => FakeWebSocket.instances[0]!.open())
    expect(within(inbox).getByRole('button', { name: /审批/ })).toHaveProperty('disabled', false)
    fireEvent(window, new Event('offline'))
    expect(screen.queryByRole('region', { name: '集中待办' })).toBeNull()
    pending.pop()
    await act(async () => fireEvent(window, new Event('online')))
    expect(await screen.findByText('待办 0')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /审批/ })).toBeNull()
  } finally {
    cleanup()
    window.history.replaceState(null, '', '/')
    if (shim) {
      Reflect.deleteProperty(proto, 'showModal')
      Reflect.deleteProperty(proto, 'close')
    }
  }
})

test('系统提醒无法协调标签页时只保留站内待办并说明原因', async () => {
  vi.stubGlobal('navigator', { locks: undefined })
  const { refresh, pending, show, inbox, user } = await startReminders()
  pending.push({ interaction_id: 'private-item', kind: 'question' })
  await refresh()
  expect(inbox.getByText('待办 2')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '系统提醒' }))
  expect(await screen.findByText(/本次未能发送提醒/)).toBeTruthy()
  expect(show).not.toHaveBeenCalled()
  localStorage.clear()
})

test('系统提醒获得锁时页面刚隐藏，回前台核对后仍可处理才提醒', async () => {
  const hidden = vi.spyOn(document, 'hidden', 'get')
  let grants = 0
  try {
    vi.stubGlobal('navigator', { locks: {
      request: async (_: string, _options: LockOptions, grant: () => void) => {
        if (++grants === 1) hidden.mockReturnValue(true)
        grant()
      },
    } })
    const { pending, refresh, show } = await startReminders()
    pending.push({ interaction_id: 'hidden', kind: 'permission' })
    await refresh()
    await waitFor(() => expect(grants).toBe(1))
    expect(show).not.toHaveBeenCalled()
    fireEvent(document, new Event('visibilitychange'))
    hidden.mockReturnValue(false)
    await act(async () => fireEvent(document, new Event('visibilitychange')))
    await waitFor(() => expect(show).toHaveBeenCalledTimes(1))
  } finally {
    hidden.mockRestore()
    localStorage.clear()
  }
})

test('系统提醒等待跨标签页协调时，已处理、权限收回或退出都取消投递', async () => {
  const waiting: (() => void)[] = []
  vi.stubGlobal('navigator', { locks: {
    request: (_: string, _options: LockOptions, grant: () => void) => new Promise<void>((resolve) => {
      waiting.push(() => { grant(); resolve() })
    }),
  } })
  const { refresh, pending, show, inbox, user, BrowserNotification } = await startReminders()
  for (const action of ['已处理', '权限收回', '退出']) {
    pending.push({ interaction_id: action, kind: 'question' })
    await refresh()
    expect(inbox.getByText('待办 2')).toBeTruthy()
    await waitFor(() => expect(waiting).toHaveLength(1))
    pending.pop()
    if (action === '已处理') await refresh()
    if (action === '权限收回') BrowserNotification.permission = 'denied'
    if (action === '退出') await user.click(screen.getByRole('button', { name: '退出登录' }))
    await act(async () => waiting.shift()!())
    expect(show).not.toHaveBeenCalled()
    if (action === '权限收回') {
      BrowserNotification.permission = 'granted'
      fireEvent.focus(window)
      await user.click(screen.getByRole('button', { name: '系统提醒' }))
      const toggle = screen.getByRole('switch', { name: '在本浏览器开启' })
      expect(toggle.getAttribute('aria-checked')).toBe('false')
      await user.click(toggle)
      await user.keyboard('{Escape}')
    }
  }
})

test('系统提醒默认关闭，只有点击开启才请求权限，关闭后站内待办仍可用', async () => {
  const browser = {
    permission: 'default',
    requestPermission: vi.fn(async () => (browser.permission = 'granted')),
  }
  vi.stubGlobal('Notification', browser)
  const { toggle, user } = await openReminders()
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(screen.getByText(/尚未授权/)).toBeTruthy()
  expect(browser.requestPermission).not.toHaveBeenCalled()
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(screen.getByText(/浏览器已允许/)).toBeTruthy()
  expect(browser.requestPermission).toHaveBeenCalledTimes(1)
  await user.keyboard('{Escape}')
  expect(within(screen.getByRole('region', { name: '集中待办' })).getByText('待办 1')).toBeTruthy()
})

test('系统提醒在不支持或拒绝时提示下一步，恢复授权不会重开已撤权的提醒', async () => {
  const { user, toggle } = await openReminders()
  expect(screen.getByText(/不支持系统提醒/)).toBeTruthy()
  expect(toggle.getAttribute('aria-disabled')).toBe('true')

  const browser = {
    permission: 'default',
    requestPermission: vi.fn(async () => (browser.permission = 'denied')),
  }
  vi.stubGlobal('Notification', browser)
  fireEvent.focus(window)
  await user.click(toggle)
  expect(screen.getByText(/已拒绝.*网站设置/)).toBeTruthy()
  await user.click(toggle)
  expect(browser.requestPermission).toHaveBeenCalledTimes(1)

  browser.permission = 'granted'
  fireEvent.focus(window)
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  browser.permission = 'default'
  fireEvent(document, new Event('visibilitychange'))
  expect(screen.getByText(/权限已收回/)).toBeTruthy()
  browser.permission = 'granted'
  fireEvent(window, new Event('pageshow'))
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(browser.requestPermission).toHaveBeenCalledTimes(1)
})

test('系统提醒只为当前账号在本浏览器保存，退出后清除', async () => {
  vi.stubGlobal('Notification', { permission: 'granted', requestPermission: vi.fn() })
  const alice = await openReminders()
  await alice.user.click(alice.toggle)
  expect(JSON.stringify(localStorage)).not.toMatch(/alice|csrf-token/)
  alice.unmount()
  const reload = await openReminders()
  expect(reload.toggle.getAttribute('aria-checked')).toBe('true')
  reload.unmount()
  const bob = await openReminders('bob')
  expect(bob.toggle.getAttribute('aria-checked')).toBe('false')
  await bob.user.click(bob.toggle)
  expect(bob.toggle.getAttribute('aria-checked')).toBe('true')
  await bob.user.keyboard('{Escape}')
  await bob.user.click(screen.getByRole('button', { name: '退出登录' }))
  await screen.findByRole('textbox', { name: '账号' })
  bob.unmount()
  const again = await openReminders('bob')
  expect(again.toggle.getAttribute('aria-checked')).toBe('false')
  expect(Notification.requestPermission).not.toHaveBeenCalled()
})

test('系统提醒请求尚未返回时，另一个标签页清除选择，迟到的授权不会重新开启', async () => {
  let grant!: (result: NotificationPermission) => void
  const browser = {
    permission: 'default',
    requestPermission: vi.fn(() => new Promise<NotificationPermission>((resolve) => { grant = resolve })),
  }
  vi.stubGlobal('Notification', browser)
  const { user, toggle } = await openReminders()
  await user.click(toggle)
  await user.click(toggle)
  expect(browser.requestPermission).toHaveBeenCalledTimes(1)
  localStorage.clear()
  fireEvent(window, new StorageEvent('storage'))
  browser.permission = 'granted'
  await act(async () => grant('granted'))
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(screen.getByText(/浏览器已允许/)).toBeTruthy()
  expect(localStorage.length).toBe(0)
})

test.each(['退出', '首次检查未登录'])('系统提醒在账号摘要完成前%s也会清除已有选择', async (action) => {
  localStorage.clear()
  vi.stubGlobal('Notification', { permission: 'granted', requestPermission: vi.fn() })
  const first = await openReminders()
  await first.user.click(first.toggle)
  expect(first.toggle.getAttribute('aria-checked')).toBe('true')
  first.unmount()

  vi.stubGlobal('crypto', { subtle: { digest: () => new Promise(() => {}) } })
  if (action === '首次检查未登录') vi.stubGlobal('fetch', async () => json(401, {}))
  const next = render(<App />)
  if (action === '退出') await first.user.click(await screen.findByRole('button', { name: '退出登录' }))
  await screen.findByRole('textbox', { name: '账号' })
  next.unmount()
  const again = await openReminders()
  expect(again.toggle.getAttribute('aria-checked')).toBe('false')
})

test('窄屏对话默认收起管理入口，展开后可管理运行环境并带草稿返回', async () => {
  window.history.replaceState(null, '', '/')
  vi.stubGlobal('matchMedia', () => ({
    matches: true,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }))
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url === '/api/session-activity') return json(200, { items: [] })
    throw new Error('unexpected request ' + url)
  })
  render(<App />)
  const user = userEvent.setup()
  const message = await screen.findByRole('textbox', { name: '消息' })
  await user.type(message, '请检查服务')
  const button = (name: string) => screen.getByRole('button', { name })
  expect(screen.queryByRole('button', { name: '环境与配对' })).toBeNull()
  const pair = button('配对设备')
  pair.focus()
  await user.keyboard('{Enter}')
  expect(document.activeElement).toBe(screen.getByRole('region', { name: '配对邀请' }))
  await user.click(button('返回对话'))
  expect(document.activeElement).toBe(pair)
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '请检查服务')

  button('管理').focus()
  await user.keyboard('{Enter}')
  expect(button('Token 管理')).toBeTruthy()
  expect(button('Bot 管理')).toBeTruthy()
  expect(button('系统提醒')).toBeTruthy()
  expect(button('退出登录')).toBeTruthy()
  await user.tab()
  expect(document.activeElement).toBe(button('环境与配对'))
  await user.keyboard('{Enter}')
  expect(document.activeElement).toBe(button('返回对话'))
  await user.keyboard('{Enter}')
  expect(button('管理').getAttribute('aria-expanded')).toBe('false')
  expect(document.activeElement).toBe(button('管理'))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '请检查服务')

  await user.click(button('管理'))
  await user.click(button('环境与配对'))
  fireEvent.popState(window, { state: { managing: false } })
  expect(document.activeElement).not.toBe(button('管理'))
})

test('从 Bot 管理返回时立即重新核对到期提醒，暂停后不再展示旧入口', async () => {
  window.history.replaceState(null, '', '/')
  const fallback = targetFetch()
  let paused = false
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url === '/api/bots') return json(200, { bots: [] })
    if (url === '/api/session-activity') return json(200, paused ? { items: [] } : {
      items: [], due_reminders: [{
        bot_id: 'bot_ops', name: '运维助手', environment_id: 'env_laptop_alice',
        status: 'enabled', revision: 2, due_at: 1704067200,
      }],
    })
    return fallback(url, init)
  })
  render(<App />)
  await screen.findByRole('region', { name: '到期提醒' })
  fireEvent.click(screen.getByRole('button', { name: 'Bot 管理' }))
  paused = true
  fireEvent.click(screen.getByRole('button', { name: '返回对话' }))
  await waitFor(() => expect(screen.queryByRole('region', { name: '到期提醒' })).toBeNull())
})

test('Bot 管理导航挂载 /bots，直达与后退恢复视图并标记 aria-current', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url === '/api/bots') {
      expect(init?.credentials).toBe('same-origin')
      return json(200, { bots: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  // Earlier tests leave their route in the shared jsdom history.
  window.history.replaceState(null, '', '/')
  render(<App />)
  await screen.findByText('暂无运行环境')
  const nav = screen.getByRole('button', { name: 'Bot 管理' })
  expect(nav.getAttribute('aria-current')).toBeNull()
  expect(fetchMock.mock.calls.some(([input]) => String(input) === '/api/bots')).toBe(false)

  await user.click(nav)
  expect(await screen.findByRole('heading', { name: 'Bot 管理' })).toBeTruthy()
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()
  expect(window.location.pathname).toBe('/bots')
  expect(screen.queryByRole('button', { name: 'Bot 管理' })).toBeNull()
  expect(screen.getByRole('button', { name: '返回对话' }).getAttribute('aria-current')).toBe(
    'page',
  )
  expect(screen.queryByRole('textbox', { name: '消息' })).toBeNull()
  expect(screen.queryByRole('region', { name: '配对邀请' })).toBeNull()

  await act(async () => {
    window.history.back()
  })
  await waitFor(() => expect(window.location.pathname).toBe('/'))
  expect(screen.getByRole('textbox', { name: '消息' })).toBeTruthy()
  expect(screen.queryByText('暂无 Bot')).toBeNull()
  expect(screen.getByRole('button', { name: 'Bot 管理' }).getAttribute('aria-current')).toBeNull()

  await act(async () => {
    window.history.forward()
  })
  await waitFor(() => expect(window.location.pathname).toBe('/bots'))
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()
  expect(screen.getByRole('button', { name: '返回对话' }).getAttribute('aria-current')).toBe(
    'page',
  )
  await user.click(screen.getByRole('button', { name: '返回对话' }))
  await waitFor(() => expect(window.location.pathname).toBe('/'))
  expect(screen.queryByText('暂无 Bot')).toBeNull()

  // Direct entry mounts the page without going through the navigation.
  cleanup()
  window.history.replaceState(null, '', '/bots')
  render(<App />)
  expect(await screen.findByRole('heading', { name: 'Bot 管理' })).toBeTruthy()
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()
  expect(screen.getByRole('button', { name: '返回对话' }).getAttribute('aria-current')).toBe(
    'page',
  )
})

test('Bot 入口在对话页挂载选择器、隐藏普通目标选择并只提交 Bot payload', async () => {
  const user = userEvent.setup()
  const botRecord = {
    id: 'bot_ops',
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/work/ops',
    connection_generation: 7,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手',
    status: 'enabled',
    version: 1,
    deleted_at: null,
    created_at: 1700000000,
    updated_at: 1700000001,
  }
  const botSessionRecord = {
    id: 'clw_ses_bot',
    environment_id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/work/ops',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    created_at: 1,
    updated_at: 1,
    first_message: '从 Bot 开始',
    needs_verification: false,
    verification_reason: null,
    bot_id: 'bot_ops',
    bot_snapshot: {
      bot_id: 'bot_ops',
      version: 1,
      environment_id: 'env_laptop_alice',
      instance_id: 'opencode-work',
      directory: '/work/ops',
      canonical_directory: '/work/ops',
      connection_generation: 7,
      provider_id: 'litellm',
      model_id: 'glm--glm-5.4',
      variant: 'default',
      prompt: '先看日志再动手',
    },
  }
  const posts: Array<Record<string, unknown>> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [
          {
            id: 'env_laptop_alice',
            name: 'laptop',
            device_name: 'laptop',
            system_account: 'alice',
            status: 'online',
            schedulable: true,
            connection_generation: 7,
          },
        ],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      const requestId = posts.at(-1)!.request_id as string
      return json(202, {
        session: botSessionRecord,
        request: {
          request_id: requestId,
          session_id: 'clw_ses_bot',
          text: '从 Bot 开始',
          state: 'accepted',
          error: null,
          created_at: 1,
          updated_at: 1,
        },
      })
    }
    if (url === '/api/sessions') {
      return json(200, { sessions: posts.length ? [botSessionRecord] : [] })
    }
    if (url === '/api/sessions/clw_ses_bot') {
      return json(200, {
        session: botSessionRecord,
        requests: posts.map((body) => ({
          request_id: body.request_id,
          session_id: 'clw_ses_bot',
          text: body.text,
          state: 'accepted',
          error: null,
          created_at: 1,
          updated_at: 1,
        })),
        events: [],
      })
    }
    if (url === '/api/bots') return json(200, { bots: [botRecord] })
    if (url === '/api/environments/env_laptop_alice/instances') {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: 7 },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url === '/api/environments/env_laptop_alice/target/check' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: `/real${body.directory}`,
          connection_generation: 7,
        },
        models: [
          { provider_id: 'litellm', id: 'glm--glm-5.4', name: 'GLM 5.4', variants: [], tools: true },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  window.history.replaceState(null, '', '/')
  render(<App />)
  await user.type(await screen.findByRole('textbox', { name: '账号' }), 'alice')
  await user.type(screen.getByLabelText('密码'), 'correct horse battery')
  await user.click(screen.getByRole('button', { name: '登录' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  FakeWebSocket.instances[0]!.open()
  await screen.findByText('实时连接正常')

  // Validate a normal target first so the entry provably replaces it.
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await user.click(target.getByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await user.click(await target.findByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/project')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await target.findByText('实际目录：「/real/work/project」', undefined, { timeout: 5000 })
  await user.click(target.getByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /GLM 5\.4.*glm--glm-5\.4/ }))
  await screen.findByRole('button', { name: '收起设置' })
  await user.type(screen.getByRole('textbox', { name: '消息' }), '从 Bot 开始')
  await waitFor(() =>
    expect((screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled).toBe(false),
  )
  // Focusing the composer collapses the validated target behind this toggle.
  expect(screen.getByRole('button', { name: '修改目标' })).toBeTruthy()

  // Entering the Bot entry hides the normal target selection and its toggle.
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  const picker = screen.getByRole('region', { name: 'Bot 会话' })
  expect(screen.queryByRole('region', { name: '发送前目标选择' })).toBeNull()
  expect(screen.queryByRole('button', { name: '收起设置' })).toBeNull()
  expect(screen.queryByRole('button', { name: '修改目标' })).toBeNull()
  expect((screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText('请先选择 Bot，并明确新建会话或继续最近会话后再发送。')).toBeTruthy()

  // Only the explicit choice enables sending, and the request is the Bot
  // payload: no session_id and none of the six target/model fields.
  await user.click(await within(picker).findByRole('radio', { name: /运维助手/ }))
  expect(screen.getByRole('radio', { name: /新建会话/ })).toHaveProperty('checked', false)
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  await waitFor(() =>
    expect((screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled).toBe(false),
  )
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toStrictEqual({
    request_id: expect.any(String),
    bot_id: 'bot_ops',
    choice: 'new_session',
    text: '从 Bot 开始',
  })
  await waitFor(() => expect(screen.queryByRole('region', { name: 'Bot 会话' })).toBeNull())
  const identifiers = screen.getByText('会话详情').closest('details')!
  expect(within(identifiers).getByText('Bot bot_ops')).toBeTruthy()

  // A fresh new session is back on the normal entry; nothing was sent as a
  // target payload at any point.
  await user.click(screen.getByRole('button', { name: '新会话' }))
  expect(screen.getByRole('region', { name: '发送前目标选择' })).toBeTruthy()
  expect((screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled).toBe(true)
  expect(posts).toHaveLength(1)
  expect(posts[0]).not.toHaveProperty('environment_id')
  expect(posts[0]).not.toHaveProperty('session_id')
}, 20000)

test('初始检查遇到服务暂时不可用时显示系统故障而不是会话过期', async () => {
  const fetchMock = vi.fn(async () => {
    throw new TypeError('Failed to fetch')
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  expect(await screen.findByText(/服务暂时不可用/)).toBeTruthy()
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()
  expect(screen.queryByRole('textbox', { name: '账号' })).toBeNull()
  expect(screen.queryByLabelText('密码')).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test('初始检查返回 5xx 时显示系统暂时故障且可重试', async () => {
  const user = userEvent.setup()
  let calls = 0
  const fetchMock = vi.fn(async () => {
    calls += 1
    return calls === 1 ? json(500, { error: 'internal_error' }) : json(401, { error: 'unauthenticated' })
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  expect(await screen.findByText(/服务暂时不可用/)).toBeTruthy()
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()
  await user.click(screen.getByRole('button', { name: '重试' }))
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
})

test('运行环境加载遇到 5xx 显示系统暂时故障而不是会话过期', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(500, { error: 'internal_error' })
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await userEvent.setup().click(await screen.findByRole('button', { name: '环境与配对' }))
  expect(await screen.findByText(/服务暂时不可用/)).toBeTruthy()
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()
  expect(screen.getByRole('button', { name: '重试' })).toBeTruthy()
})

test('退出登录遇到服务端故障时保持登录状态并提示系统暂时故障', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/auth/logout' && init?.method === 'POST') {
      return json(500, { error: 'internal_error' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  await user.click(screen.getByRole('button', { name: '退出登录' }))
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，退出失败，请稍后重试。',
  )
  expect(screen.getByText('暂无运行环境')).toBeTruthy()
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()
})

test('实时连接收到内部错误 1011 时只重连，不误判会话失效', async () => {
  let sessionCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      sessionCalls += 1
      return sessionCalls === 1 ? json(200, session) : json(500, { error: 'internal_error' })
    }
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const first = FakeWebSocket.instances[0]!
  first.open()
  await screen.findByText('实时连接正常')

  first.serverClose(1011, 'internal_error')
  expect(await screen.findByRole('status')).toHaveProperty(
    'textContent',
    '实时连接已断开，正在重连…',
  )
  expect(screen.getByText('暂无运行环境')).toBeTruthy()
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 3000 })
  expect(screen.queryByText('登录已失效，请重新登录')).toBeNull()

  FakeWebSocket.instances[1]!.serverClose(4401, 'session_revoked')
  expect(await screen.findByText('登录已失效，请重新登录')).toBeTruthy()
})

test('登录页仍可切换深色和浅色模式', async () => {
  const user = userEvent.setup()
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => json(401, { error: 'unauthenticated' })),
  )
  render(<App />)
  await screen.findByRole('textbox', { name: '账号' })
  const toggle = screen.getByRole('switch', { name: '深色模式' })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('false')
})


async function signIn(user: ReturnType<typeof userEvent.setup>) {
  await user.type(await screen.findByRole('textbox', { name: '账号' }), 'alice')
  await user.type(screen.getByLabelText('密码'), 'correct horse battery')
  await user.click(screen.getByRole('button', { name: '登录' }))
}

test('创建接入邀请时携带 CSRF，仅显示一次代码，失败时给出提示', async () => {
  const user = userEvent.setup()
  let failCreate = true
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/pairing/invitations' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      if (failCreate) return json(503, { error: 'internal_error' })
      return json(201, {
        invitation: { id: 'inv_test', status: 'pending', expires_at: 1234567890 },
        code: 'INVITE-TEST-CODE-0123456789abcdef',
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App location={{ protocol: 'https:', host: 'desk.test:8443' }} />)
  await signIn(user)
  await user.click(await screen.findByRole('button', { name: '配对设备' }))
  await screen.findByText('暂无配对邀请')
  const pairing = within(screen.getByRole('region', { name: '配对邀请' }))
  expect(pairing.getByText('https://desk.test:8443')).toBeTruthy()
  expect(pairing.getByText(/目标设备.*系统账号/)).toBeTruthy()
  const command = () => pairing.getByLabelText('配对命令示例').textContent
  const example = command()
  expect(example).toContain('clowder-daemon" pair')
  expect(example).toContain("--server 'https://desk.test:8443'")
  expect(example).toContain('read -rs')
  expect(example).toContain('--account "$(id -un)"')
  expect(fetchMock.mock.calls.filter(([url]) => url === '/api/pairing/invitations')).toHaveLength(0)
  const create = screen.getByRole('button', { name: '创建接入邀请' })

  await user.click(create)
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，创建接入邀请失败，请稍后重试。',
  )
  expect(screen.queryByText('INVITE-TEST-CODE-0123456789abcdef')).toBeNull()

  failCreate = false
  await user.click(create)
  expect(await screen.findByText('INVITE-TEST-CODE-0123456789abcdef')).toBeTruthy()
  expect(screen.getByText('配对邀请代码（仅显示一次）')).toBeTruthy()
  expect(command()).toBe(example)
  expect(screen.queryByRole('alert')).toBeNull()
  await act(async () => {
    FakeWebSocket.instances[0]!.serverMessage({
      type: 'directory',
      environments: [],
      invitations: [{ id: 'inv_test', status: 'claimed', device_name: 'desk', system_account: 'alice' }],
    })
  })
  expect(pairing.queryByText('配对邀请代码（仅显示一次）')).toBeNull()
  expect(pairing.getByRole('button', { name: '批准 desk alice' })).toBeTruthy()
})

test('候选设备和系统账号在批准或拒绝前可见，批准与拒绝都携带 CSRF', async () => {
  const user = userEvent.setup()
  let invitations = [
    {
      id: 'inv_a',
      status: 'claimed',
      device_name: 'laptop',
      system_account: 'alice',
      created_at: 1,
      expires_at: 9999999999,
      environment_id: null,
    },
    {
      id: 'inv_b',
      status: 'claimed',
      device_name: 'laptop',
      system_account: 'bob',
      created_at: 2,
      expires_at: 9999999999,
      environment_id: null,
    },
  ]
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, { invitations })
    if (url === '/api/pairing/inv_a/approve' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      invitations = invitations.map((item) =>
        item.id === 'inv_a' ? { ...item, status: 'approved' } : item,
      )
      return json(200, { invitation: { id: 'inv_a', status: 'approved' } })
    }
    if (url === '/api/pairing/inv_b/reject' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      invitations = invitations.map((item) =>
        item.id === 'inv_b' ? { ...item, status: 'rejected' } : item,
      )
      return json(200, { invitation: { id: 'inv_b', status: 'rejected' } })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await signIn(user)
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  expect(await screen.findByText('laptop · alice')).toBeTruthy()
  expect(screen.getByText('laptop · bob')).toBeTruthy()
  expect(screen.getAllByText('待核对确认')).toHaveLength(2)
  const directory = within(screen.getByRole('region', { name: '运行环境' }))
  expect(directory.getByText(/已认领.*核对设备名与系统账号/)).toBeTruthy()
  const decisions = () => fetchMock.mock.calls.filter(([url]) => String(url).endsWith('/approve'))
  expect(decisions()).toHaveLength(0)
  expect(screen.getByText('inv_a')).toBeTruthy()
  expect(screen.getByText('inv_b')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '批准 laptop alice' }))
  expect(await screen.findByText('已批准，等待 Daemon 完成接入')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '拒绝 laptop bob' }))
  expect(await screen.findByText('已拒绝')).toBeTruthy()
  expect(await directory.findByText(/已批准.*尚未上线/)).toBeTruthy()
  expect(decisions()).toHaveLength(1)
})

test('批准或拒绝失效邀请显示明确失败提示并刷新列表', async () => {
  const user = userEvent.setup()
  let claimed = true
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') {
      return json(200, {
        invitations: [
          {
            id: 'inv_x',
            status: claimed ? 'claimed' : 'expired',
            device_name: 'old-host',
            system_account: 'alice',
            created_at: 1,
            expires_at: 2,
            environment_id: null,
          },
        ],
      })
    }
    if (url === '/api/pairing/inv_x/approve' && init?.method === 'POST') {
      claimed = false
      return json(409, { error: 'invitation_expired' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await signIn(user)
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  await user.click(await screen.findByRole('button', { name: '批准 old-host alice' }))
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '邀请已失效、已被处理或已过期，请刷新后重试。',
  )
  expect(await screen.findByText('已过期')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '批准 old-host alice' })).toBeNull()
})

test('列表区分两台设备的同名账号与同机不同账号，在线离线已撤销状态和撤销操作可见', async () => {
  const user = userEvent.setup()
  let environments = [
    {
      id: 'env_laptop_alice',
      name: 'laptop',
      device_name: 'laptop',
      system_account: 'alice',
      status: 'online',
      schedulable: true,
    },
    {
      id: 'env_desktop_alice',
      name: 'desktop',
      device_name: 'desktop',
      system_account: 'alice',
      status: 'offline',
      schedulable: false,
    },
    {
      id: 'env_laptop_bob',
      name: 'laptop',
      device_name: 'laptop',
      system_account: 'bob',
      status: 'revoked',
      schedulable: false,
    },
  ]
  const revokeCalls: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') return json(200, { environments })
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/environments/env_laptop_alice/revoke' && init?.method === 'POST') {
      revokeCalls.push(url)
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      environments = environments.map((env) =>
        env.id === 'env_laptop_alice' ? { ...env, status: 'revoked', schedulable: false } : env,
      )
      return json(200, { environment: { id: 'env_laptop_alice', status: 'revoked', connection_generation: 1 } })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await signIn(user)
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  expect(await screen.findByText('env_laptop_alice')).toBeTruthy()
  expect(screen.getByText('env_desktop_alice')).toBeTruthy()
  expect(screen.getByText('env_laptop_bob')).toBeTruthy()
  expect(screen.getAllByText('laptop')).toHaveLength(2)
  expect(screen.getByText('desktop')).toBeTruthy()
  expect(screen.getAllByText('系统账号：alice')).toHaveLength(2)
  expect(screen.getByText('系统账号：bob')).toBeTruthy()
  expect(screen.getByText('在线')).toBeTruthy()
  expect(screen.getByText('离线')).toBeTruthy()
  expect(screen.getByText('已撤销')).toBeTruthy()

  const revokeButtons = screen.getAllByRole('button', { name: '撤销' })
  expect(revokeButtons).toHaveLength(2)
  const aliceRow = screen.getByText('env_laptop_alice').closest('li')!
  await user.click(within(aliceRow).getByRole('button', { name: '撤销' }))
  const confirm = await screen.findByRole('button', { name: '确认撤销' })
  await user.click(confirm)
  await waitFor(() => expect(revokeCalls).toEqual(['/api/environments/env_laptop_alice/revoke']))
  await waitFor(() => expect(screen.getAllByText('已撤销')).toHaveLength(2))
})

test('撤销失败时保留列表并提示系统故障', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(401, { error: 'unauthenticated' })
    if (url === '/api/auth/login' && init?.method === 'POST') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [
          {
            id: 'env_keep',
            name: 'keep-device',
            device_name: 'keep-device',
            system_account: 'alice',
            status: 'online',
            schedulable: true,
          },
        ],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/environments/env_keep/revoke' && init?.method === 'POST') {
      return json(500, { error: 'internal_error' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await signIn(user)
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  const row = (await screen.findByText('env_keep')).closest('li')!
  await user.click(within(row).getByRole('button', { name: '撤销' }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，撤销运行环境失败，请稍后重试。',
  )
  expect(screen.getByText('env_keep')).toBeTruthy()
  expect(screen.getByText('在线')).toBeTruthy()
})

test('实时目录消息更新在线离线重连撤销和候选设备', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  const user = userEvent.setup()
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  await screen.findByText('暂无运行环境')
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await screen.findByText('实时连接正常')

  const environment = (status: string) => ({
    id: 'env_live',
    name: 'live-device',
    device_name: 'live-device',
    system_account: 'alice',
    status,
    schedulable: status === 'online',
  })
  const invitation = (status: string) => ({
    id: 'inv_live',
    status,
    device_name: 'live-device',
    system_account: 'alice',
    created_at: 1,
    expires_at: 9999999999,
    environment_id: null,
  })

  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [environment('offline')],
      invitations: [invitation('claimed')],
    })
  })
  expect(await screen.findByText('env_live')).toBeTruthy()
  expect(screen.getByText('离线')).toBeTruthy()
  expect(screen.getByText(/已配对.*启动 Daemon/)).toBeTruthy()
  expect(screen.getByText('live-device · alice')).toBeTruthy()
  expect(screen.getByRole('button', { name: '批准 live-device alice' })).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '返回对话' }))
  expect(screen.queryByRole('button', { name: '配对设备' })).toBeNull()
  await user.click(screen.getByRole('button', { name: '环境与配对' }))
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [environment('online')],
      invitations: [invitation('consumed')],
    })
  })
  expect(await screen.findByText('在线')).toBeTruthy()
  expect(screen.getByText(/已上线.*返回对话/)).toBeTruthy()
  expect(screen.queryByText(/已配对.*启动 Daemon/)).toBeNull()
  expect(screen.getByText('已完成')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '批准 live-device alice' })).toBeNull()

  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [environment('revoked')],
      invitations: [invitation('rejected')],
    })
  })
  expect(await screen.findByText('已撤销')).toBeTruthy()
  expect(screen.getByText('已拒绝')).toBeTruthy()
  const row = screen.getByText('env_live').closest('li')!
  expect(within(row).queryByRole('button', { name: '撤销' })).toBeNull()
})

test('配对邀请加载失败显示系统故障并可重试', async () => {
  const user = userEvent.setup()
  let pairingCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') {
      pairingCalls += 1
      return pairingCalls === 1 ? json(500, { error: 'internal_error' }) : json(200, emptyPairing)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  expect(await screen.findByText(/无法加载配对邀请/)).toBeTruthy()
  expect(screen.queryByText(/登录已失效/)).toBeNull()
  const retry = screen.getByRole('button', { name: '重试' })
  await user.click(retry)
  expect(await screen.findByText('暂无配对邀请')).toBeTruthy()
})

test('首次连接时晚到的 REST 快照不覆盖更早到达的 WSS 目录更新', async () => {
  let resolveEnvironments!: (response: Response) => void
  let resolvePairing!: (response: Response) => void
  const environmentsResponse = new Promise<Response>((resolve) => {
    resolveEnvironments = resolve
  })
  const pairingResponse = new Promise<Response>((resolve) => {
    resolvePairing = resolve
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return environmentsResponse
    if (url === '/api/pairing') return pairingResponse
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await screen.findByText('实时连接正常')

  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [
        {
          id: 'env_ws_new',
          name: 'ws-device',
          device_name: 'ws-device',
          system_account: 'alice',
          status: 'online',
          schedulable: true,
        },
      ],
      invitations: [
        {
          id: 'inv_ws_new',
          status: 'claimed',
          device_name: 'ws-device',
          system_account: 'alice',
          created_at: 1,
          expires_at: 9999999999,
          environment_id: null,
        },
      ],
    })
  })
  expect(await screen.findByText('env_ws_new')).toBeTruthy()
  expect(screen.getByText('在线')).toBeTruthy()
  expect(screen.getByText('ws-device · alice')).toBeTruthy()

  await act(async () => {
    resolveEnvironments(
      json(200, {
        environments: [
          {
            id: 'env_rest_stale',
            name: 'rest-device',
            device_name: 'rest-device',
            system_account: 'alice',
            status: 'offline',
            schedulable: false,
          },
        ],
      }),
    )
    resolvePairing(
      json(200, {
        invitations: [
          {
            id: 'inv_rest_stale',
            status: 'pending',
            device_name: null,
            system_account: null,
            created_at: 1,
            expires_at: 9999999999,
            environment_id: null,
          },
        ],
      }),
    )
    await Promise.all([environmentsResponse, pairingResponse])
    await new Promise((resolve) => setTimeout(resolve, 0))
  })

  expect(screen.getByText('env_ws_new')).toBeTruthy()
  expect(screen.getByText('在线')).toBeTruthy()
  expect(screen.getByText('ws-device · alice')).toBeTruthy()
  expect(screen.queryByText('env_rest_stale')).toBeNull()
  expect(screen.queryByText('inv_rest_stale')).toBeNull()
  expect(screen.queryByText('等待 Daemon 接入')).toBeNull()
})

test('重连后使用新的 WSS 目录快照恢复可见状态', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const first = FakeWebSocket.instances[0]!
  first.open()
  await screen.findByText('实时连接正常')

  const directory = (status: string) => ({
    type: 'directory',
    environments: [
      {
        id: 'env_reconnect',
        name: 'reconnect-device',
        device_name: 'reconnect-device',
        system_account: 'alice',
        status,
        schedulable: status === 'online',
      },
    ],
    invitations: [],
  })
  await act(async () => {
    first.serverMessage(directory('online'))
  })
  expect(await screen.findByText('在线')).toBeTruthy()

  first.serverClose(1006, '')
  expect(await screen.findByRole('status')).toHaveProperty(
    'textContent',
    '实时连接已断开，正在重连…',
  )
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 4000 })
  const second = FakeWebSocket.instances[1]!
  second.open()
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  await act(async () => {
    second.serverMessage(directory('revoked'))
  })
  expect(await screen.findByText('已撤销')).toBeTruthy()
  expect(screen.queryByText('在线')).toBeNull()
  expect(
    within(screen.getByText('env_reconnect').closest('li')!).queryByRole('button', { name: '撤销' }),
  ).toBeNull()
})

const targetEnvironments = [
  {
    id: 'env_laptop_alice',
    name: 'laptop',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'online',
    schedulable: true,
    connection_generation: 1,
  },
  {
    id: 'env_desktop_alice',
    name: 'desktop',
    device_name: 'desktop',
    system_account: 'alice',
    status: 'online',
    schedulable: true,
    connection_generation: 1,
  },
  {
    id: 'env_laptop_bob',
    name: 'laptop',
    device_name: 'laptop',
    system_account: 'bob',
    status: 'offline',
    schedulable: false,
    connection_generation: null,
  },
]

function targetFetch(options?: {
  disallowCheck?: boolean
  onCheck?: (body: { instance_id: string; directory: string }, init: RequestInit | undefined) => Promise<Response> | Response
  instancesFor?: (environmentId: string) => unknown
}) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: targetEnvironments })
    if (url === '/api/pairing') return json(200, emptyPairing)
    const instancesMatch = /^\/api\/environments\/([^/]+)\/instances$/.exec(url)
    if (instancesMatch) {
      const environmentId = decodeURIComponent(instancesMatch[1]!)
      const body = options?.instancesFor
        ? options.instancesFor(environmentId)
        : {
            environment: { id: environmentId, connection_generation: 1 },
            instances: [
              {
                id: 'opencode-work',
                tool: 'opencode',
                tool_label: 'OpenCode',
                system_account: 'alice',
                status: 'available',
              },
            ],
          }
      return json(200, body)
    }
    const checkMatch = /^\/api\/environments\/([^/]+)\/target\/check$/.exec(url)
    if (checkMatch && init?.method === 'POST') {
      const environmentId = decodeURIComponent(checkMatch[1]!)
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe('csrf-token-123')
      const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
      if (options?.onCheck) return options.onCheck(body, init)
      return json(200, {
        target: {
          environment_id: environmentId,
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: body.directory === '/work/a' ? '/real/work/a' : body.directory,
          connection_generation: 1,
        },
        models: [
          {
            provider_id: 'litellm',
            id: 'glm--glm-5.4',
            name: 'GLM 5.4',
            variants: [],
            tools: true,
          },
          {
            provider_id: 'litellm',
            id: 'claude-sonnet',
            name: 'Claude Sonnet',
            variants: ['low', 'high'],
            tools: false,
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
}

test('发送前目标选择按真实环境核对设备账号与实例，只展示实际模型和思考强度', async () => {
  const user = userEvent.setup()
  vi.stubGlobal('fetch', targetFetch())

  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  const envSelect = await target.findByRole('combobox', { name: '运行环境' })
  await user.click(envSelect)
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))

  expect(await target.findByText('env_laptop_alice')).toBeTruthy()
  expect(target.getAllByText('系统账号：alice').length).toBeGreaterThanOrEqual(1)
  const instanceList = await target.findByRole('list', { name: '实例核对' })
  expect(within(instanceList).getByText('OpenCode · opencode-work')).toBeTruthy()
  expect(within(instanceList).getByText('系统账号：alice')).toBeTruthy()

  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/a')
  await user.click(target.getByRole('button', { name: '校验目录' }))

  expect(await target.findByText('实际目录：「/real/work/a」')).toBeTruthy()
  const modelSelect = await target.findByRole('combobox', { name: '模型' })
  await user.click(modelSelect)
  await user.click(await screen.findByRole('option', { name: /GLM 5\.4.*提供方：litellm.*模型 ID：glm--glm-5\.4/ }))
  expect(target.getByText('该模型声明支持工具调用。')).toBeTruthy()
  expect(target.getByText('该模型未声明思考强度选项，不提供额外参数。')).toBeTruthy()
  expect(target.queryByRole('combobox', { name: '思考强度' })).toBeNull()

  await user.click(target.getByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /Claude Sonnet.*提供方：litellm.*模型 ID：claude-sonnet/ }))
  expect(target.getByText('该模型未声明工具调用能力，不提供相关选项。')).toBeTruthy()
  await user.click(await target.findByRole('combobox', { name: '思考强度' }))
  expect(await screen.findByRole('option', { name: 'low' })).toBeTruthy()
  expect(screen.getByRole('option', { name: 'high' })).toBeTruthy()
  expect(screen.queryByRole('option', { name: 'default' })).toBeNull()
  await user.click(screen.getByRole('option', { name: 'high' }))
  expect(target.getByRole('combobox', { name: '思考强度' }).textContent).toContain('high')
})

test('切换环境、实例或环境掉线时丢弃旧目录校验结果，不污染当前目标', async () => {
  const user = userEvent.setup()
  let resolveOldCheck!: (response: Response) => void
  const oldCheck = new Promise<Response>((resolve) => {
    resolveOldCheck = resolve
  })
  let checkCalls = 0
  const fetchMock = targetFetch({
    instancesFor: (environmentId) => ({
      environment: { id: environmentId, connection_generation: 1 },
      instances: [
        {
          id: 'review',
          tool: 'codex',
          tool_label: 'Codex',
          system_account: 'alice',
          status: 'available',
        },
        {
          id: 'audit',
          tool: 'codex',
          tool_label: 'Codex',
          system_account: 'alice',
          status: 'available',
        },
        {
          id: 'codex-alt',
          tool: 'opencode',
          tool_label: 'OpenCode',
          system_account: 'alice',
          status: 'available',
        },
      ],
    }),
    onCheck: () => {
      checkCalls += 1
      if (checkCalls === 1) return oldCheck
      return json(200, {
        target: {
          environment_id: 'env_desktop_alice',
          instance_id: 'review',
          directory: '/work/b',
          canonical_directory: '/real/work/b',
          connection_generation: 1,
        },
        models: [
          {
            provider_id: 'litellm',
            id: 'desktop-model',
            name: 'Desktop Model',
            variants: [],
            tools: true,
          },
        ],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /Codex · review/ }))
  expect(target.getByText(/Clowder 目前以只读模式启动 Codex.*适合审阅.*写入.*另行确认/)).toBeTruthy()
  expect(checkCalls).toBe(0)
  await user.type(target.getByLabelText('工作目录'), '/work/a')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(target.getByRole('button', { name: '校验目录' }).getAttribute('aria-busy')).toBe('true')

  // Switch to another environment before the old response arrives.
  await user.click(target.getByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /desktop · alice.*env_desktop_alice/ }))
  await act(async () => {
    resolveOldCheck(
      json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: 'review',
          directory: '/work/a',
          canonical_directory: '/old/work/a',
          connection_generation: 1,
        },
        models: [
          {
            provider_id: 'litellm',
            id: 'stale-model',
            name: 'Stale Model',
            variants: ['stale-variant'],
            tools: true,
          },
        ],
      }),
    )
    await oldCheck
  })
  expect(target.queryByText(/只读模式/)).toBeNull()
  expect(target.queryByText('实际目录：「/old/work/a」')).toBeNull()
  expect(target.queryByText(/Stale Model/)).toBeNull()
  expect(target.queryByRole('combobox', { name: '思考强度' })).toBeNull()

  // Validate desktop, then switch instance: old validated options must disappear.
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /Codex · review/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/b')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/b」')).toBeTruthy()
  expect(target.getByRole('combobox', { name: '模型' })).toBeTruthy()

  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /Codex · audit/ }))
  expect(target.queryByText('实际目录：「/real/work/b」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.getByText(/只读模式/)).toBeTruthy()

  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · codex-alt/ }))
  expect(target.queryByText(/只读模式/)).toBeNull()
  expect(target.queryByText('实际目录：「/real/work/b」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()

  // Re-select and validate, then push a WSS status change for the selected environment.
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /Codex · review/ }))
  const directory = target.getByLabelText('工作目录')
  await user.clear(directory)
  await user.type(directory, '/work/b')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByRole('combobox', { name: '模型' })).toBeTruthy()
  expect(target.getByText(/只读模式/)).toBeTruthy()
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: targetEnvironments.map((env) =>
        env.id === 'env_desktop_alice' ? { ...env, status: 'offline', schedulable: false } : env,
      ),
      invitations: [],
    })
  })
  expect(await target.findByText(/该运行环境已离线，无法查询实例或校验目录/)).toBeTruthy()
  expect(target.queryByText(/只读模式/)).toBeNull()
  expect(target.queryByText('实际目录：「/real/work/b」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
})

test('目标选择显示空列表与未安装工具提示，键盘选择和深浅色可用', async () => {
  const user = userEvent.setup()
  let environments: unknown[] = []
  const instances = (environmentId: string) => ({
    environment: { id: environmentId, connection_generation: 1 },
    instances: [
      {
        id: 'opencode-work',
        tool: 'opencode',
        tool_label: 'OpenCode',
        system_account: 'alice',
        status: 'available',
      },
      {
        id: 'opencode-missing',
        tool: 'opencode',
        tool_label: 'OpenCode',
        system_account: 'alice',
        status: 'not_installed',
      },
    ],
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments })
    if (url === '/api/pairing') return json(200, emptyPairing)
    const match = /^\/api\/environments\/([^/]+)\/instances$/.exec(url)
    if (match) return json(200, instances(decodeURIComponent(match[1]!)))
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  const emptyTarget = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  expect(await emptyTarget.findByText('暂无可选运行环境')).toBeTruthy()
  expect(emptyTarget.queryByRole('combobox', { name: '运行环境' })).toBeNull()

  cleanup()
  environments = targetEnvironments
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  const envSelect = await target.findByRole('combobox', { name: '运行环境' })
  envSelect.focus()
  await user.keyboard('{Enter}')
  const offline = await screen.findByRole('option', { name: /laptop · bob.*离线/ })
  expect(offline.getAttribute('aria-disabled')).toBe('true')
  const firstOption = await screen.findByRole('option', {
    name: /laptop · alice.*env_laptop_alice/,
  })
  await waitFor(() => expect(document.activeElement).toBe(firstOption))
  await user.keyboard('{Enter}')
  await waitFor(() => expect(target.getByText('env_laptop_alice')).toBeTruthy())

  const instanceList = await target.findByRole('list', { name: '实例核对' })
  expect(within(instanceList).getByText('OpenCode · opencode-missing')).toBeTruthy()
  expect(within(instanceList).getByText('工具未安装')).toBeTruthy()
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  const missing = await screen.findByRole('option', { name: /OpenCode · opencode-missing.*工具未安装/ })
  expect(missing.getAttribute('aria-disabled')).toBe('true')
  await user.keyboard('{Escape}')

  const theme = screen.getByRole('switch', { name: '深色模式' })
  await user.click(theme)
  expect(document.documentElement.dataset.theme).toBe('dark')
  await user.click(theme)
  expect(document.documentElement.dataset.theme).toBe('light')
})

test('无效目录、工具未登录、网络失败和未登录会话分别给出明确提示', async () => {
  const user = userEvent.setup()
  let mode: 'invalid' | 'login_required' | 'network' | 'tool_login' = 'invalid'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [targetEnvironments[0]] })
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: 1 },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      if (mode === 'invalid') return json(422, { error: 'invalid_directory' })
      if (mode === 'tool_login') return json(409, { error: 'login_unavailable' })
      if (mode === 'network') throw new TypeError('Failed to fetch')
      return json(401, { error: 'unauthenticated' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  const directory = target.getByLabelText('工作目录')
  await user.type(directory, '/outside')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('目录无效、不存在或不在该实例允许的范围内。')).toBeTruthy()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()

  mode = 'tool_login'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText(/Agent 工具未登录或上游凭据不可用/)).toBeTruthy()

  mode = 'network'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText(/无法连接服务器，目录校验失败/)).toBeTruthy()

  mode = 'login_required'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await screen.findByText('登录已失效，请重新登录')).toBeTruthy()
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
})

test('切换环境后迟到的实例错误体不会覆盖新环境实例（B04）', async () => {
  const user = userEvent.setup()
  let resolveDelayedError!: (value: { error: string }) => void
  const delayedErrorBody = new Promise<{ error: string }>((resolve) => {
    resolveDelayedError = resolve
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: targetEnvironments })
    if (url === '/api/pairing') return json(200, emptyPairing)
    const match = /^\/api\/environments\/([^/]+)\/instances$/.exec(url)
    if (match) {
      const envId = decodeURIComponent(match[1]!)
      if (envId === 'env_laptop_alice') {
        return {
          ok: false,
          status: 502,
          json: () => delayedErrorBody,
        } as unknown as Response
      }
      return json(200, {
        environment: { id: envId, connection_generation: 1 },
        instances: [
          {
            id: 'desktop-instance',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await waitFor(() =>
    expect(fetchMock.mock.calls.some(([url]) => String(url).includes('env_laptop_alice/instances'))).toBe(true),
  )
  // Switch to environment B before environment A's error body resolves.
  await user.click(target.getByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /desktop · alice.*env_desktop_alice/ }))
  const listB = await target.findByRole('list', { name: '实例核对' })
  expect(within(listB).getByText('OpenCode · desktop-instance')).toBeTruthy()
  await act(async () => {
    resolveDelayedError({ error: 'query_failed' })
    await delayedErrorBody
    await Promise.resolve()
  })
  expect(within(target.getByRole('list', { name: '实例核对' })).getByText('OpenCode · desktop-instance')).toBeTruthy()
  expect(target.queryByText(/查询失败/)).toBeNull()
})

test('实时连接中断清空旧实例与模型，重连后重新加载实例并要求重新校验（B03）', async () => {
  const user = userEvent.setup()
  let instancesCalls = 0
  let checkCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [targetEnvironments[0]] })
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      instancesCalls += 1
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: 1 },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
          ...(instancesCalls > 1
            ? [
                {
                  id: 'opencode-new',
                  tool: 'opencode',
                  tool_label: 'OpenCode',
                  system_account: 'alice',
                  status: 'available',
                },
              ]
            : []),
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      checkCalls += 1
      const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: body.directory,
          connection_generation: 1,
        },
        models: [
          {
            provider_id: 'litellm',
            id: `model-${checkCalls}`,
            name: `Model ${checkCalls}`,
            variants: [],
            tools: true,
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const firstSocket = FakeWebSocket.instances[0]!
  firstSocket.open()
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/reconnect')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/reconnect」')).toBeTruthy()
  await user.click(await target.findByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /Model 1/ }))
  expect(target.getByText('该模型声明支持工具调用。')).toBeTruthy()

  firstSocket.serverClose(1006, '')
  expect(await target.findByText(/实时连接已断开，目录状态可能过期/)).toBeTruthy()
  expect(target.queryByText('实际目录：「/work/reconnect」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()
  expect(target.queryByText(/正在读取该运行环境的 Agent 实例/)).toBeNull()

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 4000 })
  const secondSocket = FakeWebSocket.instances[1]!
  secondSocket.open()
  await act(async () => {
    secondSocket.serverMessage({
      type: 'directory',
      environments: [targetEnvironments[0]],
      invitations: [],
    })
  })
  const list = await target.findByRole('list', { name: '实例核对' })
  expect(within(list).getByText('OpenCode · opencode-new')).toBeTruthy()
  expect(target.queryByText('实际目录：「/work/reconnect」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(instancesCalls).toBeGreaterThanOrEqual(2)

  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/reconnect」')).toBeTruthy()
  await user.click(await target.findByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /Model 2/ }))
  expect(checkCalls).toBe(2)
})

test('工作目录首尾空格原样发送并用于绑定，不静默修改路径（B05）', async () => {
  const user = userEvent.setup()
  const sent: string[] = []
  const fetchMock = targetFetch({
    onCheck: (body) => {
      sent.push(body.directory)
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: `/real${body.directory}`,
          connection_generation: 1,
        },
        models: [],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  const directory = target.getByLabelText('工作目录')
  await user.type(directory, '/work/project ')
  expect((directory as HTMLInputElement).value).toBe('/work/project ')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await waitFor(() =>
    expect(target.getByText(/实际目录：「\/real\/work\/project/).textContent).toBe(
      '实际目录：「/real/work/project 」',
    ),
  )
  expect(sent).toEqual(['/work/project '])

  await user.clear(directory)
  await user.type(directory, '/work/project')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await waitFor(() =>
    expect(target.getByText(/实际目录：「\/real\/work\/project/).textContent).toBe(
      '实际目录：「/real/work/project」',
    ),
  )
  expect(sent).toEqual(['/work/project ', '/work/project'])
})

test('空实例、已撤销环境过滤与工具暂时不可用提示（S2/N2/S6）', async () => {
  const user = userEvent.setup()
  const environments = [
    { ...targetEnvironments[0] },
    { ...targetEnvironments[2], id: 'env_revoked_target', status: 'revoked', schedulable: false },
  ]
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments })
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, { environment: { id: 'env_laptop_alice', connection_generation: 1 }, instances: [] })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      return json(409, { error: 'tool_unavailable' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  const envSelect = await target.findByRole('combobox', { name: '运行环境' })
  await user.click(envSelect)
  expect(await screen.findByRole('option', { name: /laptop · alice/ })).toBeTruthy()
  expect(screen.queryByRole('option', { name: /env_revoked_target/ })).toBeNull()
  await user.click(screen.getByRole('option', { name: /laptop · alice/ }))
  expect(await target.findByText('暂无 Agent 实例')).toBeTruthy()
  expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()

  // All-revoked environments render the empty state; the management list still keeps records.
  cleanup()
  fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, { environments: [{ ...environments[1] }] })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    throw new Error('unexpected request ' + url)
  })
  render(<App />)
  const target2 = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  expect(await target2.findByText('暂无可选运行环境')).toBeTruthy()
  expect(target2.queryByRole('combobox', { name: '运行环境' })).toBeNull()
  cleanup()

  // Tool start failure is a distinct error category/message from not installed.
  fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, { environments: [targetEnvironments[0]] })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: 1 },
        instances: [
          {
            id: 'opencode-broken',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      return json(409, { error: 'tool_unavailable' })
    }
    throw new Error('unexpected request ' + url)
  })
  render(<App />)
  const target3 = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target3.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
  await target3.findByRole('list', { name: '实例核对' })
  await user.click(target3.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-broken/ }))
  await user.type(target3.getByLabelText('工作目录'), '/work')
  await user.click(target3.getByRole('button', { name: '校验目录' }))
  expect(await target3.findByText('Agent 工具暂时不可用或启动失败，请稍后重试。')).toBeTruthy()
})


test('Daemon 连接代次变化时浏览器清空旧实例与校验，迟到响应不能恢复旧结果（B09）', async () => {
  const user = userEvent.setup()
  let generation = 1
  let resolveLateCheck!: (response: Response) => void
  const lateCheck = new Promise<Response>((resolve) => {
    resolveLateCheck = resolve
  })
  let checkCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [{ ...targetEnvironments[0], connection_generation: generation }],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: generation },
        instances: [
          {
            id: generation === 1 ? 'opencode-old' : generation === 2 ? 'opencode-new' : 'opencode-newest',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      checkCalls += 1
      const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
      if (checkCalls === 1) {
        return json(200, {
          target: {
            environment_id: 'env_laptop_alice',
            instance_id: body.instance_id,
            directory: body.directory,
            canonical_directory: body.directory,
            connection_generation: 1,
          },
          models: [
            { provider_id: 'litellm', id: 'old-model', name: 'Old Model', variants: [], tools: true },
          ],
        })
      }
      return lateCheck
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  let list = await target.findByRole('list', { name: '实例核对' })
  expect(within(list).getByText('OpenCode · opencode-old')).toBeTruthy()
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-old/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/gen')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/gen」')).toBeTruthy()
  expect(target.getByRole('combobox', { name: '模型' })).toBeTruthy()

  // Replace the Daemon connection: same environment id and still online, new generation.
  generation = 2
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [{ ...targetEnvironments[0], connection_generation: 2 }],
      invitations: [],
    })
  })
  expect(target.queryByText('实际目录：「/work/gen」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  await waitFor(() => expect(target.queryByText('实际目录：「/work/gen」')).toBeNull())
  list = await target.findByRole('list', { name: '实例核对' })
  expect(within(list).getByText('OpenCode · opencode-new')).toBeTruthy()
  expect(within(list).queryByText('OpenCode · opencode-old')).toBeNull()

  // Start a validation under generation 2, then replace again; its late response must be ignored.
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-new/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await waitFor(() => expect(checkCalls).toBe(2))
  generation = 3
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [{ ...targetEnvironments[0], connection_generation: 3 }],
      invitations: [],
    })
  })
  list = await target.findByRole('list', { name: '实例核对' })
  expect(within(list).getByText('OpenCode · opencode-newest')).toBeTruthy()
  await act(async () => {
    resolveLateCheck(
      json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: 'opencode-new',
          directory: '/work/gen',
          canonical_directory: '/work/gen',
          connection_generation: 2,
        },
        models: [
          { provider_id: 'litellm', id: 'late-model', name: 'Late Model', variants: [], tools: true },
        ],
      }),
    )
    await lateCheck
    await Promise.resolve()
  })
  expect(target.queryByText('实际目录：「/work/gen」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
})

test('超长目录和含控制字符目录给出明确字段错误，不误报网络失败且清空旧选项（B12）', async () => {
  const user = userEvent.setup()
  let checkCalls = 0
  const fetchMock = targetFetch({
    onCheck: () => {
      checkCalls += 1
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: 'opencode-work',
          directory: '/work/a',
          canonical_directory: '/real/work/a',
          connection_generation: 1,
        },
        models: [
          { provider_id: 'litellm', id: 'glm--glm-5.4', name: 'GLM 5.4', variants: [], tools: true },
        ],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  const directory = target.getByLabelText('工作目录')
  await user.type(directory, '/work/a')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByRole('combobox', { name: '模型' })).toBeTruthy()
  expect(checkCalls).toBe(1)

  fireEvent.change(directory, { target: { value: '/' + 'a'.repeat(4096) } })
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('工作目录过长（最多 4096 个字符），请缩短后重试。'),
  ).toBeTruthy()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByText(/查询失败/)).toBeNull()
  expect(checkCalls).toBe(1)

  fireEvent.change(directory, { target: { value: '/work/\u0007bad' } })
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('工作目录不能包含控制字符，请检查输入。')).toBeTruthy()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByText(/查询失败/)).toBeNull()
  expect(checkCalls).toBe(1)

  // N3: C1 control character U+0085 is also rejected locally.
  fireEvent.change(directory, { target: { value: '/work/\u0085bad' } })
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('工作目录不能包含控制字符，请检查输入。')).toBeTruthy()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByText(/查询失败/)).toBeNull()
  expect(checkCalls).toBe(1)
})

test('模型选择值对 provider_id/id 含斜杠的组合无歧义（S8）', async () => {
  const user = userEvent.setup()
  const fetchMock = targetFetch({
    onCheck: () => {
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: 'opencode-work',
          directory: '/work/a',
          canonical_directory: '/real/work/a',
          connection_generation: 1,
        },
        models: [
          { provider_id: 'a/b', id: 'c', name: 'Same Model', variants: [], tools: true },
          { provider_id: 'a', id: 'b/c', name: 'Same Model', variants: [], tools: false },
        ],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/a')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await target.findByRole('combobox', { name: '模型' })
  await user.click(target.getByRole('combobox', { name: '模型' }))
  const firstOption = await screen.findByRole('option', {
    name: /Same Model.*提供方：a\/b.*模型 ID：c/,
  })
  const secondOption = screen.getByRole('option', {
    name: /Same Model.*提供方：a.*模型 ID：b\/c/,
  })
  expect(firstOption).toBeTruthy()
  expect(secondOption).toBeTruthy()
  await user.click(firstOption)
  expect(target.getByText('已选模型：提供方 a/b · 模型 ID c')).toBeTruthy()
  expect(target.getByText('该模型声明支持工具调用。')).toBeTruthy()
  await user.click(target.getByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /Same Model.*提供方：a.*模型 ID：b\/c/ }))
  expect(target.getByText('已选模型：提供方 a · 模型 ID b/c')).toBeTruthy()
  expect(target.getByText('该模型未声明工具调用能力，不提供相关选项。')).toBeTruthy()
})


test('目录校验请求携带并核对浏览器选定的连接代次，代次冲突作废选择并重载（B13）', async () => {
  const user = userEvent.setup()
  let generation = 1
  const checkBodies: { instance_id: string; directory: string; connection_generation: number }[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [{ ...targetEnvironments[0], connection_generation: generation }],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: generation },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as {
        instance_id: string
        directory: string
        connection_generation: number
      }
      checkBodies.push(body)
      if (body.connection_generation === 1) {
        return json(409, { error: 'target_generation_mismatch' })
      }
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: body.directory,
          connection_generation: 2,
        },
        models: [
          { provider_id: 'litellm', id: 'gen2-model', name: 'Gen2 Model', variants: [], tools: true },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/b13')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText(/运行环境连接已变化，旧选择已作废/)).toBeTruthy()
  expect(checkBodies[0]).toEqual({
    instance_id: 'opencode-work',
    directory: '/work/b13',
    connection_generation: 1,
  })
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).toContain('请选择')
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()

  // Server generation is now 2; WSS directory update triggers reload and rebind.
  generation = 2
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [{ ...targetEnvironments[0], connection_generation: 2 }],
      invitations: [],
    })
  })
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/b13」')).toBeTruthy()
  expect(checkBodies[1]?.connection_generation).toBe(2)
})

test('相同实例 ID 跨连接代次变化时仍无条件清空实例选择（N5）', async () => {
  const user = userEvent.setup()
  let generation = 1
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [{ ...targetEnvironments[0], connection_generation: generation }],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: generation },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: body.directory,
          connection_generation: generation,
        },
        models: [{ provider_id: 'litellm', id: 'm1', name: 'Model 1', variants: [], tools: true }],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).toContain('opencode-work')
  await user.type(target.getByLabelText('工作目录'), '/work/n5')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/n5」')).toBeTruthy()

  generation = 2
  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [{ ...targetEnvironments[0], connection_generation: 2 }],
      invitations: [],
    })
  })
  await target.findByRole('list', { name: '实例核对' })
  expect(target.queryByText('实际目录：「/work/n5」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).toContain('请选择')
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).not.toContain('opencode-work')
})


test('缺失、零、负数、非整数及非安全整数连接代次禁止实例请求和目录提交，且不显示读取中（S15）', async () => {
  const user = userEvent.setup()
  const invalidGenerations: (number | string | null | undefined)[] = [
    undefined,
    null,
    0,
    -1,
    1.5,
    '1',
    Number.MAX_SAFE_INTEGER + 1,
  ]
  for (const invalid of invalidGenerations) {
    let instancesCalls = 0
    let checkCalls = 0
    const environment = { ...targetEnvironments[0] }
    if (invalid === undefined) {
      delete (environment as { connection_generation?: unknown }).connection_generation
    } else {
      ;(environment as { connection_generation?: unknown }).connection_generation = invalid
    }
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/auth/session') return json(200, session)
      if (url === '/api/environments') return json(200, { environments: [environment] })
      if (url === '/api/pairing') return json(200, emptyPairing)
      if (url.endsWith('/instances')) {
        instancesCalls += 1
        return json(200, {
          environment: { id: 'env_laptop_alice', connection_generation: 1 },
          instances: [],
        })
      }
      if (url.endsWith('/target/check') && init?.method === 'POST') {
        checkCalls += 1
        return json(500, { error: 'unexpected' })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<App />)
    const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
    await user.click(await target.findByRole('combobox', { name: '运行环境' }))
    await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
    expect(
      await target.findByText(/该运行环境缺少有效的连接代次/),
    ).toBeTruthy()
    expect(target.queryByText(/正在读取该运行环境的 Agent 实例/)).toBeNull()
    expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()
    expect(target.queryByRole('button', { name: '校验目录' })).toBeNull()
    expect(instancesCalls).toBe(0)
    expect(checkCalls).toBe(0)
    cleanup()
  }
})


test('同环境同实例 ID 代次切换首次渲染隐藏旧实例与校验，且不能产生新代次请求（B20）', async () => {
  const user = userEvent.setup()
  let generation = 1
  let instancesCalls = 0
  let checkCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [{ ...targetEnvironments[0], connection_generation: generation }],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) {
      instancesCalls += 1
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: generation },
        instances: [
          {
            id: 'opencode-work',
            tool: 'opencode',
            tool_label: 'OpenCode',
            system_account: 'alice',
            status: 'available',
          },
        ],
      })
    }
    if (url.endsWith('/target/check') && init?.method === 'POST') {
      checkCalls += 1
      const body = JSON.parse(String(init.body)) as {
        instance_id: string
        directory: string
        connection_generation: number
      }
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: body.directory,
          connection_generation: body.connection_generation,
        },
        models: [
          {
            provider_id: 'litellm',
            id: `model-${body.connection_generation}`,
            name: `Model ${body.connection_generation}`,
            variants: [],
            tools: true,
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  type LayoutSnapshot = {
    text: string
    forms: number
    validateButtons: number
    instanceList: boolean
    instanceSelect: boolean
    modelSelect: boolean
    instancesCalls: number
  }
  const layoutSnapshots: LayoutSnapshot[] = []
  let probeVersion = 0
  const probeListeners = new Set<() => void>()
  function bumpProbe() {
    probeVersion += 1
    for (const listener of probeListeners) listener()
  }
  function CommitProbe({ children }: { children: ReactNode }) {
    useSyncExternalStore(
      (listener) => {
        probeListeners.add(listener)
        return () => probeListeners.delete(listener)
      },
      () => probeVersion,
    )
    const ref = useRef<HTMLDivElement>(null)
    useLayoutEffect(() => {
      const root = ref.current
      if (!root) return
      layoutSnapshots.push({
        text: root.textContent ?? '',
        forms: root.querySelectorAll('form').length,
        validateButtons: Array.from(root.querySelectorAll('button')).filter((button) =>
          button.textContent?.includes('校验目录'),
        ).length,
        instanceList: root.querySelector('[aria-label="实例核对"]') !== null,
        instanceSelect: Array.from(root.querySelectorAll('span')).some(
          (span) => span.textContent === 'Agent 实例',
        ),
        modelSelect: Array.from(root.querySelectorAll('span')).some(
          (span) => span.textContent === '模型',
        ),
        instancesCalls,
      })
    })
    return <div ref={ref}>{children}</div>
  }
  vi.stubGlobal('fetch', fetchMock)
  render(
    <CommitProbe>
      <App />
    </CommitProbe>,
  )
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/b20')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/b20」')).toBeTruthy()
  await user.click(await target.findByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /Model 1/ }))
  expect(target.getByText('已选模型：提供方 litellm · 模型 ID model-1')).toBeTruthy()
  const oldForm = target.getByRole('button', { name: '校验目录' }).closest('form')!
  const oldInstancesCalls = instancesCalls
  layoutSnapshots.length = 0

  // Commit the G2 snapshot synchronously so this is the first render before passive effects run.
  generation = 2
  flushSync(() => {
    bumpProbe()
    socket.serverMessage({
      type: 'directory',
      environments: [{ ...targetEnvironments[0], connection_generation: 2 }],
      invitations: [],
    })
  })
  // Layout-effect snapshot is captured in the first commit before passive cleanup effects/fetch.
  expect(layoutSnapshots.length).toBeGreaterThanOrEqual(1)
  const firstCommit = layoutSnapshots[0]!
  expect(firstCommit.instancesCalls).toBe(oldInstancesCalls)
  expect(firstCommit.forms).toBe(0)
  expect(firstCommit.validateButtons).toBe(0)
  expect(firstCommit.instanceList).toBe(false)
  expect(firstCommit.instanceSelect).toBe(false)
  expect(firstCommit.modelSelect).toBe(false)
  expect(firstCommit.text).not.toContain('实际目录：「/work/b20」')
  expect(firstCommit.text).not.toContain('已选模型')

  // DOM first commit independently shows old form/controls are gone, and submit logic is inert.
  expect(target.queryByText('实际目录：「/work/b20」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByText(/已选模型/)).toBeNull()
  expect(target.queryByRole('list', { name: '实例核对' })).toBeNull()
  expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()
  expect(target.queryByRole('button', { name: '校验目录' })).toBeNull()
  fireEvent.submit(oldForm)
  expect(checkCalls).toBe(1)

  // Passive effects finish: old validation stays cleared, G2 catalog loads, re-select and revalidate.
  await waitFor(() => expect(instancesCalls).toBeGreaterThan(oldInstancesCalls))
  const list = await target.findByRole('list', { name: '实例核对' })
  expect(within(list).getByText('OpenCode · opencode-work')).toBeTruthy()
  expect(target.queryByText('实际目录：「/work/b20」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).toContain('请选择')
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/work/b20」')).toBeTruthy()
  expect(target.getByRole('combobox', { name: '模型' })).toBeTruthy()
  expect(checkCalls).toBe(2)
})

test('超时、目标不可用、目标不一致与执行账号错误分别显示明确文案（S16/S1）', async () => {
  const user = userEvent.setup()
  let mode:
    | 'timeout'
    | 'unavailable'
    | 'mismatch'
    | 'account_mismatch'
    | 'account_unavailable' = 'timeout'
  const fetchMock = targetFetch({
    onCheck: () => {
      if (mode === 'timeout') return json(504, { error: 'target_timeout' })
      if (mode === 'unavailable') return json(503, { error: 'target_unavailable' })
      if (mode === 'account_mismatch') return json(409, { error: 'execution_account_mismatch' })
      if (mode === 'account_unavailable') {
        return json(409, { error: 'execution_account_unavailable' })
      }
      return json(502, { error: 'target_mismatch' })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/s16')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('目录校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。'),
  ).toBeTruthy()
  expect(target.queryByText(/无法连接服务器|请检查网络/)).toBeNull()
  mode = 'unavailable'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('目标运行环境当前不可用或连接已断开，请稍后重试。'),
  ).toBeTruthy()
  mode = 'mismatch'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('返回结果与当前选择的目标不一致，已停止使用该结果，请重新校验目录。'),
  ).toBeTruthy()
  mode = 'account_mismatch'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('运行环境实际系统账号与配对账号不一致，已拒绝目标探测。'),
  ).toBeTruthy()
  mode = 'account_unavailable'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(
    await target.findByText('无法确认运行环境的实际系统账号，已拒绝目标探测。'),
  ).toBeTruthy()
})


test('规范目录拒绝空、相对或控制字符，盘符路径须有 Windows 直聊声明且与选择一致（S23）', async () => {
  const user = userEvent.setup()
  let canonical = ''
  let windows: true | undefined
  const fetchMock = targetFetch({
    onCheck: (body) => {
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: canonical,
          windows_direct_chat: windows,
          connection_generation: 1,
        },
        models: [
          { provider_id: 'litellm', id: 'm1', name: 'Model 1', variants: [], tools: true },
        ],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/s23')
  for (const invalid of ['', 'relative/path', '/bad\u0007path', '/bad\u0085path']) {
    canonical = invalid
    await user.click(target.getByRole('button', { name: '校验目录' }))
    expect(await target.findByText('查询失败：返回的目标与当前选择不一致。')).toBeTruthy()
    expect(target.queryByText(/实际目录：/)).toBeNull()
    expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  }
  const workspace = 'C:\\测试 工作\\repo'
  const input = target.getByLabelText('工作目录')
  await user.clear(input)
  await user.type(input, workspace)
  canonical = workspace
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('查询失败：返回的目标与当前选择不一致。')).toBeTruthy()
  windows = true
  canonical = 'C:\\other'
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('查询失败：返回的目标与当前选择不一致。')).toBeTruthy()
  canonical = workspace
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「C:\\测试 工作\\repo」')).toBeTruthy()
  expect(target.getByRole('combobox', { name: '模型' })).toBeTruthy()
})


test('模型 name/variants 空白、控制字符、超长或重复时拒绝展示（S25）', async () => {
  const user = userEvent.setup()
  const badModels = [
    { provider_id: 'litellm', id: 'm1', name: ' ', variants: [], tools: true },
    { provider_id: 'litellm', id: 'm1', name: ' Bad', variants: [], tools: true },
    { provider_id: 'litellm', id: 'm1', name: 'Bad\u0007Name', variants: [], tools: true },
    { provider_id: 'litellm', id: 'm1', name: 'Model', variants: ['high', 'high'], tools: true },
    { provider_id: 'litellm', id: 'm1', name: 'Model', variants: [' high'], tools: true },
    { provider_id: 'litellm', id: 'm1', name: 'Model', variants: ['a'.repeat(129)], tools: true },
  ]
  let currentModels = badModels[0]!
  const fetchMock = targetFetch({
    onCheck: (body) => {
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: '/real/work',
          connection_generation: 1,
        },
        models: [currentModels],
      })
    },
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/s25')
  for (const bad of badModels) {
    currentModels = bad
    await user.click(target.getByRole('button', { name: '校验目录' }))
    expect(await target.findByText('查询失败：返回的目标与当前选择不一致。')).toBeTruthy()
    expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  }
})


test('实例目录 tool/tool_label/status 不在白名单时拒绝展示（N11）', async () => {
  const user = userEvent.setup()
  const baseInstance = {
    id: 'opencode-work',
    tool: 'opencode',
    tool_label: 'OpenCode',
    system_account: 'alice',
    status: 'available',
  }
  for (const bad of [
    { ...baseInstance, tool: 'shell' },
    { ...baseInstance, tool_label: 'OtherTool' },
    { ...baseInstance, status: 'mystery' },
  ]) {
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url === '/api/auth/session') return json(200, session)
      if (url === '/api/environments') {
        return json(200, { environments: [targetEnvironments[0]] })
      }
      if (url === '/api/pairing') return json(200, emptyPairing)
      if (url.endsWith('/instances')) {
        return json(200, {
          environment: { id: 'env_laptop_alice', connection_generation: 1 },
          instances: [bad],
        })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<App />)
    const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
    await user.click(await target.findByRole('combobox', { name: '运行环境' }))
    await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
    expect(
      await target.findByText('查询失败：实例目录响应不属于当前运行环境。'),
    ).toBeTruthy()
    expect(target.queryByRole('list', { name: '实例核对' })).toBeNull()
    expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()
    cleanup()
  }
})


test('实例查询 504 显示读取实例超时提示而不是目录校验提示（S41）', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [targetEnvironments[0]] })
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url.endsWith('/instances')) return json(504, { error: 'target_timeout' })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)
  const target = within(await screen.findByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
  expect(
    await target.findByText('读取实例超时，目标运行环境未在时限内返回实例目录，请稍后重试。'),
  ).toBeTruthy()
  expect(target.queryByText(/目录校验超时/)).toBeNull()
  expect(target.getByRole('button', { name: '重试' })).toBeTruthy()
})

test('同一渲染周期内连续多条 chat_event 不丢失，逐条合并到会话历史', async () => {
  const sessionId = 'clw_ses_batch'
  const requestId = 'req_batch_00000000001'
  const sessionData = {
    id: sessionId,
    environment_id: 'env_batch',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/batch',
    canonical_directory: '/work/batch',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    created_at: 1,
    updated_at: 1,
    first_message: '批量事件会话',
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [
          {
            id: 'env_batch',
            name: 'laptop',
            device_name: 'laptop',
            system_account: 'alice',
            status: 'online',
            schedulable: true,
            connection_generation: 3,
          },
        ],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionData] })
    }
    if (url === `/api/sessions/${sessionId}`) {
      return json(200, {
        session: sessionData,
        requests: [
          {
            request_id: requestId,
            session_id: sessionId,
            text: '批量事件请求',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)
  await user.click(await screen.findByRole('button', { name: /批量事件会话/ }))
  expect(await screen.findByText('批量事件请求')).toBeTruthy()
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  await screen.findByText('实时连接正常')
  act(() => {
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 1,
      event: { kind: 'delta', message_id: 'msg_batch', delta: '第一段' },
    })
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 2,
      event: { kind: 'text', message_id: 'msg_batch', text: '完整中文回答' },
    })
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 3,
      event: { kind: 'terminal', status: 'succeeded', error: null },
    })
  })
  expect(await screen.findByText('完整中文回答')).toBeTruthy()
  expect(screen.getAllByText('已完成').length).toBeGreaterThan(0)
  // The consumed queue can accept later events without nonce regression.
  act(() => {
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 4,
      event: { kind: 'text', message_id: 'msg_batch_2', text: '第二批事件' },
    })
  })
  expect(await screen.findByText('第二批事件')).toBeTruthy()
})

test('首次实时连接建立前禁止发送，连接建立时刷新已打开会话并可收到回复和终态', async () => {
  const sessionId = 'clw_ses_connect_wait'
  const oldRequestId = 'req_connect_old_00001'
  const newRequestId = 'req_connect_new_00001'
  const sessionData = {
    id: sessionId,
    environment_id: 'env_connect',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/connect',
    canonical_directory: '/work/connect',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    created_at: 1,
    updated_at: 1,
    first_message: '连接等待会话',
  }
  const oldRequest = {
    request_id: oldRequestId,
    session_id: sessionId,
    text: '旧问题',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const newRequest = {
    request_id: newRequestId,
    session_id: sessionId,
    text: '连接后发送',
    state: 'accepted',
    error: null,
    created_at: 2,
    updated_at: 2,
  }
  let detailCalls = 0
  let accepted = false
  const posts: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') {
      return json(200, {
        environments: [
          {
            id: 'env_connect',
            name: 'laptop',
            device_name: 'laptop',
            system_account: 'alice',
            status: 'online',
            schedulable: true,
            connection_generation: 4,
          },
        ],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionData] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      return json(202, { session: sessionData, request: newRequest })
    }
    if (url === `/api/sessions/${sessionId}`) {
      detailCalls += 1
      return json(200, {
        session: sessionData,
        requests: accepted ? [oldRequest, newRequest] : [oldRequest],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)
  await user.click(await screen.findByRole('button', { name: /连接等待会话/ }))
  expect(await screen.findByText('旧问题')).toBeTruthy()
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '连接后发送')
  const sendButton = screen.getByRole('button', { name: '发送' }) as HTMLButtonElement
  expect(sendButton.disabled).toBe(true)
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter' })
  expect(posts.length).toBe(0)
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const socket = FakeWebSocket.instances[0]!
  socket.open()
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  await waitFor(() =>
    expect((screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled).toBe(false),
  )
  accepted = true
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts.length).toBe(1))
  act(() => {
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: newRequestId,
      seq: 1,
      event: { kind: 'text', message_id: 'msg_connect', text: '连接后回复' },
    })
    socket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: newRequestId,
      seq: 2,
      event: { kind: 'terminal', status: 'succeeded', error: null },
    })
  })
  expect(await screen.findByText('连接后回复')).toBeTruthy()
  expect(screen.getAllByText('已完成').length).toBeGreaterThan(0)
})

test('登录失效后重新登录，首条实时聊天事件正常显示', async () => {
  const sessionId = 'clw_ses_relogin'
  const requestId = 'req_relogin_00000001'
  const sessionData = {
    id: sessionId,
    environment_id: 'env_relogin',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/relogin',
    canonical_directory: '/work/relogin',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    created_at: 1,
    updated_at: 1,
    first_message: '重登录会话',
  }
  let loginSucceeds = false
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      return loginSucceeds ? json(200, session) : json(401, { error: 'unauthenticated' })
    }
    if (url === '/api/auth/login' && init?.method === 'POST') {
      loginSucceeds = true
      return json(200, session)
    }
    if (url === '/api/environments') {
      return json(200, {
        environments: [
          {
            id: 'env_relogin',
            name: 'laptop',
            device_name: 'laptop',
            system_account: 'alice',
            status: 'online',
            schedulable: true,
            connection_generation: 2,
          },
        ],
      })
    }
    if (url === '/api/pairing') return json(200, emptyPairing)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionData] })
    }
    if (url === `/api/sessions/${sessionId}`) {
      return json(200, {
        session: sessionData,
        requests: [
          {
            request_id: requestId,
            session_id: sessionId,
            text: '重登录请求',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)
  await user.type(await screen.findByRole('textbox', { name: '账号' }), 'alice')
  await user.type(screen.getByLabelText('密码'), 'correct horse battery')
  await user.click(screen.getByRole('button', { name: '登录' }))
  await user.click(await screen.findByRole('button', { name: /重登录会话/ }))
  expect(await screen.findByText('重登录请求')).toBeTruthy()
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const firstSocket = FakeWebSocket.instances[0]!
  firstSocket.open()
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  act(() => {
    firstSocket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 1,
      event: { kind: 'text', message_id: 'msg_first', text: '第一次登录事件' },
    })
  })
  expect(await screen.findByText('第一次登录事件')).toBeTruthy()
  firstSocket.serverClose(4401, 'session_revoked')
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '账号' }), 'alice')
  await user.type(screen.getByLabelText('密码'), 'correct horse battery')
  await user.click(screen.getByRole('button', { name: '登录' }))
  await user.click(await screen.findByRole('button', { name: /重登录会话/ }))
  expect(await screen.findByText('重登录请求')).toBeTruthy()
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2))
  const secondSocket = FakeWebSocket.instances[1]!
  secondSocket.open()
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  act(() => {
    secondSocket.serverMessage({
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq: 2,
      event: { kind: 'text', message_id: 'msg_second', text: '重新登录首条事件' },
    })
  })
  expect(await screen.findByText('重新登录首条事件')).toBeTruthy()
})

const lan = { protocol: 'http:', host: '192.168.4.2:8080' }
const confirmLan = () => fireEvent.click(screen.getByRole('button', { name: '了解风险，继续' }))

test('lan_http_confirmation_and_capability：确认风险后先匿名核对同源服务，核对成功才恢复登录', async () => {
  const request = vi.fn(async (url: string) => url === '/api/lan-web'
    ? json(200, { http: true, https_port: null })
    : json(401, {}))
  vi.stubGlobal('fetch', request)
  render(<App location={lan} />)
  expect(screen.getByText(/密码.*登录会话.*数据/)).toBeTruthy()
  expect(screen.queryByLabelText('密码')).toBeNull()
  expect(request).not.toHaveBeenCalled()
  confirmLan()
  expect(await screen.findByLabelText('密码')).toBeTruthy()
  expect(screen.getByText(/密码.*明文/)).toBeTruthy()
  expect(request).toHaveBeenNthCalledWith(1, '/api/lan-web', expect.objectContaining({
    credentials: 'omit', redirect: 'error', cache: 'no-store', mode: 'same-origin',
  }))
  expect(request).toHaveBeenNthCalledWith(2, '/api/auth/session', expect.objectContaining({
    credentials: 'same-origin', redirect: 'error',
  }))
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test('公网、域名、非 IPv4 或畸形地址不允许确认或探测', () => {
  const request = vi.fn()
  vi.stubGlobal('fetch', request)
  for (const host of ['172.15.1.1', '172.32.1.1', '192.169.0.1', '[::1]', '10.0.0.1.test',
    '10.999.0.1', '127.1', '0127.0.0.1', '10.0.0.1:0', '10.0.0.1:65536', '10.0.0.1@other']) {
    const view = render(<App location={{ ...lan, host }} />)
    expect(screen.getByText(/请通过可信 HTTPS/)).toBeTruthy()
    expect(screen.queryByRole('button')).toBeNull()
    view.unmount()
  }
  expect(request).not.toHaveBeenCalled()
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test.each([
  () => Promise.reject(new Error('offline')),
  () => json(404, { http: true, https_port: null }),
  () => new Response('<html>'),
  () => new Response('{', { headers: { 'Content-Type': 'application/json' } }),
  () => json(200, { http: false, https_port: null }),
  () => json(200, { http: true }),
  () => json(200, { http: true, https_port: null, extra: true }),
  ...[0, 1.1, 65536, '443', 8080].map(https_port => () => json(200, { http: true, https_port })),
])('探测失败或响应不符合约定时不尝试登录或实时连接 #%#', async (probe) => {
  const request = vi.fn(probe)
  vi.stubGlobal('fetch', request)
  render(<App location={lan} />)
  confirmLan()
  await screen.findByRole('alert')
  expect(screen.queryByLabelText('密码')).toBeNull()
  expect(request).toHaveBeenCalledTimes(1)
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test.each(['拒绝', '取消', '换地址'])('%s 后不接受迟到的确认', async action => {
  let resolve!: (response: Response) => void
  const probe = new Promise<Response>(finish => { resolve = finish })
  const request = vi.fn(() => probe)
  vi.stubGlobal('fetch', request)
  const view = render(<App location={lan} />)
  if (action !== '拒绝') confirmLan()
  if (action === '换地址') view.rerender(<App location={{ ...lan, host: '10.0.0.2' }} />)
  else fireEvent.click(screen.getByRole('button', { name: '取消' }))
  await act(async () => resolve(json(200, { http: true, https_port: null })))
  expect(request).toHaveBeenCalledTimes(action === '拒绝' ? 0 : 1)
  expect(screen.queryByLabelText('密码')).toBeNull()
  expect(FakeWebSocket.instances).toHaveLength(0)
})

test('lan_http_realtime_fallback：回环也只提供站内待办，单入口不发配对、设备授权和令牌请求', async () => {
  const request = vi.fn(async (url: string) => {
    if (url === '/api/lan-web') return json(200, { http: true, https_port: null })
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/auth/logout') return new Response(null, { status: 204 })
    return json(200, { sessions: [] })
  })
  vi.stubGlobal('fetch', request)
  const permission = vi.fn(() => 'granted')
  vi.stubGlobal('Notification', { requestPermission: vi.fn(), get permission() { return permission() } })
  render(<App location={{ protocol: 'http:', host: '127.0.0.1', pathname: '/tokens' }} />)
  confirmLan()
  await screen.findByText('alice')
  const socket = FakeWebSocket.instances[0]!
  expect(socket.url).toBe('ws://127.0.0.1/api/ws')
  act(() => socket.open())
  expect(screen.getByText('实时连接正常')).toBeTruthy()
  expect(screen.getByText(/未加密.*会话.*待办/)).toBeTruthy()
  expect(screen.queryByText('Token 管理')).toBeNull()
  expect(screen.queryByText('系统提醒')).toBeNull()
  expect(permission).not.toHaveBeenCalled()
  expect(screen.queryByText('配对设备')).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: '运行环境' }))
  expect(screen.queryByText('创建接入邀请')).toBeNull()
  expect(within(screen.getByRole('region', { name: '运行环境' })).getByText(/请先开启 HTTPS/)).toBeTruthy()
  act(() => {
    window.history.pushState({}, '', '/device/confirm')
    window.dispatchEvent(new PopStateEvent('popstate'))
  })
  expect(screen.queryByRole('main', { name: 'CLI 设备确认' })).toBeNull()
  expect(request.mock.calls.some(([url]) => /^\/api\/(device|tokens|capabilities|pairing)/.test(url))).toBe(false)
  fireEvent.click(screen.getByRole('button', { name: '退出登录' }))
  await screen.findByLabelText('密码')
  expect(socket.close).toHaveBeenCalled()
})

test('双入口登录后说明邀请风险，配对指向同 IP 的 HTTPS 端口', async () => {
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/lan-web') return json(200, { http: true, https_port: 9443 })
    if (url === '/api/auth/session') return json(401, {})
    if (url === '/api/auth/login') return json(200, session)
    if (url === '/api/environments') return json(200, emptyEnvironments)
    if (url === '/api/pairing') return json(200, emptyPairing)
    return json(200, { sessions: [] })
  })
  render(<App location={{ ...lan, host: '172.31.1.4:8080' }} />)
  confirmLan()
  fireEvent.click(await screen.findByRole('button', { name: '登录' }))
  fireEvent.click(await screen.findByRole('button', { name: '环境与配对' }))
  expect(screen.getByText(/一次性邀请.*明文/)).toBeTruthy()
  expect(screen.getByLabelText('配对命令示例').textContent).toContain("--server 'https://172.31.1.4:9443'")
})
