import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { StrictMode } from 'react'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationCancel, type ChildSnapshot, type DelegationCancelNode } from '../src/DelegationCancel'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

function jsonResponse(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function makeNode(overrides: Partial<DelegationCancelNode> = {}): DelegationCancelNode {
  return {
    delegation_id: 'dlg_1',
    root_delegation_id: 'dlg_1',
    child_session_id: 'child_1',
    child_request_id: 'request_1',
    state: 'running',
    controller_kind: 'http_browser',
    controller_id: 'account:1',
    controller_epoch: 7,
    parent_delegation_id: null,
    ...overrides,
  }
}

function makeSnapshot(overrides: Partial<ChildSnapshot> = {}): ChildSnapshot {
  return {
    childSessionId: 'child_1',
    controllerKind: 'http_browser',
    controllerId: 'account:1',
    controllerEpoch: 7,
    ...overrides,
  }
}

function makeProps(overrides: Partial<Parameters<typeof DelegationCancel>[0]> = {}) {
  return {
    node: makeNode(),
    isRoot: true,
    targetStatus: 'online' as const,
    connection: 'connected' as const,
    csrfToken: 'csrf-token',
    unsettledScopes: { current_turn: false, child: false, tree: false },
    childSnapshot: makeSnapshot(),
    onRefresh: vi.fn(),
    onSessionExpired: vi.fn(),
    onControllerConflict: vi.fn(),
    broadcastSource: 'test-source',
    ...overrides,
  }
}

interface RecordedCancelRequest {
  url: string
  pathname: string
  search: string
  delegationId: string
  method: string
  credentials: RequestCredentials | undefined
  csrfToken: string | null
  idempotencyKey: string | null
  controllerEpochHeader: string | null
  scope: string
  expectedControllerEpoch: number
  rawBody: Record<string, unknown>
  signal: AbortSignal | null | undefined
}

interface StubDelegationState {
  state: string
  controllerKind: string
  controllerId: string
  controllerEpoch: number
  conflictError?: 'generation_mismatch' | 'binding_mismatch' | 'execution_account_mismatch' | 'environment_revoked' | 'request_key_conflict'
  useRequestKeyConflictOnScopeMismatch?: boolean
  capabilityUnsupported?: boolean
  hasCancelUnconfirmed?: boolean
  d5ChildTreeOutcome?: {
    httpStatus: 200 | 202
    status: 'confirmed' | 'unconfirmed' | 'partially_confirmed'
    targets: Array<{ delegation_id: string; outcome: string; error_code?: string }>
  }
  nextOperation?: {
    httpStatus: 200 | 202
    status: 'accepted' | 'partially_confirmed' | 'confirmed' | 'unconfirmed' | 'failed'
    targets: Array<{ delegation_id: string; outcome: string; error_code?: string }>
  }
}

function createCancelTransportStub(initial: Record<string, Partial<StubDelegationState>> = {}) {
  const delegations = new Map<string, StubDelegationState>()
  for (const [id, partial] of Object.entries(initial)) {
    delegations.set(id, {
      state: 'running',
      controllerKind: 'http_browser',
      controllerId: 'account:1',
      controllerEpoch: 7,
      ...partial,
    })
  }
  if (!delegations.has('dlg_1')) {
    delegations.set('dlg_1', {
      state: 'running',
      controllerKind: 'http_browser',
      controllerId: 'account:1',
      controllerEpoch: 7,
    })
  }

  const idempotencyRecords = new Map<
    string,
    {
      scope: string
      expectedControllerEpoch: number
      httpStatus: 200 | 202
      payload: Record<string, unknown>
    }
  >()
  const requests: RecordedCancelRequest[] = []
  let cancelSeq = 0
  let forcedError: { status: number; body: unknown } | null = null
  let expectedCsrf: string | null = 'csrf-token'

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const rawUrl = String(input)
    const parsedUrl = new URL(rawUrl, 'https://clowder.test')
    const match = /^\/api\/delegations\/([^/]+)\/cancel$/.exec(parsedUrl.pathname)
    if (!match) {
      return jsonResponse(404, { error: 'not_found' })
    }
    const delegationId = decodeURIComponent(match[1] ?? '')
    const headers = new Headers(init?.headers)
    const csrfToken = headers.get('X-CSRF-Token')
    const idempotencyKey = headers.get('Idempotency-Key')
    const controllerEpochHeader = headers.get('X-Controller-Epoch')
    const rawBody = JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>

    requests.push({
      url: rawUrl,
      pathname: parsedUrl.pathname,
      search: parsedUrl.search,
      delegationId,
      method: init?.method ?? 'GET',
      credentials: init?.credentials,
      csrfToken,
      idempotencyKey,
      controllerEpochHeader,
      scope: String(rawBody.scope ?? ''),
      expectedControllerEpoch: Number(rawBody.expected_controller_epoch),
      rawBody,
      signal: init?.signal,
    })

    if (forcedError) {
      return jsonResponse(forcedError.status, forcedError.body)
    }
    if (parsedUrl.search !== '') {
      return jsonResponse(400, { error: 'invalid_query' })
    }
    if (expectedCsrf !== null && csrfToken !== expectedCsrf) {
      return jsonResponse(403, { error: 'invalid_csrf' })
    }
    if (!idempotencyKey || idempotencyKey.trim().length === 0) {
      return jsonResponse(400, { error: 'invalid_idempotency_key' })
    }
    const bodyKeys = Object.keys(rawBody).sort()
    if (bodyKeys.length !== 2 || bodyKeys[0] !== 'expected_controller_epoch' || bodyKeys[1] !== 'scope') {
      return jsonResponse(400, { error: 'invalid_request' })
    }

    const record = delegations.get(delegationId)
    if (!record) {
      return jsonResponse(404, { error: 'not_found' })
    }

    // Server CAS checks (controller_kind, controller_id, expected_controller_epoch) first.
    if (
      record.controllerKind !== 'http_browser' ||
      record.controllerId !== 'account:1' ||
      rawBody.expected_controller_epoch !== record.controllerEpoch
    ) {
      return jsonResponse(409, { error: 'stale_controller_epoch' })
    }

    // Idempotency lookup under current controller epoch.
    const idemSlot = `${delegationId}::${idempotencyKey}`
    const existing = idempotencyRecords.get(idemSlot)
    if (existing) {
      if (
        existing.scope === rawBody.scope &&
        existing.expectedControllerEpoch === rawBody.expected_controller_epoch
      ) {
        return jsonResponse(existing.httpStatus, {
          ...existing.payload,
          idempotent_replay: true,
        })
      }
      return jsonResponse(409, {
        error: record.useRequestKeyConflictOnScopeMismatch ? 'request_key_conflict' : 'idempotency_conflict',
      })
    }

    if (record.conflictError === 'request_key_conflict') {
      return jsonResponse(409, { error: 'request_key_conflict' })
    }

    if (['succeeded', 'failed', 'cancelled', 'incomplete'].includes(record.state)) {
      return jsonResponse(409, { error: 'already_terminal' })
    }

    if (record.conflictError) {
      return jsonResponse(409, { error: record.conflictError })
    }

    if (record.capabilityUnsupported) {
      return jsonResponse(422, { error: 'capability_unsupported' })
    }

    if (record.hasCancelUnconfirmed) {
      if (rawBody.scope === 'current_turn') {
        return jsonResponse(409, { error: 'invalid_state_transition' })
      }
      const d5 = record.d5ChildTreeOutcome ?? {
        httpStatus: 200 as const,
        status: 'confirmed' as const,
        targets: [{ delegation_id: delegationId, outcome: 'cancelled' }],
      }
      const cancelId = `can_${++cancelSeq}`
      const payload = {
        cancel_id: cancelId,
        scope: rawBody.scope,
        status: d5.status,
        expected_controller_epoch: record.controllerEpoch,
        idempotent_replay: false,
        targets: d5.targets,
      }
      idempotencyRecords.set(idemSlot, {
        scope: String(rawBody.scope),
        expectedControllerEpoch: Number(rawBody.expected_controller_epoch),
        httpStatus: d5.httpStatus,
        payload,
      })
      return jsonResponse(d5.httpStatus, payload)
    }

    const op = record.nextOperation ?? {
      httpStatus: 200 as const,
      status: 'confirmed' as const,
      targets: [{ delegation_id: delegationId, outcome: 'cancelled' }],
    }
    const cancelId = `can_${++cancelSeq}`
    const payload = {
      cancel_id: cancelId,
      scope: rawBody.scope,
      status: op.status,
      expected_controller_epoch: record.controllerEpoch,
      idempotent_replay: false,
      targets: op.targets,
    }
    idempotencyRecords.set(idemSlot, {
      scope: String(rawBody.scope),
      expectedControllerEpoch: Number(rawBody.expected_controller_epoch),
      httpStatus: op.httpStatus,
      payload,
    })
    return jsonResponse(op.httpStatus, payload)
  })

  return {
    fetchMock,
    requests,
    delegations,
    setForcedError(error: { status: number; body: unknown } | null) {
      forcedError = error
    },
    setExpectedCsrf(token: string | null) {
      expectedCsrf = token
    },
  }
}

test('controller identity 不是合法 http_browser/account:<正整数> 时禁用并提示先接管且不发 POST', () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)
  const invalidIdentities: Array<Partial<DelegationCancelNode>> = [
    { controller_kind: 'parent_session', controller_id: 'ses_parent_1' },
    { controller_kind: 'http_token', controller_id: 'token:1' },
    { controller_kind: 'http_browser', controller_id: 'browser:alice' },
    { controller_kind: 'http_browser', controller_id: 'account:0' },
    { controller_kind: 'http_browser', controller_id: 'account:-1' },
    { controller_kind: 'http_browser', controller_id: 'account:01' },
    { controller_kind: 'http_browser', controller_id: 'account:alice' },
    { controller_kind: 'http_browser', controller_id: '' },
  ]
  for (const identity of invalidIdentities) {
    cleanup()
    const { container } = render(<DelegationCancel {...makeProps({ node: makeNode(identity) })} />)
    expect(screen.getByText('请先接管控制权')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
    expect(container.querySelectorAll('input, button')).toHaveLength(0)
  }
  expect(stub.fetchMock).not.toHaveBeenCalled()
})

test('owner-scoped 投影中的 http_browser/account:1 才显示可取消入口，非法 account 形态和 takeover 前身份禁用', async () => {
  const stub = createCancelTransportStub({
    dlg_1: { controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const view = render(<DelegationCancel {...makeProps()} />)
  expect(screen.getByRole('button', { name: /取消控制/ })).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // Valid positive integer account:42 is also accepted.
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ controller_id: 'account:42' }),
        childSnapshot: makeSnapshot({ controllerId: 'account:42' }),
      })}
    />,
  )
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // Before takeover (parent_session / http_token) or malformed browser id disables and hides controls.
  for (const bad of [
    { controller_kind: 'parent_session', controller_id: 'clw_ses_parent' },
    { controller_kind: 'http_token', controller_id: 'account:1' },
    { controller_kind: 'http_browser', controller_id: 'account:0' },
    { controller_kind: 'http_browser', controller_id: 'account:-2' },
    { controller_kind: 'http_browser', controller_id: 'account:01' },
    { controller_kind: 'http_browser', controller_id: 'browser:1' },
    { controller_kind: 'http_browser', controller_id: '' },
  ]) {
    view.rerender(<DelegationCancel {...makeProps({ node: makeNode(bad) })} />)
    expect(screen.getByText('请先接管控制权')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
  }
  expect(stub.requests).toHaveLength(0)
})

test('body 含 expected_controller_epoch、空 query、Idempotency-Key、CSRF，header 仅在完整有效 snapshot 时附加', async () => {
  const stub = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'accepted',
        targets: [{ delegation_id: 'dlg_1', outcome: 'pending' }],
      },
    },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(1))

  const req1 = stub.requests[0]!
  expect(req1.pathname).toBe('/api/delegations/dlg_1/cancel')
  expect(req1.search).toBe('')
  expect(req1.method).toBe('POST')
  expect(req1.credentials).toBe('same-origin')
  expect(req1.rawBody).toEqual({ scope: 'tree', expected_controller_epoch: 7 })
  expect(Object.keys(req1.rawBody).sort()).toEqual(['expected_controller_epoch', 'scope'])
  expect(req1.idempotencyKey).toBeTruthy()
  expect(req1.csrfToken).toBe('csrf-token')
  expect(req1.controllerEpochHeader).toBe('7')
  expect(screen.getByText('等待权威树确认')).toBeTruthy()

  // Without valid snapshot, current_turn still sends body epoch and omits X-Controller-Epoch header.
  cleanup()
  render(<DelegationCancel {...makeProps({ childSnapshot: null })} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(2))
  const req2 = stub.requests[1]!
  expect(req2.rawBody).toEqual({ scope: 'current_turn', expected_controller_epoch: 7 })
  expect(req2.controllerEpochHeader).toBeNull()
  expect(req2.idempotencyKey).not.toBe(req1.idempotencyKey)
})

test('submitting child/root tree 不要求 child_session_id 或 snapshot，仍发送 node epoch', async () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)

  // 1) submitting child (non-root) without snapshot and even with tombstone reason: current_turn disabled, child enabled.
  render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ state: 'submitting', child_session_id: null, child_request_id: null }),
        isRoot: false,
        childSnapshot: null,
        snapshotBlockedReason: '子会话控制权快照已失效，请刷新调用树。',
      })}
    />,
  )
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(1))
  expect(stub.requests[0]!.rawBody).toEqual({ scope: 'child', expected_controller_epoch: 7 })
  expect(stub.requests[0]!.controllerEpochHeader).toBeNull()

  // 2) submitting root tree without snapshot and even with tombstone reason: current_turn disabled, child & tree enabled.
  cleanup()
  render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ state: 'submitting', child_session_id: null, child_request_id: null }),
        isRoot: true,
        childSnapshot: null,
        snapshotBlockedReason: '子会话控制权快照已失效，请刷新调用树。',
      })}
    />,
  )
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(2))
  expect(stub.requests[1]!.rawBody).toEqual({ scope: 'tree', expected_controller_epoch: 7 })
  expect(stub.requests[1]!.controllerEpochHeader).toBeNull()
})

test('running/waiting child/tree 的 snapshot 缺失、identity 不匹配或 tombstone fail-closed', async () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)

  const invalidCases: Array<{ label: string; state: 'running' | 'waiting'; childSnapshot: ChildSnapshot | null; snapshotBlockedReason?: string }> = [
    { label: 'running-missing-no-reason', state: 'running', childSnapshot: null },
    { label: 'waiting-missing-no-reason', state: 'waiting', childSnapshot: null },
    { label: 'running-child-id-mismatch', state: 'running', childSnapshot: makeSnapshot({ childSessionId: 'other_child' }) },
    { label: 'waiting-kind-mismatch', state: 'waiting', childSnapshot: makeSnapshot({ controllerKind: 'http_token' }) },
    { label: 'running-controller-id-mismatch', state: 'running', childSnapshot: makeSnapshot({ controllerId: 'account:2' }) },
    { label: 'waiting-epoch-mismatch', state: 'waiting', childSnapshot: makeSnapshot({ controllerEpoch: 6 }) },
    { label: 'running-tombstone', state: 'running', childSnapshot: makeSnapshot(), snapshotBlockedReason: '子会话控制权快照已失效，请刷新调用树。' },
    { label: 'waiting-tombstone', state: 'waiting', childSnapshot: makeSnapshot(), snapshotBlockedReason: '子会话控制权快照已失效，请刷新调用树。' },
  ]

  for (const item of invalidCases) {
    cleanup()
    const beforeCount = stub.requests.length
    render(
      <DelegationCancel
        {...makeProps({
          node: makeNode({ state: item.state }),
          isRoot: true,
          childSnapshot: item.childSnapshot,
          snapshotBlockedReason: item.snapshotBlockedReason,
        })}
      />,
    )

    // Initial selectedScope is 'tree': tree & child radios disabled, button disabled, clicking sends 0 POST.
    const treeRadio = screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement
    const childRadio = screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement
    const currentTurnRadio = screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement
    const button = screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement

    expect(treeRadio.disabled, item.label).toBe(true)
    expect(childRadio.disabled, item.label).toBe(true)
    expect(currentTurnRadio.disabled, item.label).toBe(false)
    expect(button.disabled, item.label).toBe(true)

    fireEvent.click(button)
    expect(stub.requests.length, item.label).toBe(beforeCount)

    // Switching to current_turn MUST keep child & tree radios disabled (per-candidate snapshot gating!).
    fireEvent.click(currentTurnRadio)
    expect(treeRadio.disabled, `${item.label}-after-switch`).toBe(true)
    expect(childRadio.disabled, `${item.label}-after-switch`).toBe(true)
    expect(button.disabled, `${item.label}-after-switch`).toBe(false)

    // Submitting current_turn succeeds without X-Controller-Epoch header (tombstone/missing snapshot does not block current_turn).
    fireEvent.click(button)
    await waitFor(() => expect(stub.requests.length).toBe(beforeCount + 1))
    const latest = stub.requests.at(-1)!
    expect(latest.rawBody).toEqual({ scope: 'current_turn', expected_controller_epoch: 7 })
    expect(latest.controllerEpochHeader).toBeNull()
  }
})

test('running 变更为 submitting 同引用 rerender 立即禁用 current_turn 按钮', () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)
  const sharedUnsettled = { current_turn: false, child: false, tree: false }
  const sharedSnapshot = makeSnapshot()
  const onRefresh = vi.fn()
  const onSessionExpired = vi.fn()
  const onControllerConflict = vi.fn()
  const baseNode = makeNode({ state: 'running' })

  const view = render(
    <DelegationCancel
      node={baseNode}
      isRoot
      targetStatus="online"
      connection="connected"
      csrfToken="csrf-token"
      childSnapshot={sharedSnapshot}
      unsettledScopes={sharedUnsettled}
      onRefresh={onRefresh}
      onSessionExpired={onSessionExpired}
      onControllerConflict={onControllerConflict}
      broadcastSource="test"
    />,
  )

  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // Rerender keeping identical unsettledScopes/childSnapshot/callbacks and identityKey, changing only node.state.
  view.rerender(
    <DelegationCancel
      node={{ ...baseNode, state: 'submitting' }}
      isRoot
      targetStatus="online"
      connection="connected"
      csrfToken="csrf-token"
      childSnapshot={sharedSnapshot}
      unsettledScopes={sharedUnsettled}
      onRefresh={onRefresh}
      onSessionExpired={onSessionExpired}
      onControllerConflict={onControllerConflict}
      broadcastSource="test"
    />,
  )

  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText('当前轮次正在提交，暂时不能取消。')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(stub.requests).toHaveLength(0)
})

test('旧 epoch 在实际 takeover 后 stale，失效回调带 child_session_id 且最多一次共享 GET', async () => {
  // Server already moved to epoch 8 via real takeover; UI still holds epoch 7.
  const stub = createCancelTransportStub({
    dlg_1: { controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 8 },
  })
  vi.stubGlobal('fetch', stub.fetchMock)

  const sharedRefresh = deferred<void>()
  const onRefresh = vi.fn()
  const onConflict = vi.fn(() => sharedRefresh.promise)

  const view = render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ controller_epoch: 7 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 7 }),
        onRefresh,
        onControllerConflict: onConflict,
      })}
    />,
  )

  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onConflict).toHaveBeenCalledTimes(1))
  expect(onConflict).toHaveBeenCalledWith({
    reason: 'stale_controller_epoch',
    child_session_id: 'child_1',
    invalidateChildSessionIds: ['child_1'],
  })
  // Because onControllerConflict returned the shared refresh promise, onRefresh must NOT fire a second GET.
  expect(onRefresh).not.toHaveBeenCalled()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  // Shared GET completes and returns updated epoch 8 + fresh snapshot.
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ controller_epoch: 8 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 8 }),
        onRefresh,
        onControllerConflict: onConflict,
      })}
    />,
  )
  await act(async () => {
    sharedRefresh.resolve()
    await sharedRefresh.promise
  })
  expect(onRefresh).not.toHaveBeenCalled()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // Now submitting with epoch 8 succeeds!
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(2))
  expect(stub.requests[1]!.expectedControllerEpoch).toBe(8)
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
})

test('非控制者 stale 不清理 snapshot、不写 tombstone、不形成 POST GET POST 循环', async () => {
  // 1) Non-browser identity blocks before any POST.
  const stub = createCancelTransportStub({
    dlg_1: { controllerKind: 'parent_session', controllerId: 'parent:1', controllerEpoch: 7 },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const onConflict = vi.fn()
  const onRefresh = vi.fn()
  render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ controller_kind: 'parent_session', controller_id: 'parent:1' }),
        onControllerConflict: onConflict,
        onRefresh,
      })}
    />,
  )
  expect(screen.getByText('请先接管控制权')).toBeTruthy()
  expect(stub.requests).toHaveLength(0)
  expect(onConflict).not.toHaveBeenCalled()
  expect(onRefresh).not.toHaveBeenCalled()

  // 2) Stale 409 whose refresh returns unchanged identity/epoch blocks ALL scopes (including current_turn) with zero loop.
  cleanup()
  const staleStub = createCancelTransportStub({
    dlg_1: { controllerKind: 'http_token', controllerId: 'token:9', controllerEpoch: 7 },
  })
  vi.stubGlobal('fetch', staleStub.fetchMock)
  const conflictRefresh = vi.fn(async () => {})
  const extraRefresh = vi.fn()
  render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ controller_kind: 'http_browser', controller_id: 'account:1', controller_epoch: 7 }),
        onControllerConflict: conflictRefresh,
        onRefresh: extraRefresh,
      })}
    />,
  )

  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('请先接管控制权')).toBeTruthy()
  expect(conflictRefresh).toHaveBeenCalledTimes(1)
  expect(extraRefresh).not.toHaveBeenCalled()
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  // Clicking again cannot cause a POST -> GET -> POST loop.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(staleStub.requests).toHaveLength(1)
})

test('current_turn 能力未知可发送，422 capability_unsupported 固定文案', async () => {
  const stub = createCancelTransportStub({
    dlg_1: { capabilityUnsupported: true },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const onRefresh = vi.fn()
  render(<DelegationCancel {...makeProps({ onRefresh })} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('当前能力不支持取消。')).toBeTruthy()
  expect(screen.queryByText(/capability_unsupported/)).toBeNull()
  expect(stub.requests).toHaveLength(1)
  expect(stub.requests[0]!.scope).toBe('current_turn')
  expect(onRefresh).not.toHaveBeenCalled()
})

test('pending/cancelling 只锁对应 scope（任一未决同时锁 current_turn），accepted 只作提示，sealed partially_confirmed 可新 key', async () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)

  // 1) current_turn pending -> only current_turn locked.
  const view = render(<DelegationCancel {...makeProps({ unsettledScopes: { current_turn: true, child: false, tree: false } })} />)
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false)

  // 2) child pending -> child + current_turn locked, tree unlocked.
  view.rerender(<DelegationCancel {...makeProps({ unsettledScopes: { current_turn: true, child: true, tree: false } })} />)
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false)

  // 3) tree pending -> tree + current_turn locked, child unlocked.
  view.rerender(<DelegationCancel {...makeProps({ unsettledScopes: { current_turn: true, child: false, tree: true } })} />)
  expect((screen.getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((screen.getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  expect((screen.getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)

  // 4) accepted (hint only) and sealed partially_confirmed (no pending/cancelling) allow explicit new key.
  stub.delegations.set('dlg_1', {
    state: 'running',
    controllerKind: 'http_browser',
    controllerId: 'account:1',
    controllerEpoch: 7,
    nextOperation: {
      httpStatus: 202,
      status: 'partially_confirmed',
      targets: [
        { delegation_id: 'dlg_1', outcome: 'cancelled' },
        { delegation_id: 'dlg_2', outcome: 'epoch_fenced' },
      ],
    },
  })
  view.rerender(<DelegationCancel {...makeProps({ unsettledScopes: { current_turn: false, child: false, tree: false } })} />)
  fireEvent.click(screen.getByRole('radio', { name: '整棵树' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消部分确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('已确认')).toBeTruthy()
  expect(screen.getByText('已封口：控制权代次已变化')).toBeTruthy()

  // Because projection has no pending/cancelling (sealed partial), user can immediately issue a new key.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(2))
  expect(stub.requests[1]!.idempotencyKey).not.toBe(stub.requests[0]!.idempotencyKey)
})

test('partially_confirmed、accepted、unconfirmed 多 target 均逐 target 展示 confirmed/等待/封口', async () => {
  // 1) 202 accepted with mixed waiting + sealed targets (must not show all as waiting).
  const stub1 = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'accepted',
        targets: [
          { delegation_id: 'dlg_wait_1', outcome: 'pending' },
          { delegation_id: 'dlg_wait_2', outcome: 'cancelling' },
          { delegation_id: 'dlg_fenced', outcome: 'epoch_fenced' },
          { delegation_id: 'dlg_done', outcome: 'already_terminal' },
        ],
      },
    },
  })
  vi.stubGlobal('fetch', stub1.fetchMock)
  render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消已接受，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getAllByText('等待权威树确认')).toHaveLength(2)
  expect(screen.getByText('已封口：控制权代次已变化')).toBeTruthy()
  expect(screen.getByText('已封口：目标已处于终态')).toBeTruthy()

  // 2) 202 partially_confirmed with confirmed + waiting + sealed targets.
  cleanup()
  const stub2 = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'partially_confirmed',
        targets: [
          { delegation_id: 'dlg_ok', outcome: 'cancelled' },
          { delegation_id: 'dlg_pending', outcome: 'pending' },
          { delegation_id: 'dlg_offline', outcome: 'unconfirmed', error_code: 'environment_offline' },
        ],
      },
    },
  })
  vi.stubGlobal('fetch', stub2.fetchMock)
  render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消部分确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('已确认')).toBeTruthy()
  expect(screen.getByText('等待权威树确认')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境离线')).toBeTruthy()

  // 3) 202 unconfirmed with cancel_unconfirmed + delegation_uncertain + environment_revoked.
  cleanup()
  const stub3 = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'unconfirmed',
        targets: [
          { delegation_id: 'dlg_u1', outcome: 'unconfirmed', error_code: 'cancel_unconfirmed' },
          { delegation_id: 'dlg_u2', outcome: 'unconfirmed', error_code: 'delegation_uncertain' },
          { delegation_id: 'dlg_u3', outcome: 'failed', error_code: 'environment_revoked' },
        ],
      },
    },
  })
  vi.stubGlobal('fetch', stub3.fetchMock)
  render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消结果未确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('取消仍未得到确认')).toBeTruthy()
  expect(screen.getByText('结果未确认，委派状态不确定')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境已撤销')).toBeTruthy()
})

test('current_turn 的 cancel_unconfirmed 显式新 key 得到 409 invalid_state_transition 固定文案、无副作用且不循环；child/tree 的 cancel_unconfirmed 后仅用户显式新 key 可发，并消费 D5 聚合的 200 reduced/confirmed 或 202 unconfirmed 逐 target 结果，不自动重试且不承诺 409', async () => {
  // Part A: current_turn receives 202 unconfirmed(cancel_unconfirmed); no auto-retry; explicit new key gets 409 invalid_state_transition.
  const stubA = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'unconfirmed',
        targets: [{ delegation_id: 'dlg_1', outcome: 'unconfirmed', error_code: 'cancel_unconfirmed' }],
      },
    },
  })
  vi.stubGlobal('fetch', stubA.fetchMock)
  const onRefreshA = vi.fn()
  render(<DelegationCancel {...makeProps({ onRefresh: onRefreshA })} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消仍未得到确认')).toBeTruthy()
  expect(stubA.requests).toHaveLength(1)
  expect(onRefreshA).toHaveBeenCalledTimes(1)

  // Server now has unsettled cancel_unconfirmed; user explicitly clicks again (new key).
  stubA.delegations.get('dlg_1')!.hasCancelUnconfirmed = true
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('当前状态不允许此范围的取消。')).toBeTruthy()
  expect(stubA.requests).toHaveLength(2)
  expect(stubA.requests[1]!.idempotencyKey).not.toBe(stubA.requests[0]!.idempotencyKey)
  expect(onRefreshA).toHaveBeenCalledTimes(2)

  // Part B: child scope after cancel_unconfirmed -> explicit new key gets D5 200 confirmed (reduced), no auto-retry, no 409 assumption.
  cleanup()
  const stubB = createCancelTransportStub({
    dlg_1: {
      hasCancelUnconfirmed: true,
      d5ChildTreeOutcome: {
        httpStatus: 200,
        status: 'confirmed',
        targets: [{ delegation_id: 'dlg_1', outcome: 'cancelled' }],
      },
    },
  })
  vi.stubGlobal('fetch', stubB.fetchMock)
  render(<DelegationCancel {...makeProps({ isRoot: false })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('已确认')).toBeTruthy()
  expect(stubB.requests).toHaveLength(1)
  expect(stubB.requests[0]!.scope).toBe('child')

  // Part C: tree scope after cancel_unconfirmed -> explicit new key gets D5 202 unconfirmed multi-target, no auto-retry.
  cleanup()
  const stubC = createCancelTransportStub({
    dlg_1: {
      hasCancelUnconfirmed: true,
      d5ChildTreeOutcome: {
        httpStatus: 202,
        status: 'unconfirmed',
        targets: [
          { delegation_id: 'dlg_1', outcome: 'unconfirmed', error_code: 'cancel_unconfirmed' },
          { delegation_id: 'dlg_2', outcome: 'epoch_fenced' },
        ],
      },
    },
  })
  vi.stubGlobal('fetch', stubC.fetchMock)
  render(<DelegationCancel {...makeProps({ isRoot: true })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消结果未确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('取消仍未得到确认')).toBeTruthy()
  expect(screen.getByText('已封口：控制权代次已变化')).toBeTruthy()
  expect(stubC.requests).toHaveLength(1)
  expect(stubC.requests[0]!.scope).toBe('tree')
})

test('200 confirmed/failed 和 idempotent_replay 只产生 operation result，projection 非终态可新 key', async () => {
  // 1) 200 failed
  const stub = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 200,
        status: 'failed',
        targets: [{ delegation_id: 'dlg_1', outcome: 'failed', error_code: 'environment_offline' }],
      },
    },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const view = render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作失败，委派状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境离线')).toBeTruthy()
  expect(screen.queryByText('会话已结束，不能继续操作。')).toBeNull()

  // Normal projection refresh with new node object reference (still running) preserves operation result & allows new key.
  view.rerender(<DelegationCancel {...makeProps({ node: makeNode({ state: 'running' }) })} />)
  expect(screen.getByText('can_1')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境离线')).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // 2) 200 confirmed + idempotent_replay preserves non-terminal projection and allows explicit new key.
  stub.delegations.get('dlg_1')!.nextOperation = {
    httpStatus: 200,
    status: 'confirmed',
    targets: [{ delegation_id: 'dlg_1', outcome: 'cancelled' }],
  }
  const uuidSpy = vi.spyOn(crypto, 'randomUUID').mockReturnValue('00000000-0000-4000-8000-000000000099')
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('can_2')).toBeTruthy()

  // Same key replay returns idempotent_replay=true with same cancel_id, still non-terminal while projection is running.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('已复用原取消操作，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('can_2')).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)

  // Explicit new key works after non-terminal projection.
  uuidSpy.mockReturnValue('00000000-0000-4000-8000-000000000100')
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(stub.requests).toHaveLength(4))
  expect(stub.requests[3]!.idempotencyKey).toBe('00000000-0000-4000-8000-000000000100')
})

test('初始 GET、取消 GET、重开树 GET 的 terminal 以最新 projection 为准', async () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)
  const onRefresh = vi.fn()

  // 1) Initial non-terminal projection -> POST 200 confirmed does NOT fabricate terminal.
  const view = render(<DelegationCancel {...makeProps({ onRefresh })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  expect(screen.getByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.queryByText('会话已结束，不能继续操作。')).toBeNull()
  expect(screen.getByRole('button', { name: /取消控制/ })).toBeTruthy()

  // 2) Only when latest projection arrives with terminal state does UI hide controls.
  for (const terminalState of ['cancelled', 'succeeded', 'failed', 'incomplete']) {
    view.rerender(<DelegationCancel {...makeProps({ node: makeNode({ state: terminalState }), onRefresh })} />)
    expect(screen.getByText('会话已结束，不能继续操作。')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
  }

  // 3) Reopen / initial mount with terminal projection directly shows terminal and hides controls.
  cleanup()
  render(<DelegationCancel {...makeProps({ node: makeNode({ state: 'cancelled' }) })} />)
  expect(screen.getByText('会话已结束，不能继续操作。')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
})

test('409 already_terminal 显示真实终态并隐藏入口', async () => {
  const stub = createCancelTransportStub({
    dlg_1: { state: 'succeeded' },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const refreshGate = deferred<void>()
  const onRefresh = vi.fn(() => refreshGate.promise)

  const view = render(<DelegationCancel {...makeProps({ onRefresh })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  // Before authoritative GET returns terminal, POST alone does NOT fake terminal; button is busy/disabled awaiting projection.
  expect(screen.getByText('委派已结束，请以最新调用树为准。')).toBeTruthy()
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  // Authoritative GET completes and delivers real terminal projection ('succeeded').
  view.rerender(<DelegationCancel {...makeProps({ node: makeNode({ state: 'succeeded' }), onRefresh })} />)
  await act(async () => {
    refreshGate.resolve()
    await refreshGate.promise
  })
  expect(screen.getByText('会话已结束，不能继续操作。')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
})

test('409 generation_mismatch、binding_mismatch、execution_account_mismatch、environment_revoked、request_key_conflict 固定文案', async () => {
  const conflictCodes: Array<'generation_mismatch' | 'binding_mismatch' | 'execution_account_mismatch' | 'environment_revoked'> = [
    'generation_mismatch',
    'binding_mismatch',
    'execution_account_mismatch',
    'environment_revoked',
  ]
  for (const code of conflictCodes) {
    cleanup()
    const stub = createCancelTransportStub({ dlg_1: { conflictError: code } })
    vi.stubGlobal('fetch', stub.fetchMock)
    const onRefresh = vi.fn()
    const onConflict = vi.fn()
    render(<DelegationCancel {...makeProps({ onRefresh, onControllerConflict: onConflict })} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    expect(await screen.findByText('控制权或目标绑定已变化，请以最新调用树为准。')).toBeTruthy()
    expect(screen.queryByText(code)).toBeNull()
    expect(onRefresh).toHaveBeenCalledTimes(1)
    expect(onConflict).not.toHaveBeenCalled()
  }

  cleanup()
  const rkStub = createCancelTransportStub({ dlg_1: { conflictError: 'request_key_conflict' } })
  vi.stubGlobal('fetch', rkStub.fetchMock)
  const onRefresh = vi.fn()
  const onConflict = vi.fn()
  render(<DelegationCancel {...makeProps({ onRefresh, onControllerConflict: onConflict })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('该操作标识已用于其他取消操作，请重新发起。')).toBeTruthy()
  expect(screen.queryByText('request_key_conflict')).toBeNull()
  expect(onRefresh).toHaveBeenCalledTimes(1)
  expect(onConflict).not.toHaveBeenCalled()
})

test('同 key 同 scope replay 为 200 confirmed 并复用 cancel_id，改 scope 为 409 idempotency_conflict', async () => {
  const stub = createCancelTransportStub()
  vi.stubGlobal('fetch', stub.fetchMock)
  const uuidSpy = vi
    .spyOn(crypto, 'randomUUID')
    .mockReturnValueOnce('00000000-0000-4000-8000-000000000001')
    .mockReturnValueOnce('00000000-0000-4000-8000-000000000001')
    .mockReturnValueOnce('00000000-0000-4000-8000-000000000001')
    .mockReturnValueOnce('00000000-0000-4000-8000-000000000002')

  render(<DelegationCancel {...makeProps()} />)

  // 1) Initial tree cancel with key ...0001 -> creates can_1.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('can_1')).toBeTruthy()

  // 2) Same key ...0001 + same scope tree -> transport stub returns 200 replay reusing can_1.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('已复用原取消操作，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('can_1')).toBeTruthy()

  // 3) Same key ...0001 + changed scope current_turn -> transport stub detects conflict and returns 409 idempotency_conflict.
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('该操作标识已用于其他取消操作，请重新发起。')).toBeTruthy()

  // 4) New key ...0002 + current_turn -> succeeds with new cancel_id can_2.
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(screen.getByText('can_2')).toBeTruthy()

  expect(stub.requests).toHaveLength(4)
  expect(stub.requests[0]!.idempotencyKey).toBe('00000000-0000-4000-8000-000000000001')
  expect(stub.requests[0]!.scope).toBe('tree')
  expect(stub.requests[1]!.idempotencyKey).toBe('00000000-0000-4000-8000-000000000001')
  expect(stub.requests[1]!.scope).toBe('tree')
  expect(stub.requests[2]!.idempotencyKey).toBe('00000000-0000-4000-8000-000000000001')
  expect(stub.requests[2]!.scope).toBe('current_turn')
  expect(stub.requests[3]!.idempotencyKey).toBe('00000000-0000-4000-8000-000000000002')
  expect(stub.requests[3]!.scope).toBe('current_turn')
  uuidSpy.mockRestore()
})

test('current_turn 混合未决仅依赖 409 invalid_state_transition 的安全失败', async () => {
  const stub = createCancelTransportStub({
    dlg_1: { hasCancelUnconfirmed: true },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const refreshGate = deferred<void>()
  const onRefresh = vi.fn(() => refreshGate.promise)

  render(<DelegationCancel {...makeProps({ unsettledScopes: { current_turn: false, child: false, tree: false }, onRefresh })} />)
  fireEvent.click(screen.getByRole('radio', { name: '当前轮次' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))

  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  expect(stub.requests).toHaveLength(1)
  expect(stub.requests[0]!.scope).toBe('current_turn')
  // Button stays disabled while observation GET is in flight.
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  await act(async () => {
    refreshGate.resolve()
    await refreshGate.promise
  })

  expect(screen.getByText('当前状态不允许此范围的取消。')).toBeTruthy()
  expect(onRefresh).toHaveBeenCalledTimes(1)
  expect(stub.requests).toHaveLength(1)
  // After async refresh resolves without parent rerender, button properly re-enables!
  expect((screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false)
})

test('target error 白名单映射、未知合法 Daemon Rejected code 和 invalid_state_transition/not_found 使用通用 fallback 且不渲染原文', async () => {
  const stub = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'unconfirmed',
        targets: [
          { delegation_id: 't_cancel_unconfirmed', outcome: 'unconfirmed', error_code: 'cancel_unconfirmed' },
          { delegation_id: 't_uncertain', outcome: 'unconfirmed', error_code: 'delegation_uncertain' },
          { delegation_id: 't_offline', outcome: 'failed', error_code: 'environment_offline' },
          { delegation_id: 't_revoked', outcome: 'failed', error_code: 'environment_revoked' },
          { delegation_id: 't_fenced', outcome: 'epoch_fenced', error_code: 'epoch_fenced' },
          { delegation_id: 't_terminal', outcome: 'already_terminal', error_code: 'already_terminal' },
          { delegation_id: 't_gen', outcome: 'failed', error_code: 'generation_mismatch' },
          { delegation_id: 't_unavail', outcome: 'failed', error_code: 'target_unavailable' },
          { delegation_id: 't_binding', outcome: 'failed', error_code: 'binding_mismatch' },
          { delegation_id: 't_query', outcome: 'failed', error_code: 'query_failed' },
          { delegation_id: 't_invalid_state', outcome: 'failed', error_code: 'invalid_state_transition' },
          { delegation_id: 't_not_found', outcome: 'unconfirmed', error_code: 'not_found' },
          { delegation_id: 't_unknown_daemon', outcome: 'unconfirmed', error_code: 'daemon_private_rejected_code' },
        ],
      },
    },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))

  expect(await screen.findByText('取消仍未得到确认')).toBeTruthy()
  expect(screen.getByText('结果未确认，委派状态不确定')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境离线')).toBeTruthy()
  expect(screen.getByText('已封口：目标运行环境已撤销')).toBeTruthy()
  expect(screen.getByText('已封口：控制权代次已变化')).toBeTruthy()
  expect(screen.getByText('已封口：目标已处于终态')).toBeTruthy()
  expect(screen.getByText('已封口：连接代次已变化')).toBeTruthy()
  expect(screen.getByText('已封口：目标当前不可用')).toBeTruthy()
  expect(screen.getAllByText('目标未能完成取消，请以最新树状态为准')).toHaveLength(5)

  for (const raw of [
    'daemon_private_rejected_code',
    'environment_offline',
    'environment_revoked',
    'epoch_fenced',
    'already_terminal',
    'generation_mismatch',
    'target_unavailable',
    'binding_mismatch',
    'query_failed',
    'invalid_state_transition',
    'not_found',
  ]) {
    expect(screen.queryByText(raw)).toBeNull()
  }
})

test('400、401、403、404、413、422、429、500、网络异常按表决定 GET', async () => {
  const cases: Array<{
    status: number
    code?: string
    expectedText: string
    expectRefresh: number
    expectSessionExpired?: boolean
  }> = [
    { status: 400, code: 'invalid_query', expectedText: '取消请求无效，请以最新调用树为准。', expectRefresh: 0 },
    { status: 400, code: 'invalid_request', expectedText: '取消请求无效，请以最新调用树为准。', expectRefresh: 0 },
    { status: 400, code: 'invalid_idempotency_key', expectedText: '取消请求无效，请以最新调用树为准。', expectRefresh: 0 },
    { status: 400, code: 'invalid_delegation', expectedText: '取消请求无效，请以最新调用树为准。', expectRefresh: 0 },
    { status: 401, code: 'session_expired', expectedText: '登录已失效，请重新登录。', expectRefresh: 0, expectSessionExpired: true },
    { status: 403, code: 'invalid_csrf', expectedText: '请求校验失败，请刷新页面后重试。', expectRefresh: 0 },
    { status: 403, code: 'cross_origin', expectedText: '请求校验失败，请刷新页面后重试。', expectRefresh: 0 },
    { status: 403, code: 'forbidden', expectedText: '无权取消当前委派。', expectRefresh: 0 },
    { status: 404, code: 'not_found', expectedText: '委派不存在或不可见，请以最新调用树为准。', expectRefresh: 1 },
    { status: 413, code: 'frame_too_large', expectedText: '取消请求过大，未提交。', expectRefresh: 0 },
    { status: 422, code: 'capability_unsupported', expectedText: '当前能力不支持取消。', expectRefresh: 0 },
    { status: 429, code: 'too_many_attempts', expectedText: '取消请求过于频繁，请稍后重试。', expectRefresh: 0 },
    { status: 429, code: 'limit_exceeded', expectedText: '取消操作受到服务端限制，请稍后手动刷新核对。', expectRefresh: 0 },
    { status: 500, expectedText: '服务器暂时无法确认取消，请手动刷新核对。', expectRefresh: 0 },
  ]

  for (const item of cases) {
    cleanup()
    const stub = createCancelTransportStub()
    stub.setForcedError({ status: item.status, body: item.code ? { error: item.code } : {} })
    vi.stubGlobal('fetch', stub.fetchMock)
    const onRefresh = vi.fn()
    const onSessionExpired = vi.fn()
    const onConflict = vi.fn()
    render(<DelegationCancel {...makeProps({ onRefresh, onSessionExpired, onControllerConflict: onConflict })} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    expect(await screen.findByText(item.expectedText), `${item.status}:${item.code}`).toBeTruthy()
    expect(screen.getByRole('alert'), `${item.status}:${item.code}`).toBeTruthy()
    expect(onRefresh, `${item.status}:${item.code}`).toHaveBeenCalledTimes(item.expectRefresh)
    expect(onSessionExpired, `${item.status}:${item.code}`).toHaveBeenCalledTimes(item.expectSessionExpired ? 1 : 0)
    expect(onConflict, `${item.status}:${item.code}`).not.toHaveBeenCalled()
    if (item.status === 404) {
      expect(screen.queryByRole('button', { name: /取消控制/ })).toBeNull()
    }
  }

  // Network failure: no GET, safe message.
  cleanup()
  const onRefresh = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('network down') }))
  render(<DelegationCancel {...makeProps({ onRefresh })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('无法连接服务器，取消未得到确认，请手动刷新核对。')).toBeTruthy()
  expect(onRefresh).not.toHaveBeenCalled()
})

test('busy、双击、Abort、卸载、切换节点和迟到响应不会重复 POST或污染新节点', async () => {
  // 1) Double-click + busy + fieldset disabled + real unmount abort + late response ignored.
  const firstPending = deferred<Response>()
  let capturedSignal: AbortSignal | undefined
  const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
    capturedSignal = init?.signal ?? undefined
    return firstPending.promise
  })
  vi.stubGlobal('fetch', fetchMock)
  const view1 = render(<DelegationCancel {...makeProps()} />)
  const button1 = screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement
  fireEvent.click(button1)
  fireEvent.click(button1)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(button1.disabled).toBe(true)
  expect(button1.getAttribute('aria-busy')).toBe('true')
  expect((screen.getByRole('group', { name: '取消范围' }) as HTMLFieldSetElement).disabled).toBe(true)

  // Real unmount aborts in-flight fetch.
  view1.unmount()
  expect(capturedSignal?.aborted).toBe(true)
  firstPending.resolve(jsonResponse(200, { cancel_id: 'can_unmounted', status: 'confirmed', targets: [] }))
  await Promise.resolve()

  // 2) Node switch aborts in-flight fetch and late response cannot pollute new node.
  const secondPending = deferred<Response>()
  let signal2: AbortSignal | undefined
  const fetchMock2 = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
    signal2 = init?.signal ?? undefined
    return secondPending.promise
  })
  vi.stubGlobal('fetch', fetchMock2)
  const view2 = render(<DelegationCancel {...makeProps()} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  view2.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_new', child_session_id: 'child_new' }),
        childSnapshot: makeSnapshot({ childSessionId: 'child_new' }),
      })}
    />,
  )
  expect(signal2?.aborted).toBe(true)
  await act(async () => {
    secondPending.resolve(jsonResponse(200, { cancel_id: 'can_old', status: 'confirmed', targets: [{ delegation_id: 'dlg_1', outcome: 'cancelled' }] }))
    await secondPending.promise
  })
  expect(screen.queryByText('can_old')).toBeNull()

  // 3) Switching node during awaiting_projection discards late refresh completion & BC post.
  cleanup()
  const bcPost = vi.fn()
  class FakeBC { postMessage = bcPost; close = vi.fn() }
  vi.stubGlobal('BroadcastChannel', FakeBC)
  const refreshPending = deferred<void>()
  const stub3 = createCancelTransportStub()
  vi.stubGlobal('fetch', stub3.fetchMock)
  const view3 = render(<DelegationCancel {...makeProps({ onRefresh: vi.fn(() => refreshPending.promise) })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(screen.getByText('can_1')).toBeTruthy())
  // Switch to another delegation before refresh resolves -> clears result & cancels awaiting_projection.
  view3.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_other', child_session_id: 'child_other' }),
        childSnapshot: makeSnapshot({ childSessionId: 'child_other' }),
      })}
    />,
  )
  expect(screen.queryByText('can_1')).toBeNull()
  await act(async () => {
    refreshPending.resolve()
    await refreshPending.promise
  })
  expect(bcPost).not.toHaveBeenCalled()
  expect(screen.queryByText('can_1')).toBeNull()

  // 4) Connection change aborts in-flight fetch and discards late response.
  cleanup()
  const fourthPending = deferred<Response>()
  let signal4: AbortSignal | undefined
  vi.stubGlobal('fetch', vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
    signal4 = init?.signal ?? undefined
    return fourthPending.promise
  }))
  const view4 = render(<DelegationCancel {...makeProps({ connection: 'connected' })} />)
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  view4.rerender(<DelegationCancel {...makeProps({ connection: 'reconnecting' })} />)
  expect(signal4?.aborted).toBe(true)
  await act(async () => {
    fourthPending.resolve(jsonResponse(200, { cancel_id: 'can_conn_old', status: 'confirmed', targets: [] }))
    await fourthPending.promise
  })
  expect(screen.queryByText('can_conn_old')).toBeNull()

  // 5) StrictMode double-mount remains functional and submits cleanly.
  cleanup()
  const strictStub = createCancelTransportStub()
  vi.stubGlobal('fetch', strictStub.fetchMock)
  render(
    <StrictMode>
      <DelegationCancel {...makeProps()} />
    </StrictMode>,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('取消操作已确认，状态仍以权威树为准。')).toBeTruthy()
  expect(strictStub.requests).toHaveLength(1)
})

test('focus、visibility、reconnect、初始挂载、重开树和 BC 共用一次 refresh generation', async () => {
  const channel = { postMessage: vi.fn(), close: vi.fn() }
  class FakeBroadcastChannel {
    postMessage = channel.postMessage
    close = channel.close
  }
  vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
  const stub = createCancelTransportStub({
    dlg_1: {
      nextOperation: {
        httpStatus: 202,
        status: 'accepted',
        targets: [{ delegation_id: 'dlg_1', outcome: 'pending' }],
      },
    },
  })
  vi.stubGlobal('fetch', stub.fetchMock)

  const refreshGate = deferred<void>()
  const onRefresh = vi.fn(() => refreshGate.promise)
  render(<DelegationCancel {...makeProps({ onRefresh, broadcastSource: 'tab-a' })} />)

  const button = screen.getByRole('button', { name: /取消控制/ }) as HTMLButtonElement
  expect(button.getAttribute('aria-describedby')).toBe('cancel-status-dlg_1')
  fireEvent.click(button)
  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  // During awaiting_projection: busy, cannot double-submit, BC not yet emitted before refresh completes.
  expect(button.disabled).toBe(true)
  expect(channel.postMessage).not.toHaveBeenCalled()

  await act(async () => {
    refreshGate.resolve()
    await refreshGate.promise
  })

  expect(button.disabled).toBe(false)
  expect(channel.postMessage).toHaveBeenCalledTimes(1)
  const posted = channel.postMessage.mock.calls[0]?.[0] as Record<string, unknown>
  expect(posted).toEqual({
    delegation_id: 'dlg_1',
    scope: 'tree',
    source: 'tab-a',
    refresh: true,
  })
  // Never leaks CSRF token, epoch, key, or task text over BroadcastChannel.
  expect(JSON.stringify(posted)).not.toContain('csrf-token')
  expect(posted.controller_epoch).toBeUndefined()
  expect(posted.idempotency_key).toBeUndefined()
  expect(channel.close).toHaveBeenCalledTimes(1)
})

test('2xx 畸形响应、HTTP 与 operation status 错配以及非法 target outcome 均 fail-closed', async () => {
  const malformedCases: Array<[string, Response]> = [
    ['non-json', new Response('not-json', { status: 200 })],
    ['array-body', jsonResponse(200, [])],
    ['null-body', jsonResponse(200, null)],
    ['missing-status', jsonResponse(202, { targets: [] })],
    ['unknown-status', jsonResponse(200, { status: 'invented', targets: [] })],
    ['200-accepted-mismatch', jsonResponse(200, { status: 'accepted', targets: [] })],
    ['200-partial-mismatch', jsonResponse(200, { status: 'partially_confirmed', targets: [] })],
    ['202-confirmed-mismatch', jsonResponse(202, { status: 'confirmed', targets: [] })],
    ['202-failed-mismatch', jsonResponse(202, { status: 'failed', targets: [] })],
    ['non-array-targets', jsonResponse(200, { status: 'confirmed', targets: 'bad' })],
    ['array-target-item', jsonResponse(200, { status: 'confirmed', targets: [[]] })],
    ['empty-delegation-id', jsonResponse(200, { status: 'confirmed', targets: [{ delegation_id: '', outcome: 'cancelled' }] })],
    ['non-schema-outcome-confirmed', jsonResponse(200, { status: 'confirmed', targets: [{ delegation_id: 'dlg_1', outcome: 'confirmed' }] })],
    ['non-schema-outcome-uncertain-code', jsonResponse(202, { status: 'unconfirmed', targets: [{ delegation_id: 'dlg_1', outcome: 'delegation_uncertain' }] })],
    ['invented-outcome', jsonResponse(202, { status: 'accepted', targets: [{ delegation_id: 'dlg_1', outcome: 'unknown_outcome' }] })],
  ]

  for (const [label, res] of malformedCases) {
    cleanup()
    const onRefresh = vi.fn()
    vi.stubGlobal('fetch', vi.fn(async () => res))
    render(<DelegationCancel {...makeProps({ onRefresh })} />)
    fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
    expect(await screen.findByText('取消响应无效，请以最新树状态为准。'), label).toBeTruthy()
    expect(screen.queryByText(/取消操作已确认|取消已接受/), label).toBeNull()
    expect(onRefresh, label).not.toHaveBeenCalled()
  }
})

test('transport stub 严格区分同 epoch replay、scope/key 冲突、旧 epoch stale、already_terminal、generation_mismatch 与 request_key_conflict', async () => {
  // Verify the stateful transport stub itself enforces all 6 contract states without fabricating terminal from POST.
  const stub = createCancelTransportStub({
    dlg_replay: { state: 'running', controllerEpoch: 5 },
    dlg_stale: { state: 'running', controllerEpoch: 9 },
    dlg_done: { state: 'succeeded', controllerEpoch: 5 },
    dlg_gen: { state: 'running', controllerEpoch: 5, conflictError: 'generation_mismatch' },
    dlg_rk: { state: 'running', controllerEpoch: 5, conflictError: 'request_key_conflict' },
  })
  vi.stubGlobal('fetch', stub.fetchMock)
  const uuidSpy = vi
    .spyOn(crypto, 'randomUUID')
    .mockReturnValueOnce('00000000-0000-4000-8000-0000000000a1')
    .mockReturnValueOnce('00000000-0000-4000-8000-0000000000a1')
    .mockReturnValueOnce('00000000-0000-4000-8000-0000000000a1')

  // 1) Replay + scope conflict under current epoch 5 (and stub state remains 'running', never faked terminal).
  const view = render(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_replay', root_delegation_id: 'dlg_replay', controller_epoch: 5 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 5 }),
      })}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('can_1')).toBeTruthy()
  expect(stub.delegations.get('dlg_replay')!.state).toBe('running')
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('已复用原取消操作，状态仍以权威树为准。')).toBeTruthy()
  fireEvent.click(screen.getByRole('radio', { name: '单个子会话' }))
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('该操作标识已用于其他取消操作，请重新发起。')).toBeTruthy()
  uuidSpy.mockRestore()

  // 2) Old epoch stale (UI epoch 5 vs Server epoch 9).
  const onConflict = vi.fn(async () => {})
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_stale', root_delegation_id: 'dlg_stale', controller_epoch: 5 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 5 }),
        onControllerConflict: onConflict,
      })}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onConflict).toHaveBeenCalledTimes(1))
  expect(onConflict).toHaveBeenCalledWith({
    reason: 'stale_controller_epoch',
    child_session_id: 'child_1',
    invalidateChildSessionIds: ['child_1'],
  })

  // 3) already_terminal.
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_done', root_delegation_id: 'dlg_done', controller_epoch: 5 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 5 }),
      })}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('委派已结束，请以最新调用树为准。')).toBeTruthy()

  // 4) generation_mismatch.
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_gen', root_delegation_id: 'dlg_gen', controller_epoch: 5 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 5 }),
      })}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('控制权或目标绑定已变化，请以最新调用树为准。')).toBeTruthy()

  // 5) request_key_conflict.
  view.rerender(
    <DelegationCancel
      {...makeProps({
        node: makeNode({ delegation_id: 'dlg_rk', root_delegation_id: 'dlg_rk', controller_epoch: 5 }),
        childSnapshot: makeSnapshot({ controllerEpoch: 5 }),
      })}
    />,
  )
  fireEvent.click(screen.getByRole('button', { name: /取消控制/ }))
  expect(await screen.findByText('该操作标识已用于其他取消操作，请重新发起。')).toBeTruthy()
})
