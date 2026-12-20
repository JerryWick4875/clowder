import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { App } from '../src/App'
import { TokenManagement } from '../src/TokenManagement'

class FakeWebSocket {
  static instances: FakeWebSocket[] = []
  url: string
  readyState = 0
  onopen: ((event: Event) => void) | null = null
  onmessage: ((event: MessageEvent) => void) | null = null
  onclose: ((event: CloseEvent) => void) | null = null
  onerror: ((event: Event) => void) | null = null
  send = vi.fn()
  close = vi.fn()
  constructor(url: string) {
    this.url = url
    FakeWebSocket.instances.push(this)
  }
}

beforeEach(() => {
  FakeWebSocket.instances = []
  vi.stubGlobal('WebSocket', FakeWebSocket)
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  window.localStorage.clear()
  window.sessionStorage.clear()
  window.history.replaceState(null, '', '/')
})

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

const capabilities = {
  capabilities: [
    { name: 'read_targets', implemented: true },
    { name: 'write_sessions', implemented: true },
    { name: 'control_interactions', implemented: true },
    { name: 'control_stop', implemented: true },
    { name: 'manage_tokens', implemented: true },
    { name: 'bot', implemented: false },
    { name: 'files', implemented: false },
    { name: 'delegation', implemented: false },
  ],
}

interface TestToken {
  id: string
  name: string
  scopes: string[]
  created_at: number
  expires_at: number
  revoked_at: number | null
}

const activeToken: TestToken = {
  id: 'tok_active',
  name: '旧脚本',
  scopes: ['read_targets'],
  created_at: 100,
  expires_at: 4102444800,
  revoked_at: null,
}

const expiredToken: TestToken = {
  id: 'tok_expired',
  name: '过期 token',
  scopes: ['read_targets'],
  created_at: 1,
  expires_at: 2,
  revoked_at: null,
}

const revokedToken: TestToken = {
  id: 'tok_revoked',
  name: '已撤销 token',
  scopes: ['write_sessions'],
  created_at: 1,
  expires_at: 4102444800,
  revoked_at: 50,
}

const SECRET = 'clw_token_test_secret_value_should_only_render_once'
const CSRF = 'csrf-token-123'

function renderTokenPage(onSessionExpired = vi.fn()) {
  return {
    onSessionExpired,
    ...render(<TokenManagement csrfToken={CSRF} onSessionExpired={onSessionExpired} />),
  }
}

test('加载态、能力目录区分已实现与预留权限、空列表给出创建入口', async () => {
  const caps = deferred<Response>()
  const tokens = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return caps.promise
    if (url === '/api/tokens') return tokens.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  expect(screen.getByText('正在加载权限目录…')).toBeTruthy()
  expect(screen.getByText('正在加载 token 列表…')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '创建 token' })).toBeNull()

  await act(async () => {
    caps.resolve(json(200, capabilities))
    tokens.resolve(json(200, { tokens: [] }))
  })

  expect(await screen.findByRole('checkbox', { name: /read_targets/ })).toBeTruthy()
  expect(screen.getByRole('checkbox', { name: /write_sessions/ })).toBeTruthy()
  expect(screen.queryByRole('checkbox', { name: /bot/ })).toBeNull()
  expect(screen.queryByRole('checkbox', { name: /files/ })).toBeNull()
  expect(screen.queryByRole('checkbox', { name: /delegation/ })).toBeNull()
  expect(screen.getAllByText('预留')).toHaveLength(3)
  expect(screen.getByText('暂无 token')).toBeTruthy()
  expect(screen.getByText(/创建第一个出站 token/)).toBeTruthy()
  const getCalls = fetchMock.mock.calls.map(([input]) => String(input))
  expect(getCalls).toEqual(expect.arrayContaining(['/api/capabilities', '/api/tokens']))
  for (const [, init] of fetchMock.mock.calls) {
    expect(init?.credentials).toBe('same-origin')
  }
})

test('创建显式权限子集后一次性显示 secret，列表更新且 secret 不进入 URL、存储或日志，重进不再显示', async () => {
  const user = userEvent.setup()
  const consoleSpies = [
    vi.spyOn(console, 'log').mockImplementation(() => {}),
    vi.spyOn(console, 'info').mockImplementation(() => {}),
    vi.spyOn(console, 'warn').mockImplementation(() => {}),
    vi.spyOn(console, 'error').mockImplementation(() => {}),
  ]
  let storedTokens: unknown[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: storedTokens })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
      expect(new Headers(init.headers).get('Content-Type')).toBe('application/json')
      expect(JSON.parse(String(init.body))).toEqual({
        name: 'CLI 脚本',
        scopes: ['read_targets', 'write_sessions'],
      })
      const token = {
        id: 'tok_new',
        name: 'CLI 脚本',
        scopes: ['read_targets', 'write_sessions'],
        created_at: 100,
        expires_at: 4102444800,
        revoked_at: null,
      }
      storedTokens = [token]
      return json(201, { token, secret: SECRET })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const first = renderTokenPage()
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), 'CLI 脚本')
  await user.click(screen.getByRole('checkbox', { name: /read_targets/ }))
  await user.click(screen.getByRole('checkbox', { name: /write_sessions/ }))
  await user.click(screen.getByRole('button', { name: '创建 token' }))

  expect(await screen.findByText(SECRET)).toBeTruthy()
  expect(screen.getByText('完整 token（仅显示一次）')).toBeTruthy()
  const secretRegion = screen.getByRole('region', { name: '新 token 完整密钥' })
  expect(within(secretRegion).getByRole('status')).toHaveProperty(
    'textContent',
    'token 已创建，请立即保存完整密钥；它只显示一次。',
  )
  expect(within(secretRegion).getByRole('status').textContent).not.toContain(SECRET)
  expect(screen.getByText('CLI 脚本')).toBeTruthy()
  expect(screen.getByText('tok_new')).toBeTruthy()
  expect(screen.getByText('有效')).toBeTruthy()
  expect(screen.getByRole('group', { name: '创建时权限快照' }).textContent).toContain(
    'read_targets',
  )
  expect((screen.getByLabelText('名称') as HTMLInputElement).value).toBe('')
  expect(
    (screen.getByRole('checkbox', { name: /read_targets/ }) as HTMLElement).getAttribute(
      'aria-checked',
    ),
  ).toBe('false')

  expect(window.location.href).not.toContain(SECRET)
  expect(JSON.stringify(window.history.state)).not.toContain(SECRET)
  expect(window.localStorage.length).toBe(0)
  expect(window.sessionStorage.length).toBe(0)
  for (const spy of consoleSpies) {
    expect(JSON.stringify(spy.mock.calls)).not.toContain(SECRET)
  }
  expect(first.onSessionExpired).not.toHaveBeenCalled()

  first.unmount()
  renderTokenPage()
  expect(await screen.findByText('tok_new')).toBeTruthy()
  expect(screen.queryByText(SECRET)).toBeNull()
  expect(screen.queryByText('完整 token（仅显示一次）')).toBeNull()
})

test('全权集合创建发送 scopes: all，且已保存后隐藏 secret', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: [] })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      expect(JSON.parse(String(init.body))).toEqual({ name: '全权脚本', scopes: 'all' })
      return json(201, {
        token: {
          id: 'tok_all',
          name: '全权脚本',
          scopes: [
            'read_targets',
            'write_sessions',
            'control_interactions',
            'control_stop',
            'manage_tokens',
          ],
          created_at: 100,
          expires_at: 4102444800,
          revoked_at: null,
        },
        secret: SECRET,
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '全权脚本')
  await user.click(screen.getByRole('radio', { name: '全权集合' }))
  expect(screen.getByText(/创建时当前账号全部有效能力的快照/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText(SECRET)).toBeTruthy()
  expect(screen.getByText('control_interactions')).toBeTruthy()
  expect(screen.getByText('manage_tokens')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '我已保存' }))
  expect(screen.queryByText(SECRET)).toBeNull()
  expect(screen.getByText('tok_all')).toBeTruthy()
})

test('只读权限越界与无效 scope 按 API 错误显示', async () => {
  const user = userEvent.setup()
  let mode: 'forbidden' | 'invalid_scope' = 'forbidden'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: [] })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      expect(JSON.parse(String(init.body))).toEqual({
        name: '受限脚本',
        scopes: ['write_sessions'],
      })
      return mode === 'forbidden'
        ? json(403, { error: 'forbidden' })
        : json(422, { error: 'invalid_scope' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  await screen.findByRole('checkbox', { name: /write_sessions/ })
  await user.type(screen.getByLabelText('名称'), '受限脚本')
  await user.click(screen.getByRole('checkbox', { name: /write_sessions/ }))
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('权限不足：所选权限超出当前账号的有效能力。')).toBeTruthy()
  expect(screen.queryByText(SECRET)).toBeNull()

  mode = 'invalid_scope'
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('权限选择无效：请至少选择一项已开放的能力。')).toBeTruthy()
  expect(screen.queryByText(SECRET)).toBeNull()
  expect(screen.getByText('暂无 token')).toBeTruthy()
})

test('创建错误按名称、上限、CSRF、401 与网络错误分别显示', async () => {
  const user = userEvent.setup()
  type Mode = 'invalid_name' | 'limit' | 'csrf' | 'unauthorized' | 'network'
  const sequence: Mode[] = ['invalid_name', 'limit', 'csrf', 'network', 'unauthorized']
  let index = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && init?.method === 'POST') {
      const mode = sequence[index]
      index += 1
      if (mode === 'invalid_name') return json(422, { error: 'invalid_name' })
      if (mode === 'limit') return json(409, { error: 'token_limit_reached' })
      if (mode === 'csrf') return json(403, { error: 'invalid_csrf' })
      if (mode === 'network') throw new TypeError('Failed to fetch')
      return json(401, { error: 'unauthenticated' })
    }
    if (url === '/api/tokens') return json(200, { tokens: [] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { onSessionExpired } = renderTokenPage()
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '脚本')
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(
    await screen.findByText(
      '名称无效：需为 1–64 个字符，首尾不能有空白，且不能包含控制字符。',
    ),
  ).toBeTruthy()
  expect(screen.getByLabelText('名称').getAttribute('aria-invalid')).toBe('true')

  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText(/有效 token 已达上限/)).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('请求校验失败，请刷新页面后重试。')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(
    await screen.findByText('无法连接服务器，创建 token 失败，请检查网络后重试。'),
  ).toBeTruthy()
  expect(onSessionExpired).not.toHaveBeenCalled()

  await user.click(screen.getByRole('button', { name: '创建 token' }))
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
  expect(screen.queryByText(SECRET)).toBeNull()
})

test('列表区分有效、过期与已撤销；撤销携带 CSRF，CSRF 与 409 分别处理并刷新', async () => {
  const user = userEvent.setup()
  let tokens: TestToken[] = [activeToken, expiredToken, revokedToken]
  let revokeMode: 'csrf' | 'not_found' | 'conflict' = 'csrf'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens })
    }
    if (url === `/api/tokens/${activeToken.id}/revoke` && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
      if (revokeMode === 'csrf') return json(403, { error: 'invalid_csrf' })
      if (revokeMode === 'not_found') return json(404, { error: 'not_found' })
      tokens = tokens.map((token) =>
        token.id === activeToken.id ? { ...token, revoked_at: 500 } : token,
      )
      return json(409, { error: 'token_revoked' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  expect(await screen.findByText('tok_active')).toBeTruthy()
  expect(screen.getByText('tok_expired')).toBeTruthy()
  expect(screen.getByText('tok_revoked')).toBeTruthy()
  expect(screen.getByText('有效')).toBeTruthy()
  expect(screen.getByText('已过期')).toBeTruthy()
  expect(screen.getByText('已撤销')).toBeTruthy()
  const activeRow = screen.getByText('tok_active').closest('li')!
  const expiredRow = screen.getByText('tok_expired').closest('li')!
  const revokedRow = screen.getByText('tok_revoked').closest('li')!
  expect(within(activeRow).getByRole('button', { name: /撤销/ })).toBeTruthy()
  expect(within(expiredRow).queryByRole('button', { name: /撤销/ })).toBeNull()
  expect(within(revokedRow).queryByRole('button', { name: /撤销/ })).toBeNull()

  await user.click(within(activeRow).getByRole('button', { name: /撤销/ }))
  expect(
    await screen.findByText('撤销后，使用该 token 的后续请求会立即被拒绝；已接受的轮次不会因此被改写为失败。'),
  ).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '确认撤销' }))
  expect(await screen.findByText('请求校验失败，请刷新页面后重试。')).toBeTruthy()
  expect(within(activeRow).getByText('有效')).toBeTruthy()

  revokeMode = 'not_found'
  await user.click(within(activeRow).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  expect(await screen.findByText('token 不存在或不属于当前账号，已刷新列表。')).toBeTruthy()
  await waitFor(() => expect(screen.getByText('tok_active')).toBeTruthy())

  revokeMode = 'conflict'
  const refreshedRow = screen.getByText('tok_active').closest('li')!
  await user.click(within(refreshedRow).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  expect(await screen.findByText('该 token 已撤销，已刷新列表。')).toBeTruthy()
  await waitFor(() =>
    expect(within(screen.getByText('tok_active').closest('li')!).getByText('已撤销')).toBeTruthy(),
  )
  expect(within(screen.getByText('tok_active').closest('li')!).queryByRole('button', { name: /撤销/ })).toBeNull()
})

test('撤销成功更新为已撤销并清除对应 secret；撤销 401 与网络错误', async () => {
  const user = userEvent.setup()
  let tokens: TestToken[] = [activeToken]
  let revokeMode: 'ok' | 'network' | 'unauthorized' = 'ok'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      const token = {
        id: 'tok_created',
        name: '新建',
        scopes: ['read_targets'],
        created_at: 100,
        expires_at: 4102444800,
        revoked_at: null,
      }
      tokens = [token, ...tokens]
      return json(201, { token, secret: SECRET })
    }
    if (url === `/api/tokens/${activeToken.id}/revoke` && init?.method === 'POST') {
      if (revokeMode === 'network') throw new TypeError('Failed to fetch')
      if (revokeMode === 'unauthorized') return json(401, { error: 'unauthenticated' })
      tokens = tokens.map((token) =>
        token.id === activeToken.id ? { ...token, revoked_at: 600 } : token,
      )
      return new Response(null, { status: 204 })
    }
    if (url === '/api/tokens/tok_created/revoke' && init?.method === 'POST') {
      tokens = tokens.map((token) =>
        token.id === 'tok_created' ? { ...token, revoked_at: 700 } : token,
      )
      return new Response(null, { status: 204 })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { onSessionExpired } = renderTokenPage()
  await screen.findByText('tok_active')
  await user.type(screen.getByLabelText('名称'), '新建')
  await user.click(screen.getByRole('checkbox', { name: /read_targets/ }))
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText(SECRET)).toBeTruthy()

  const createdRow = screen.getByText('tok_created').closest('li')!
  await user.click(within(createdRow).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  await waitFor(() => expect(screen.queryByText(SECRET)).toBeNull())
  expect(await screen.findByText(/已撤销该 token，后续使用它的请求会立即被拒绝/)).toBeTruthy()
  await waitFor(() =>
    expect(
      within(screen.getByText('tok_created').closest('li')!).getByText('已撤销'),
    ).toBeTruthy(),
  )

  const row = () => screen.getByText('tok_active').closest('li')!
  revokeMode = 'network'
  await user.click(within(row()).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  expect(
    await screen.findByText('无法连接服务器，撤销 token 失败，请检查网络后重试。'),
  ).toBeTruthy()
  expect(within(row()).getByText('有效')).toBeTruthy()

  revokeMode = 'unauthorized'
  await user.click(within(row()).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
})

test('权限目录与 token 列表加载失败分别提示并可重试', async () => {
  const user = userEvent.setup()
  let capsCalls = 0
  let tokenCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/capabilities') {
      capsCalls += 1
      if (capsCalls === 1) return json(500, { error: 'internal_error' })
      if (capsCalls === 2) throw new TypeError('Failed to fetch')
      return json(200, capabilities)
    }
    if (url === '/api/tokens') {
      tokenCalls += 1
      if (tokenCalls === 1) return json(500, { error: 'internal_error' })
      return json(200, { tokens: [activeToken] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  expect(
    await screen.findByText('服务暂时不可用，无法加载权限目录，请稍后重试。'),
  ).toBeTruthy()
  expect(
    await screen.findByText('服务暂时不可用，无法加载 token 列表，请稍后重试。'),
  ).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '重试加载权限目录' }))
  expect(
    await screen.findByText('无法连接服务器，加载权限目录失败，请检查网络后重试。'),
  ).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '重试加载权限目录' }))
  expect(await screen.findByRole('checkbox', { name: /read_targets/ })).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '重试加载 token 列表' }))
  expect(await screen.findByText('tok_active')).toBeTruthy()
})

test('停留期间 token 到期后按定时器刷新状态并隐藏撤销', async () => {
  const token: TestToken = {
    ...activeToken,
    id: 'tok_short',
    name: '短时 token',
    created_at: 100,
    expires_at: 1010,
  }
  const intervalSpy = vi.spyOn(window, 'setInterval')
  const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(1_000_000)
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens') return json(200, { tokens: [token] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  expect(await screen.findByText('有效', { exact: true })).toBeTruthy()
  expect(screen.getByRole('button', { name: /撤销/ })).toBeTruthy()
  const intervalCall = intervalSpy.mock.calls.find((call) => call[1] === 30000)
  expect(intervalCall).toBeTruthy()
  const refresh = intervalCall![0] as () => void
  nowSpy.mockReturnValue(1_020_000)
  await act(async () => {
    refresh()
  })
  expect(screen.getByText('已过期', { exact: true })).toBeTruthy()
  expect(screen.queryByText('有效', { exact: true })).toBeNull()
  expect(screen.queryByRole('button', { name: /撤销/ })).toBeNull()
})

test('撤销进行中禁用其他行的撤销并说明原因，完成后恢复', async () => {
  const user = userEvent.setup()
  const tokenA: TestToken = { ...activeToken, id: 'tok_a', name: '第一个 token' }
  const tokenB: TestToken = { ...activeToken, id: 'tok_b', name: '第二个 token' }
  let tokens: TestToken[] = [tokenA, tokenB]
  let resolveRevoke!: (response: Response) => void
  const revokeResponse = new Promise<Response>((resolve) => {
    resolveRevoke = resolve
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens })
    }
    if (url === '/api/tokens/tok_a/revoke' && init?.method === 'POST') {
      tokens = tokens.map((token) =>
        token.id === 'tok_a' ? { ...token, revoked_at: 700 } : token,
      )
      return revokeResponse
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  await screen.findByText('tok_a')
  expect(screen.getByText('tok_b')).toBeTruthy()
  const rowA = screen.getByText('tok_a').closest('li')!
  const rowB = screen.getByText('tok_b').closest('li')!
  await user.click(within(rowA).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))

  expect(await screen.findByText('正在撤销…')).toBeTruthy()
  const busyHint = screen.getByText('正在撤销 token，完成前暂不能撤销其他 token。')
  const otherButton = within(rowB).getByRole('button', { name: '撤销' }) as HTMLButtonElement
  expect(otherButton.disabled).toBe(true)
  expect(otherButton.getAttribute('aria-describedby')).toBe(busyHint.id)

  await act(async () => {
    resolveRevoke(new Response(null, { status: 204 }))
  })
  expect(await screen.findByText('已撤销该 token，后续使用它的请求会立即被拒绝。')).toBeTruthy()
  await waitFor(() =>
    expect(within(screen.getByText('tok_a').closest('li')!).getByText('已撤销')).toBeTruthy(),
  )
  const refreshedRowB = screen.getByText('tok_b').closest('li')!
  expect(
    (within(refreshedRowB).getByRole('button', { name: '撤销' }) as HTMLButtonElement).disabled,
  ).toBe(false)
})

test('201 响应无法解析时说明 token 已创建并刷新列表，不显示创建失败', async () => {
  const user = userEvent.setup()
  const orphan: TestToken = { ...activeToken, id: 'tok_orphan', name: '孤儿 token' }
  let tokenCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      tokenCalls += 1
      return json(200, { tokens: tokenCalls === 1 ? [] : [orphan] })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      return new Response('{not-json', {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '孤儿尝试')
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(
    await screen.findByText(
      'token 已在服务端创建成功，但响应无法解析，完整密钥已不可恢复；请刷新列表并撤销该 token 后重新创建。',
    ),
  ).toBeTruthy()
  expect(screen.queryByRole('region', { name: '新 token 完整密钥' })).toBeNull()
  expect(await screen.findByText('tok_orphan')).toBeTruthy()
  expect((screen.getByLabelText('名称') as HTMLInputElement).value).toBe('')
})

test('权限目录或 token 列表返回 403 时显示权限提示', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(403, { error: 'forbidden' })
    if (url === '/api/tokens') return json(403, { error: 'forbidden' })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  expect(
    await screen.findByText('当前账号没有管理 token 的权限，无法加载权限目录。'),
  ).toBeTruthy()
  expect(
    await screen.findByText('当前账号没有管理 token 的权限，无法加载 token 列表。'),
  ).toBeTruthy()
})

test('创建 400、429、403 cross_origin 与撤销非 CSRF 403 分别显示错误', async () => {
  const user = userEvent.setup()
  type CreateMode = '400' | '429' | 'cross_origin'
  let createMode: CreateMode = '400'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: [activeToken] })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      if (createMode === '400') return json(400, { error: 'invalid_request' })
      if (createMode === '429') return json(429, { error: 'too_many_attempts' })
      return json(403, { error: 'cross_origin' })
    }
    if (url === '/api/tokens/tok_active/revoke' && init?.method === 'POST') {
      return json(403, { error: 'forbidden' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  renderTokenPage()
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '错误分支脚本')
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('创建 token 的请求无效，请检查输入。')).toBeTruthy()

  createMode = '429'
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('操作过于频繁，请稍后重试。')).toBeTruthy()

  createMode = 'cross_origin'
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText('请求校验失败，请刷新页面后重试。')).toBeTruthy()

  const row = screen.getByText('tok_active').closest('li')!
  await user.click(within(row).getByRole('button', { name: /撤销/ }))
  await user.click(await screen.findByRole('button', { name: '确认撤销' }))
  expect(await screen.findByText('权限不足，无法撤销 token。')).toBeTruthy()
  expect(within(row).getByText('有效')).toBeTruthy()
})

test('密钥面板提供复制按钮，成功和失败都有反馈且不写日志', async () => {
  const user = userEvent.setup()
  const writeText = vi
    .fn<() => Promise<void>>()
    .mockResolvedValueOnce(undefined)
    .mockRejectedValueOnce(new Error('denied'))
  const originalClipboard = navigator.clipboard
  Object.defineProperty(navigator, 'clipboard', {
    value: { writeText },
    configurable: true,
  })
  const consoleSpies = [
    vi.spyOn(console, 'log').mockImplementation(() => {}),
    vi.spyOn(console, 'info').mockImplementation(() => {}),
    vi.spyOn(console, 'warn').mockImplementation(() => {}),
    vi.spyOn(console, 'error').mockImplementation(() => {}),
  ]
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: [] })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      return json(201, {
        token: { ...activeToken, id: 'tok_copy', name: '复制脚本' },
        secret: SECRET,
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  try {
    renderTokenPage()
    await screen.findByRole('checkbox', { name: /read_targets/ })
    await user.type(screen.getByLabelText('名称'), '复制脚本')
    await user.click(screen.getByRole('button', { name: '创建 token' }))
    await screen.findByText(SECRET)

    await user.click(screen.getByRole('button', { name: '复制' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(SECRET))
    expect(await screen.findByText('已复制完整密钥。')).toBeTruthy()
    expect(within(screen.getByRole('region', { name: '新 token 完整密钥' })).getByRole('status'))
      .toBeTruthy()

    await user.click(screen.getByRole('button', { name: '复制' }))
    expect(await screen.findByText('无法自动复制，请手动选择密钥文本复制。')).toBeTruthy()
    for (const spy of consoleSpies) {
      expect(JSON.stringify(spy.mock.calls)).not.toContain(SECRET)
    }
  } finally {
    if (originalClipboard === undefined) {
      delete (navigator as unknown as { clipboard?: unknown }).clipboard
    } else {
      Object.defineProperty(navigator, 'clipboard', {
        value: originalClipboard,
        configurable: true,
      })
    }
  }
})

test('App 导航挂载 Token 管理，离开与刷新后清除旧 secret，重进只显示列表', async () => {
  const user = userEvent.setup()
  const session = { account: { username: 'alice' }, csrf_token: CSRF }
  let storedTokens: unknown[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [] })
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: storedTokens })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
      const token = {
        id: 'tok_app',
        name: '导航脚本',
        scopes: ['read_targets'],
        created_at: 100,
        expires_at: 4102444800,
        revoked_at: null,
      }
      storedTokens = [token]
      return json(201, { token, secret: SECRET })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const first = render(<App />)
  await screen.findByText('暂无运行环境')
  await user.click(screen.getByRole('button', { name: 'Token 管理' }))
  expect(window.location.pathname).toBe('/tokens')
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '导航脚本')
  await user.click(screen.getByRole('checkbox', { name: /read_targets/ }))
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText(SECRET)).toBeTruthy()
  expect(window.location.href).not.toContain(SECRET)

  await user.click(screen.getByRole('button', { name: '返回对话' }))
  expect(screen.queryByText(SECRET)).toBeNull()
  expect(window.location.pathname).toBe('/')

  await user.click(screen.getByRole('button', { name: 'Token 管理' }))
  expect(await screen.findByText('tok_app')).toBeTruthy()
  expect(screen.queryByText(SECRET)).toBeNull()

  first.unmount()
  expect(window.location.pathname).toBe('/tokens')
  render(<App />)
  expect(await screen.findByText('tok_app')).toBeTruthy()
  expect(screen.queryByText(SECRET)).toBeNull()
})

test('App 进入 /tokens 创建后 history.back 回到对话并清除 secret，导航标记 aria-current', async () => {
  const user = userEvent.setup()
  const session = { account: { username: 'alice' }, csrf_token: CSRF }
  let storedTokens: unknown[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [] })
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { tokens: storedTokens })
    }
    if (url === '/api/tokens' && init?.method === 'POST') {
      const token = {
        id: 'tok_back',
        name: '后退脚本',
        scopes: ['read_targets'],
        created_at: 100,
        expires_at: 4102444800,
        revoked_at: null,
      }
      storedTokens = [token]
      return json(201, { token, secret: SECRET })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  expect(screen.getByRole('button', { name: 'Token 管理' }).getAttribute('aria-current')).toBeNull()
  await user.click(screen.getByRole('button', { name: 'Token 管理' }))
  expect(window.location.pathname).toBe('/tokens')
  expect(
    (await screen.findByRole('button', { name: '返回对话' })).getAttribute('aria-current'),
  ).toBe('page')
  await screen.findByRole('checkbox', { name: /read_targets/ })
  await user.type(screen.getByLabelText('名称'), '后退脚本')
  await user.click(screen.getByRole('checkbox', { name: /read_targets/ }))
  await user.click(screen.getByRole('button', { name: '创建 token' }))
  expect(await screen.findByText(SECRET)).toBeTruthy()

  await act(async () => {
    window.history.back()
  })
  await waitFor(() => expect(window.location.pathname).toBe('/'))
  await waitFor(() => expect(screen.queryByText(SECRET)).toBeNull())
  expect(screen.getByRole('textbox', { name: '消息' })).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Token 管理' }).getAttribute('aria-current')).toBeNull()
})

test('App 从环境与配对进入 Token 管理后后退恢复环境视图', async () => {
  const user = userEvent.setup()
  const session = { account: { username: 'alice' }, csrf_token: CSRF }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') return json(200, session)
    if (url === '/api/environments') return json(200, { environments: [] })
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/capabilities') return json(200, capabilities)
    if (url === '/api/tokens') return json(200, { tokens: [] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App />)
  await screen.findByText('暂无运行环境')
  await user.click(screen.getByRole('button', { name: '环境与配对' }))
  expect(screen.getByRole('button', { name: '返回对话' }).getAttribute('aria-current')).toBe('page')
  expect(screen.getByRole('region', { name: '配对邀请' })).toBeTruthy()

  await user.click(screen.getByRole('button', { name: 'Token 管理' }))
  await screen.findByRole('heading', { name: 'Token 管理' })
  expect(window.location.pathname).toBe('/tokens')

  await act(async () => {
    window.history.back()
  })
  await waitFor(() => expect(window.location.pathname).toBe('/'))
  expect(await screen.findByRole('region', { name: '配对邀请' })).toBeTruthy()
  expect(screen.getByRole('button', { name: '返回对话' }).getAttribute('aria-current')).toBe('page')
})

test('App 直接打开 /tokens 时，401 回到登录页并提示会话失效', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      return json(200, { account: { username: 'alice' }, csrf_token: CSRF })
    }
    if (url === '/api/environments') return json(200, { environments: [] })
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/capabilities') return json(401, { error: 'unauthenticated' })
    if (url === '/api/tokens') return json(200, { tokens: [] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<App location={{ protocol: 'https:', host: 'localhost', pathname: '/tokens' }} />)
  expect(await screen.findByText('登录已失效，请重新登录')).toBeTruthy()
  expect(await screen.findByRole('textbox', { name: '账号' })).toBeTruthy()
  expect(window.location.pathname).toBe('/')
})
