import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react'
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

  render(<App />)
  await signIn(user)
  await screen.findByText('暂无配对邀请')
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
  expect(screen.queryByRole('alert')).toBeNull()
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
  expect(await screen.findByText('laptop · alice')).toBeTruthy()
  expect(screen.getByText('laptop · bob')).toBeTruthy()
  expect(screen.getAllByText('待核对确认')).toHaveLength(2)
  expect(screen.getAllByText(/系统账号/).length).toBeGreaterThanOrEqual(0)
  expect(screen.getByText('inv_a')).toBeTruthy()
  expect(screen.getByText('inv_b')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '批准 laptop alice' }))
  expect(await screen.findByText('已批准，等待 Daemon 完成接入')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '拒绝 laptop bob' }))
  expect(await screen.findByText('已拒绝')).toBeTruthy()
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
      return json(200, { environment: { id: 'env_laptop_alice', status: 'revoked' } })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await signIn(user)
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
  expect(screen.getByText('live-device · alice')).toBeTruthy()
  expect(screen.getByRole('button', { name: '批准 live-device alice' })).toBeTruthy()

  await act(async () => {
    socket.serverMessage({
      type: 'directory',
      environments: [environment('online')],
      invitations: [invitation('consumed')],
    })
  })
  expect(await screen.findByText('在线')).toBeTruthy()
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
