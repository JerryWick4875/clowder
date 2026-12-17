import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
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
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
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
