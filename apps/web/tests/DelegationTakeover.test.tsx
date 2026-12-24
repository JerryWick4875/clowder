import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationTakeover } from '../src/DelegationTakeover'

afterEach(() => { cleanup(); vi.unstubAllGlobals() })

const node = {
  delegation_id: 'dlg_takeover_1',
  controller_kind: 'http_browser',
  controller_id: 'browser:test',
  controller_epoch: 2,
  state: 'running',
}

function response(status: number, body: unknown) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

test('接管使用严格 body、同源凭据与 CSRF，并在成功后请求刷新', async () => {
  const fetchMock = vi.fn().mockResolvedValue(response(200, {
    delegation_id: node.delegation_id,
    controller_kind: 'http_browser', controller_id: 'browser:test', controller_epoch: 3,
    previous_controller_kind: 'http_browser', previous_controller_id: 'browser:other', previous_epoch: 2,
    changed: true, event_seq: 4, updated_at: 10,
  }))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" onRefresh={refresh} />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1))
  const [, init] = fetchMock.mock.calls[0]!
  expect(init.credentials).toBe('same-origin')
  expect(init.headers['X-CSRF-Token']).toBe('csrf')
  expect(JSON.parse(init.body)).toEqual({ expected_controller_epoch: 2 })
  expect(init.headers.Origin).toBeUndefined()
})

test('重复点击只允许一个在途请求，stale 拒绝不自动重试', async () => {
  let resolve!: (value: Response) => void
  const pending = new Promise<Response>((done) => { resolve = done })
  const fetchMock = vi.fn().mockReturnValue(pending)
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" />)
  const button = screen.getByRole('button', { name: /接管控制权/ })
  fireEvent.click(button)
  fireEvent.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  resolve(response(409, { error: 'stale_controller_epoch' }))
  await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('offline、unsupported、终态和无效 epoch 入口均禁用', () => {
  const { rerender } = render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="offline" />)
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  rerender(<DelegationTakeover node={{ ...node, controller_epoch: 0 }} csrfToken="csrf" connection="connected" targetStatus="online" />)
  expect(screen.getByText(/代次无效/)).toBeTruthy()
  rerender(<DelegationTakeover node={{ ...node, state: 'succeeded' }} csrfToken="csrf" connection="connected" targetStatus="online" />)
  expect(screen.queryByRole('button', { name: /接管控制权/ })).toBeNull()
  rerender(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" unsupported />)
  expect(screen.getByText(/接口不可用/)).toBeTruthy()
})

test('parent_session epoch 1 也可接管，成功后进入未核实态且只能重取权威树', async () => {
  const fetchMock = vi.fn().mockResolvedValue(response(200, {
    delegation_id: node.delegation_id,
    controller_kind: 'http_browser', controller_id: 'browser:test', controller_epoch: 2,
    previous_controller_kind: 'parent_session', previous_controller_id: 'parent:root', previous_epoch: 1,
    changed: true, event_seq: 4, updated_at: 10,
  }))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  render(<DelegationTakeover node={{ ...node, controller_kind: 'parent_session', controller_epoch: 1 }} csrfToken="csrf" connection="connected" targetStatus="online" onRefresh={refresh} />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/接管已提交/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByRole('button', { name: /仅重新核实控制权/ })).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: /仅重新核实控制权/ }))
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(refresh).toHaveBeenCalledTimes(2)
})

test.each([
  [401, {}, /登录已失效/],
  [403, { error: 'cross_origin' }, /浏览器安全校验失败/],
  [403, { error: 'forbidden' }, /无权接管/],
  [404, { error: 'not_found' }, /接口不可用/],
  [413, { error: 'too_large' }, /请求过大/],
  [500, { error: 'server_error' }, /服务器暂时无法/],
  [418, { error: 'unknown' }, /未被接受/],
] as const)('接管 HTTP %s 显示安全文案并不自动重试', async (status, body, message) => {
  const fetchMock = vi.fn().mockResolvedValue(response(status, body))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(message)).toBeTruthy())
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test.each(['already_terminal', 'binding_mismatch', 'execution_account_mismatch'] as const)('409/%s 进入 stale 保护态，不再次 POST 旧 epoch', async (code) => {
  const fetchMock = vi.fn().mockResolvedValue(response(409, { error: code }))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" onRefresh={refresh} />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(code === 'already_terminal' ? /会话已结束/ : /控制权或目标绑定/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('畸形 JSON、网络失败和迟到 Abort 响应不会重新启用旧 epoch POST', async () => {
  const malformed = vi.fn().mockResolvedValue(new Response('{', { status: 200 }))
  vi.stubGlobal('fetch', malformed)
  const refresh = vi.fn()
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" onRefresh={refresh} />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/控制权未核实/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  fireEvent.click(screen.getByRole('button', { name: /仅重新核实控制权/ }))
  expect(malformed).toHaveBeenCalledTimes(1)

  cleanup()
  const network = vi.fn().mockRejectedValue(new Error('network'))
  vi.stubGlobal('fetch', network)
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/无法连接服务器/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
})


test('401 调用 onSessionExpired 并退出 busy', async () => {
  const fetchMock = vi.fn().mockResolvedValue(response(401, { error: 'unauthenticated' }))
  vi.stubGlobal('fetch', fetchMock)
  const expired = vi.fn()
  render(
    <DelegationTakeover
      node={node}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onSessionExpired={expired}
    />,
  )
  const button = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  fireEvent.click(button)
  await waitFor(() => expect(expired).toHaveBeenCalledTimes(1))
  expect(screen.getByText(/登录已失效/)).toBeTruthy()
  expect(button.getAttribute('aria-busy')).toBe('false')
  expect(button.disabled).toBe(true)
})

test('成功后权威节点 epoch 更新回到 ready，不再显示核对中', async () => {
  const fetchMock = vi.fn().mockResolvedValue(
    response(200, {
      delegation_id: node.delegation_id,
      controller_kind: 'http_browser',
      controller_id: 'browser:test',
      controller_epoch: 3,
      previous_controller_kind: 'http_browser',
      previous_controller_id: 'browser:other',
      previous_epoch: 2,
      changed: true,
      event_seq: 4,
      updated_at: 10,
    }),
  )
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  const view = render(
    <DelegationTakeover
      node={node}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/接管已提交，正在核对控制权/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)

  view.rerender(
    <DelegationTakeover
      node={{ ...node, controller_epoch: 3 }}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  await waitFor(() =>
    expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(false),
  )
  expect(screen.queryByText(/接管已提交|正在核对|重新核实控制权/)).toBeNull()
  expect(screen.queryByRole('button', { name: /仅重新核实控制权/ })).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('409 stale_controller_epoch 后权威 epoch 到达回到 ready', async () => {
  const fetchMock = vi.fn().mockResolvedValue(response(409, { error: 'stale_controller_epoch' }))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  const view = render(
    <DelegationTakeover
      node={node}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
  expect(refresh).toHaveBeenCalledTimes(1)
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)

  view.rerender(
    <DelegationTakeover
      node={{ ...node, controller_epoch: 3 }}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  await waitFor(() =>
    expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(false),
  )
  expect(screen.queryByText(/控制权已被其他客户端更新/)).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('网络失败退出 busy，仅重新核实控制权只触发 GET 回调，权威 epoch 更新后回到 ready', async () => {
  const fetchMock = vi.fn().mockRejectedValue(new Error('network'))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  const view = render(
    <DelegationTakeover
      node={node}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  const takeoverButton = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  fireEvent.click(takeoverButton)
  await waitFor(() => expect(screen.getByText(/无法连接服务器，控制权未核实/)).toBeTruthy())
  expect(takeoverButton.getAttribute('aria-busy')).toBe('false')
  expect(takeoverButton.disabled).toBe(true)
  const retry = screen.getByRole('button', { name: /仅重新核实控制权/ })
  fireEvent.click(retry)
  expect(refresh).toHaveBeenCalledTimes(1)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(screen.getByText(/正在重新核实控制权/)).toBeTruthy()

  view.rerender(
    <DelegationTakeover
      node={{ ...node, controller_epoch: 3 }}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
      onRefresh={refresh}
    />,
  )
  await waitFor(() =>
    expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(false),
  )
  expect(screen.queryByText(/无法连接服务器|正在重新核实/)).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('提交待核实后权威节点进入终态保留终态提示且不可点', async () => {
  const fetchMock = vi.fn().mockResolvedValue(
    response(200, {
      delegation_id: node.delegation_id,
      controller_kind: 'http_browser',
      controller_id: 'browser:test',
      controller_epoch: 3,
      previous_controller_kind: 'http_browser',
      previous_controller_id: 'browser:other',
      previous_epoch: 2,
      changed: true,
      event_seq: 4,
      updated_at: 10,
    }),
  )
  vi.stubGlobal('fetch', fetchMock)
  const view = render(
    <DelegationTakeover
      node={node}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/接管已提交/)).toBeTruthy())

  view.rerender(
    <DelegationTakeover
      node={{ ...node, controller_epoch: 3, state: 'succeeded' }}
      csrfToken="csrf"
      connection="connected"
      targetStatus="online"
    />,
  )
  await waitFor(() => expect(screen.getByText(/会话已结束，不能继续操作/)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.queryByRole('button', { name: /仅重新核实控制权/ })).toBeNull()
  expect(screen.queryByText(/接管已提交/)).toBeNull()
})
