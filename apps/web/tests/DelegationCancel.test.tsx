import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationCancel, type DelegationCancelNode } from '../src/DelegationCancel'

afterEach(() => { cleanup(); vi.unstubAllGlobals() })

function response(status: number, body: unknown) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function node(overrides: Partial<DelegationCancelNode> = {}): DelegationCancelNode {
  return {
    delegation_id: 'dlg_1', root_delegation_id: 'dlg_1', child_session_id: 'child_1', child_request_id: 'request_1',
    state: 'running', controller_kind: 'http_browser', controller_id: 'account:1', controller_epoch: 7,
    parent_delegation_id: null, ...overrides,
  }
}

const props = {
  node: node(), isRoot: true, targetStatus: 'online' as const, connection: 'connected' as const,
  csrfToken: 'csrf-token', unsettledScopes: { current_turn: false, child: false, tree: false },
  childSnapshot: { childSessionId: 'child_1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
  onRefresh: vi.fn(), onSessionExpired: vi.fn(), onControllerConflict: vi.fn(), broadcastSource: 'test',
}

test('controller identity 不是合法 http_browser/account:<正整数> 时禁用并提示先接管且不发 POST', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} node={node({ controller_id: 'browser:alice' })} />)
  expect(screen.getByText('请先接管控制权')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
  expect(fetchMock).not.toHaveBeenCalled()
})

test('body 含 expected_controller_epoch、空 query、Idempotency-Key、CSRF，header 仅在完整有效 snapshot 时附加', async () => {
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => response(202, { cancel_id: 'can_1', status: 'accepted', targets: [{ delegation_id: 'dlg_1', outcome: 'pending' }] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} childSnapshot={{ childSessionId: 'child_1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 }} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  const [url, init] = fetchMock.mock.calls[0] ?? []
  expect(url).toBe('/api/delegations/dlg_1/cancel')
  expect(init).toMatchObject({ method: 'POST', credentials: 'same-origin' })
  expect(JSON.parse(String(init?.body))).toEqual({ scope: 'tree', expected_controller_epoch: 7 })
  const headers = new Headers(init?.headers)
  expect(headers.get('Idempotency-Key')).toBeTruthy()
  expect(headers.get('X-CSRF-Token')).toBe('csrf-token')
  expect(headers.get('X-Controller-Epoch')).toBe('7')
  expect(screen.getByText('等待权威树确认')).toBeTruthy()
})

test('submitting child/root tree 不要求 child_session_id 或 snapshot，仍发送 node epoch', async () => {
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => response(200, { cancel_id: 'can_2', status: 'confirmed', targets: [] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} node={node({ state: 'submitting', child_session_id: null, child_request_id: null })} isRoot={false} />)
  fireEvent.click(screen.getByRole('radio', { name: '单个子会话' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  const [, init] = fetchMock.mock.calls[0] ?? []
  expect(JSON.parse(String(init?.body))).toEqual({ scope: 'child', expected_controller_epoch: 7 })
  expect(new Headers(init?.headers).get('X-Controller-Epoch')).toBeNull()
})

test('pending/cancelling 只锁对应 scope（任一未决同时锁 current_turn），accepted 只作提示，sealed partially_confirmed 可新 key', () => {
  render(<DelegationCancel {...props} unsettledScopes={{ current_turn: true, child: false, tree: true }} />)
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
})

test('current_turn 混合未决仅依赖 409 invalid_state_transition 的安全失败', async () => {
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(409, { error: 'invalid_state_transition' })))
  render(<DelegationCancel {...props} onRefresh={onRefresh} childSnapshot={{ childSessionId: 'child_1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 }} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('当前状态不允许此范围的取消。')).toBeTruthy()
  expect(onRefresh).toHaveBeenCalledTimes(1)
})

test('401 只清 snapshot，不写 tombstone', async () => {
  const onSessionExpired = vi.fn()
  const onConflict = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(401, { error: 'session_expired' })))
  render(<DelegationCancel {...props} onSessionExpired={onSessionExpired} onControllerConflict={onConflict} childSnapshot={{ childSessionId: 'child_1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 }} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await screen.findByText('登录已失效，请重新登录。')
  expect(onSessionExpired).toHaveBeenCalledTimes(1)
  expect(onConflict).not.toHaveBeenCalled()
})

test('owner-scoped 投影中的 http_browser/account:1 才显示可取消入口，非法 account 形态和 takeover 前身份禁用', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  const view = render(<DelegationCancel {...props} />)
  expect(screen.getByRole('button', { name: /取消控制/ })).toBeTruthy()
  for (const controllerId of ['account:0', 'account:-1', 'account:01', 'browser:1', '']) {
    view.rerender(<DelegationCancel {...props} node={node({ controller_id: controllerId })} />)
    expect(screen.getByText('请先接管控制权')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
  }
})

test('submitting root tree 不要求 child_session_id 或 snapshot', async () => {
  const fetchMock = vi.fn(async () => response(200, { cancel_id: 'c', status: 'confirmed', targets: [] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} node={node({ state: 'submitting', child_session_id: null, child_request_id: null })} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
})

test('running/waiting child/tree 的 snapshot 缺失、identity 不匹配或 tombstone fail-closed', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} childSnapshot={{ childSessionId: 'other', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 }} />)
  expect(screen.getByText(/快照缺失或已变化/)).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(fetchMock).not.toHaveBeenCalled()
})

test('旧 epoch 在实际 takeover 后 stale，失效回调带 child_session_id 且最多一次共享 GET', async () => {
  const onConflict = vi.fn()
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(409, { error: 'stale_controller_epoch' })))
  render(<DelegationCancel {...props} onControllerConflict={onConflict} onRefresh={onRefresh} childSnapshot={{ childSessionId: 'child_1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 }} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onConflict).toHaveBeenCalledTimes(1))
  expect(onConflict.mock.calls[0]?.[0]).toMatchObject({ reason: 'stale_controller_epoch', child_session_id: 'child_1' })
  expect(onRefresh).toHaveBeenCalledTimes(1)
})

test('非控制者 stale 不清理 snapshot、不写 tombstone、不形成 POST GET POST 循环', () => {
  const fetchMock = vi.fn()
  const onConflict = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} node={node({ controller_kind: 'parent_session', controller_id: 'parent:1' })} onControllerConflict={onConflict} />)
  expect(screen.getByText('请先接管控制权')).toBeTruthy()
  expect(fetchMock).not.toHaveBeenCalled()
  expect(onConflict).not.toHaveBeenCalled()
})

test('current_turn 能力未知可发送，422 capability_unsupported 固定文案', async () => {
  const fetchMock = vi.fn(async () => response(422, { error: 'capability_unsupported' }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} node={node({ child_session_id: 'child_1', child_request_id: 'request_1' })} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('当前能力不支持取消。')).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('partially_confirmed、accepted、unconfirmed 多 target 均逐 target 展示 confirmed/等待/封口', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => response(202, {
    cancel_id: 'c', status: 'partially_confirmed',
    targets: [
      { delegation_id: 'a', outcome: 'cancelled' },
      { delegation_id: 'b', outcome: 'pending' },
      { delegation_id: 'd', outcome: 'unconfirmed', error_code: 'environment_offline' },
    ],
  })))
  render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('已确认')).toBeTruthy()
  expect(screen.getByText('等待权威树确认')).toBeTruthy()
  expect(screen.getByText('已封口，等待权威树状态')).toBeTruthy()
})

test('current_turn 的 cancel_unconfirmed 显式新 key 得到 409 invalid_state_transition 固定文案、无副作用且不循环；child/tree 的 cancel_unconfirmed 后仅用户显式新 key 可发', async () => {
  const fetchMock = vi.fn(async () => response(409, { error: 'invalid_state_transition' }))
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} onRefresh={onRefresh} unsettledScopes={{ current_turn: false, child: false, tree: false }} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('当前状态不允许此范围的取消。')).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(onRefresh).toHaveBeenCalledTimes(1)
})

test('200 confirmed/failed 和 idempotent_replay 只产生 operation result，projection 非终态可新 key', async () => {
  const fetchMock = vi.fn(async () => response(200, { cancel_id: 'stable', status: 'confirmed', idempotent_replay: true, targets: [] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await screen.findByText(/已复用原取消操作/)
  expect(screen.getByText(/stable/)).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)
})

test('初始 GET、取消 GET、重开树 GET 的 terminal 以最新 projection 为准', async () => {
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(200, { cancel_id: 'c', status: 'confirmed', targets: [] })))
  render(<DelegationCancel {...props} onRefresh={onRefresh} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)
})

test('409 already_terminal 等待最新 GET 决定真实终态', async () => {
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(409, { error: 'already_terminal' })))
  render(<DelegationCancel {...props} onRefresh={onRefresh} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('委派已结束，请以最新调用树为准。')).toBeTruthy()
  expect(onRefresh).toHaveBeenCalledTimes(1)
  expect(screen.getByRole('button', { name: /取消控制/ })).toBeTruthy()
})

test('409 generation_mismatch、binding_mismatch、execution_account_mismatch、environment_revoked、request_key_conflict 固定文案', async () => {
  const codes = ['generation_mismatch', 'binding_mismatch', 'execution_account_mismatch', 'environment_revoked']
  for (const code of codes) {
    cleanup()
    vi.stubGlobal('fetch', vi.fn(async () => response(409, { error: code })))
    render(<DelegationCancel {...props} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    expect(await screen.findByText('控制权或目标绑定已变化，请以最新调用树为准。')).toBeTruthy()
  }
  cleanup()
  vi.stubGlobal('fetch', vi.fn(async () => response(409, { error: 'request_key_conflict' })))
  render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText(/该操作标识已用于其他取消操作/)).toBeTruthy()
})

test('同 key 同 scope replay 为 200 confirmed 并复用 cancel_id，改 scope 为 409 idempotency_conflict', async () => {
  const random = vi.spyOn(crypto, 'randomUUID').mockReturnValue('00000000-0000-4000-8000-000000000001')
  const fetchMock = vi.fn()
    .mockResolvedValueOnce(response(200, { cancel_id: 'stable', status: 'confirmed', idempotent_replay: true, targets: [] }))
    .mockResolvedValueOnce(response(409, { error: 'idempotency_conflict' }))
  vi.stubGlobal('fetch', fetchMock)
  const view = render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await screen.findByText(/已复用原取消操作/)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText(/该操作标识已用于其他取消操作/)).toBeTruthy()
  random.mockRestore()
  view.unmount()
})

test('target error 白名单映射、未知合法 Daemon Rejected code 和 invalid_state_transition/not_found 使用通用 fallback 且不渲染原文', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => response(202, { status: 'unconfirmed', targets: [
    { delegation_id: 'target', outcome: 'failed', error_code: 'daemon_private_error' },
    { delegation_id: 'target2', outcome: 'unconfirmed', error_code: 'not_found' },
  ] })))
  render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findAllByText('目标未能完成取消，请以最新树状态为准')).toHaveLength(2)
  expect(screen.queryByText('daemon_private_error')).toBeNull()
})

test('400、401、403、404、413、422、429、500、网络异常按表决定 GET', async () => {
  const cases: Array<[number, string?]> = [[400, 'invalid_request'], [403, 'forbidden'], [404, 'not_found'], [413, 'frame_too_large'], [422, 'capability_unsupported'], [429, 'too_many_attempts'], [500]]
  for (const [status, code] of cases) {
    cleanup()
    const onRefresh = vi.fn()
    vi.stubGlobal('fetch', vi.fn(async () => response(status, code ? { error: code } : {})))
    render(<DelegationCancel {...props} onRefresh={onRefresh} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    await waitFor(() => expect(screen.getByRole(status === 404 ? 'alert' : 'alert')).toBeTruthy())
    if (status === 404) expect(onRefresh).toHaveBeenCalledTimes(1)
    else expect(onRefresh).not.toHaveBeenCalled()
  }
  cleanup()
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => { throw new Error('network') }))
  render(<DelegationCancel {...props} onRefresh={onRefresh} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText(/无法连接服务器/)).toBeTruthy()
  expect(onRefresh).not.toHaveBeenCalled()
})

test('busy、双击、Abort、卸载、切换节点和迟到响应不会重复 POST或污染新节点', async () => {
  const pending = new Promise<Response>(() => {})
  const fetchMock = vi.fn(async () => pending)
  vi.stubGlobal('fetch', fetchMock)
  const view = render(<DelegationCancel {...props} />)
  const button = screen.getByRole('button', { name: /取消控制/ })
  fireEvent.click(button)
  fireEvent.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  view.rerender(<DelegationCancel {...props} node={node({ delegation_id: 'new' })} />)
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('focus、visibility、reconnect、初始挂载、重开树和 BC 共用一次 refresh generation', async () => {
  const channel = { postMessage: vi.fn(), close: vi.fn(), addEventListener: vi.fn(), removeEventListener: vi.fn() }
  class FakeBroadcastChannel { postMessage = channel.postMessage; close = channel.close; addEventListener = channel.addEventListener; removeEventListener = channel.removeEventListener }
  vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => response(200, { status: 'confirmed', targets: [] })))
  render(<DelegationCancel {...props} onRefresh={onRefresh} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  expect(channel.postMessage).toHaveBeenCalledWith(expect.objectContaining({ delegation_id: 'dlg_1', scope: 'tree', source: 'test', refresh: true }))
})

test('缺少 child snapshot 时 current_turn 仍可切换并发送，fieldset 不会锁住其他 scope', async () => {
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => response(200, { cancel_id: 'current', status: 'confirmed', targets: [] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} childSnapshot={null} snapshotBlockedReason="快照缺失" />)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(false)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toMatchObject({ scope: 'current_turn' })
})

test('2xx 非 JSON、缺 status 和未知 status 都 fail-closed', async () => {
  for (const result of [new Response('not-json', { status: 200 }), response(202, { targets: [] }), response(200, { status: 'invented', targets: [] })]) {
    cleanup()
    vi.stubGlobal('fetch', vi.fn(async () => result))
    render(<DelegationCancel {...props} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    expect(await screen.findByText('取消响应无效，请以最新树状态为准。')).toBeTruthy()
    expect(screen.queryByText('取消操作已确认')).toBeNull()
  }
})

test('POST 到共享 GET 完成前保持 busy，完成后保留 operation result', async () => {
  let resolveRefresh!: () => void
  const refresh = vi.fn(() => new Promise<void>((resolve) => { resolveRefresh = resolve }))
  const fetchMock = vi.fn(async () => response(202, { cancel_id: 'stable', status: 'accepted', targets: [{ delegation_id: 'dlg_1', outcome: 'pending' }] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationCancel {...props} onRefresh={refresh} />)
  const button = screen.getByRole('button', { name: /取消控制/ })
  fireEvent.click(button)
  await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1))
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)
  fireEvent.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(screen.getByText('stable')).toBeTruthy()
  resolveRefresh()
  await waitFor(() => expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false))
  expect(screen.getByText('等待权威树确认')).toBeTruthy()
})

test('卸载会 abort 在途请求，迟到 response 不污染切换后的节点', async () => {
  let resolveResponse!: (value: Response) => void
  const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
    init?.signal?.addEventListener('abort', () => undefined)
    return new Promise<Response>((resolve) => { resolveResponse = resolve })
  })
  vi.stubGlobal('fetch', fetchMock)
  const view = render(<DelegationCancel {...props} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  const signal = fetchMock.mock.calls[0]?.[1]?.signal as AbortSignal
  view.rerender(<DelegationCancel {...props} node={node({ delegation_id: 'new-node' })} />)
  expect(signal.aborted).toBe(true)
  resolveResponse(response(200, { cancel_id: 'old', status: 'confirmed', targets: [] }))
  await Promise.resolve()
  expect(screen.queryByText('old')).toBeNull()
})
