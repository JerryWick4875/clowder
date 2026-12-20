import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { Chat, type ChatEventMessage } from '../src/Chat'
import type { ChatTarget, TargetEnvironment } from '../src/TargetSelection'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  delete document.documentElement.dataset.theme
  delete document.documentElement.dataset.palette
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

const environments: TargetEnvironment[] = [
  {
    id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'online',
    connection_generation: 7,
  },
]

const target: ChatTarget = {
  environmentId: 'env_laptop_alice',
  deviceName: 'laptop',
  systemAccount: 'alice',
  instanceId: 'opencode-work',
  toolLabel: 'OpenCode',
  directory: '/work/project',
  canonicalDirectory: '/work/project',
  connectionGeneration: 7,
  model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
}

function makeSession(id: string, first: string) {
  return {
    id,
    environment_id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/project',
    canonical_directory: '/work/project',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    created_at: 1,
    updated_at: 10,
    first_message: first,
  }
}

function makeRequest(id: string, sessionId: string, text: string, state = 'accepted', error: string | null = null) {
  return {
    request_id: id,
    session_id: sessionId,
    text,
    state,
    error,
    created_at: 1,
    updated_at: 10,
  }
}

function permissionEvent(permissionId: string) {
  return {
    kind: 'permission',
    permission_id: permissionId,
    action: 'write',
    resources: [
      {
        raw: 'notes.txt',
        resolved: '/work/project/notes.txt',
        outside_workspace: false,
      },
    ],
    message: '写入 notes.txt',
    source_tool: 'call_1',
    working_directory: '/work/project',
    options: ['once', 'reject'],
  }
}

function permissionInteraction(permissionId: string, requestId: string, state = 'pending') {
  return {
    interaction_id: `permission:${permissionId}`,
    request_id: requestId,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'permission',
    item_id: permissionId,
    state,
    spec: permissionEvent(permissionId),
    decision: null,
    answer_summary: null,
    outcome: state === 'expired' ? 'expired' : null,
    created_at: 10,
    updated_at: 10,
  }
}

function makeDetail(
  session: ReturnType<typeof makeSession>,
  requests: ReturnType<typeof makeRequest>[],
  events: { request_id: string; seq: number; event: unknown; created_at?: number }[],
  options: {
    interactions?: ReturnType<typeof permissionInteraction>[]
    supportsInterrupt?: boolean
    interruptCapability?: 'supported' | 'unsupported' | 'unknown'
    stopPending?: boolean
    activeRequestId?: string | null
    capabilities?: string[] | null
  } = {},
) {
  const interactions = options.interactions ?? []
  return {
    session,
    requests,
    events,
    interactions,
    latest_seq: events.reduce((max, event) => Math.max(max, event.seq), 0),
    pending_interaction_count: interactions.filter((item) =>
      ['pending', 'claimed', 'uncertain'].includes(item.state),
    ).length,
    target_capabilities:
      options.capabilities === null
        ? null
        : {
            interactions: options.capabilities ?? ['permission', 'question'],
            ...(options.supportsInterrupt === undefined
              ? {}
              : { supports_interrupt: options.supportsInterrupt }),
            ...(options.interruptCapability === undefined
              ? {}
              : { interrupt_capability: options.interruptCapability }),
          },
    active_request_id: options.activeRequestId ?? null,
    stop_pending: options.stopPending ?? false,
  }
}

function chatEvent(
  nonce: number,
  sessionId: string,
  requestId: string,
  seq: number,
  event: unknown,
): ChatEventMessage {
  return {
    nonce,
    data: {
      type: 'chat_event',
      session_id: sessionId,
      request_id: requestId,
      seq,
      event,
    },
  }
}

const baseProps = {
  environments,
  csrfToken: 'csrf-token-123',
  connection: 'connected' as const,
  target,
  chatEvents: [] as ChatEventMessage[],
  chatResync: 0,
  onSessionExpired: vi.fn(),
}

function statusState(element: HTMLElement): string | null {
  return element.closest('[data-state]')?.getAttribute('data-state') ?? null
}

test('web_chat_renders_five_states_capability_gated_stop_button_and_quota_exhausted_failure', async () => {
  const runningSession = makeSession('clw_ses_running', '运行会话')
  const waitingSession = makeSession('clw_ses_waiting', '等待会话')
  const succeededSession = makeSession('clw_ses_succeeded', '成功会话')
  const failedSession = makeSession('clw_ses_failed', '限流失败会话')
  const quotaSession = makeSession('clw_ses_quota', '额度失败会话')
  const interruptedSession = makeSession('clw_ses_interrupted', '中断会话')
  const unsupportedSession = makeSession('clw_ses_unsupported', '不支持停止会话')

  const runningRequest = makeRequest('req_running_state_001', runningSession.id, '运行中的任务')
  const waitingRequest = makeRequest('req_waiting_state_001', waitingSession.id, '等待审批的任务')
  const succeededRequest = makeRequest('req_succeeded_state_01', succeededSession.id, '完成的任务')
  const failedRequest = makeRequest('req_failed_state_0001', failedSession.id, '限流的任务')
  const quotaRequest = makeRequest('req_quota_state_00001', quotaSession.id, '额度耗尽的任务')
  const interruptedRequest = makeRequest('req_interrupt_state_01', interruptedSession.id, '中断的任务')
  const unsupportedRequest = makeRequest('req_unsupported_state1', unsupportedSession.id, '不支持停止的任务')

  const details: Record<string, unknown> = {
    [runningSession.id]: makeDetail(
      runningSession,
      [runningRequest],
      [
        {
          request_id: runningRequest.request_id,
          seq: 1,
          event: { kind: 'status', status: 'running' },
        },
      ],
      { supportsInterrupt: true, activeRequestId: runningRequest.request_id },
    ),
    [waitingSession.id]: makeDetail(
      waitingSession,
      [waitingRequest],
      [
        {
          request_id: waitingRequest.request_id,
          seq: 1,
          event: permissionEvent('per_waiting'),
        },
      ],
      {
        supportsInterrupt: true,
        activeRequestId: waitingRequest.request_id,
        interactions: [permissionInteraction('per_waiting', waitingRequest.request_id)],
      },
    ),
    [succeededSession.id]: makeDetail(
      succeededSession,
      [succeededRequest],
      [
        {
          request_id: succeededRequest.request_id,
          seq: 1,
          event: { kind: 'terminal', status: 'succeeded', error: null },
        },
      ],
      { supportsInterrupt: true },
    ),
    [failedSession.id]: makeDetail(
      failedSession,
      [failedRequest],
      [
        {
          request_id: failedRequest.request_id,
          seq: 1,
          event: { kind: 'terminal', status: 'failed', error: 'rate_limited' },
        },
      ],
      { supportsInterrupt: false },
    ),
    [quotaSession.id]: makeDetail(
      quotaSession,
      [quotaRequest],
      [
        {
          request_id: quotaRequest.request_id,
          seq: 1,
          event: { kind: 'terminal', status: 'failed', error: 'quota_exhausted' },
        },
      ],
      { supportsInterrupt: false },
    ),
    [interruptedSession.id]: makeDetail(
      interruptedSession,
      [interruptedRequest],
      [
        {
          request_id: interruptedRequest.request_id,
          seq: 1,
          event: { kind: 'terminal', status: 'interrupted', error: 'user' },
        },
      ],
      { supportsInterrupt: true },
    ),
    [unsupportedSession.id]: makeDetail(
      unsupportedSession,
      [unsupportedRequest],
      [
        {
          request_id: unsupportedRequest.request_id,
          seq: 1,
          event: { kind: 'status', status: 'running' },
        },
      ],
      { supportsInterrupt: false, activeRequestId: unsupportedRequest.request_id },
    ),
  }
  const allSessions = [
    runningSession,
    waitingSession,
    succeededSession,
    failedSession,
    quotaSession,
    interruptedSession,
    unsupportedSession,
  ]
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: allSessions })
    }
    const match = url.match(/^\/api\/sessions\/([^/]+)$/)
    if (match && (!init?.method || init.method === 'GET')) {
      return json(200, details[decodeURIComponent(match[1]!)])
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /运行会话/ }))
  const runningText = await screen.findByText('运行中')
  expect(statusState(runningText)).toBe('running')
  const stopButton = screen.getByRole('button', { name: '停止' })
  expect(stopButton.hasAttribute('disabled')).toBe(false)
  expect(stopButton.getAttribute('aria-busy')).toBe('false')

  await user.click(screen.getByRole('button', { name: /等待会话/ }))
  const waitingText = await screen.findByText('等待处理')
  expect(statusState(waitingText)).toBe('waiting')
  expect(screen.getByRole('button', { name: '停止' })).toBeTruthy()
  expect(screen.getByText('写入 notes.txt')).toBeTruthy()
  expect(screen.getByRole('button', { name: '仅允许这一次' })).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /成功会话/ }))
  const succeededText = await screen.findByText('已完成')
  expect(statusState(succeededText)).toBe('succeeded')
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()

  await user.click(screen.getByRole('button', { name: /限流失败会话/ }))
  const failedText = await screen.findByText('执行失败（额度耗尽）')
  expect(statusState(failedText)).toBe('failed')
  expect(screen.getByText(/不会自动切换账号、模型或自动重试/)).toBeTruthy()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()
  expect(screen.queryByText(/已完成|已中断/)).toBeNull()

  await user.click(screen.getByRole('button', { name: /额度失败会话/ }))
  const quotaText = await screen.findByText('执行失败（额度耗尽）')
  expect(statusState(quotaText)).toBe('failed')
  expect(screen.getByText(/不会自动切换账号、模型或自动重试/)).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /中断会话/ }))
  const interruptedText = await screen.findByText('已中断（用户停止）')
  expect(statusState(interruptedText)).toBe('interrupted')
  expect(screen.queryByText(/已完成/)).toBeNull()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()

  await user.click(screen.getByRole('button', { name: /不支持停止会话/ }))
  const unsupportedText = await screen.findByText('运行中')
  expect(statusState(unsupportedText)).toBe('running')
  // Fail closed: missing or false interrupt capability never exposes a clickable stop button.
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()
})

test('web_chat_stop_pending_converges_on_interrupted_or_natural_completion_race', async () => {
  const sessionA = makeSession('clw_ses_stop_a', '停止确认会话')
  const sessionB = makeSession('clw_ses_stop_b', '自然完成竞态会话')
  const requestAId = 'req_stop_pending_a_01'
  const requestBId = 'req_stop_pending_b_01'
  const requestA = makeRequest(requestAId, sessionA.id, '停止后等待确认的任务')
  const requestB = makeRequest(requestBId, sessionB.id, '停止时自然完成的任务')

  let detailA: any = makeDetail(
    sessionA,
    [requestA],
    [{ request_id: requestAId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: true, activeRequestId: requestAId },
  )
  let detailB: any = makeDetail(
    sessionB,
    [requestB],
    [{ request_id: requestBId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: true, activeRequestId: requestBId },
  )
  const gateA = deferred<Response>()
  const gateB = deferred<Response>()
  const stopCalls: { url: string; method: string; csrf: string | null; body: unknown; credentials?: RequestCredentials }[] = []
  let stopACalls = 0
  let stopBCalls = 0
  let detailBReads = 0

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url === `/api/sessions/${sessionA.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detailA)
    }
    if (url === `/api/sessions/${sessionB.id}` && (!init?.method || init.method === 'GET')) {
      detailBReads += 1
      return json(200, detailB)
    }
    if (url === `/api/sessions/${sessionA.id}/stop` && init?.method === 'POST') {
      stopACalls += 1
      stopCalls.push({
        url,
        method: init.method,
        csrf: new Headers(init.headers).get('X-CSRF-Token'),
        body: JSON.parse(String(init.body)),
        credentials: init.credentials,
      })
      return gateA.promise.then((response) => {
        detailA = makeDetail(
          sessionA,
          [requestA],
          [
            { request_id: requestAId, seq: 1, event: { kind: 'status', status: 'running' } },
            { request_id: requestAId, seq: 2, event: { kind: 'stop_requested' } },
          ],
          { supportsInterrupt: true, activeRequestId: requestAId, stopPending: true },
        )
        return response
      })
    }
    if (url === `/api/sessions/${sessionB.id}/stop` && init?.method === 'POST') {
      stopBCalls += 1
      stopCalls.push({
        url,
        method: init.method,
        csrf: new Headers(init.headers).get('X-CSRF-Token'),
        body: JSON.parse(String(init.body)),
        credentials: init.credentials,
      })
      return gateB.promise.then((response) => {
        detailB = makeDetail(
          sessionB,
          [requestB],
          [
            { request_id: requestBId, seq: 1, event: { kind: 'status', status: 'running' } },
            { request_id: requestBId, seq: 2, event: { kind: 'stop_requested' } },
          ],
          { supportsInterrupt: true, activeRequestId: requestBId, stopPending: true },
        )
        return response
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /停止确认会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  const stopButtonA = screen.getByRole('button', { name: '停止' })
  stopButtonA.focus()
  expect(document.activeElement).toBe(stopButtonA)
  await user.click(stopButtonA)
  await waitFor(() => expect(stopACalls).toBe(1))
  const stopCall = stopCalls[0]!
  expect(stopCall.method).toBe('POST')
  expect(stopCall.credentials).toBe('same-origin')
  expect(stopCall.csrf).toBe('csrf-token-123')
  expect(stopCall.body).toEqual({ connection_generation: 7 })

  // Optimistic stopping state is explicit, busy and never claims interrupted.
  const busyButton = await screen.findByRole('button', { name: /正在停止/ })
  expect(busyButton.hasAttribute('disabled')).toBe(true)
  expect(busyButton.getAttribute('aria-busy')).toBe('true')
  expect(screen.getByText('正在停止，等待确认')).toBeTruthy()
  expect(screen.getByText(/确认前不会标记为已中断/)).toBeTruthy()
  expect(screen.queryByText(/^已中断/)).toBeNull()
  await user.click(busyButton)
  expect(stopACalls).toBe(1)

  gateA.resolve(json(202, { state: 'stop_requested', request_id: requestAId }))
  await waitFor(() => expect(fetchMock.mock.calls.length).toBeGreaterThanOrEqual(4))
  expect(screen.getByText('正在停止，等待确认')).toBeTruthy()
  expect(screen.queryByText(/^已中断/)).toBeNull()

  // Only the authoritative terminal(interrupted) event converges to interrupted.
  view.rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        chatEvent(1, sessionA.id, requestAId, 3, {
          kind: 'terminal',
          status: 'interrupted',
          error: 'user',
        }),
      ]}
    />,
  )
  expect(await screen.findByText('已中断（用户停止）')).toBeTruthy()
  await waitFor(() => expect(screen.queryByText('正在停止，等待确认')).toBeNull())
  expect(screen.queryByText(/正在停止/)).toBeNull()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()

  // Session isolation: switching sessions never leaks the previous stop state.
  await user.click(screen.getByRole('button', { name: /自然完成竞态会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.queryByText(/正在停止/)).toBeNull()
  await user.click(screen.getByRole('button', { name: '停止' }))
  await waitFor(() => expect(stopBCalls).toBe(1))
  expect(await screen.findByText('正在停止，等待确认')).toBeTruthy()
  expect(screen.queryByText(/^已中断/)).toBeNull()

  // Natural completion wins the race before the stop POST response arrives.
  view.rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        chatEvent(1, sessionA.id, requestAId, 3, {
          kind: 'terminal',
          status: 'interrupted',
          error: 'user',
        }),
        chatEvent(2, sessionB.id, requestBId, 3, {
          kind: 'terminal',
          status: 'succeeded',
          error: null,
        }),
      ]}
    />,
  )
  expect(await screen.findByText('已完成')).toBeTruthy()
  await waitFor(() => expect(screen.queryByText('正在停止，等待确认')).toBeNull())
  const readsBeforeLateResponse = detailBReads
  gateB.resolve(json(202, { state: 'stop_requested', request_id: requestBId }))
  await waitFor(() => expect(detailBReads).toBeGreaterThan(readsBeforeLateResponse))
  expect(screen.getByText('已完成')).toBeTruthy()
  expect(screen.queryByText(/正在停止/)).toBeNull()
  expect(screen.queryByText(/^已中断/)).toBeNull()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()
})

test('web_chat_stop_restores_pending_state_from_refresh_and_fails_closed_without_capability', async () => {
  const session = makeSession('clw_ses_refresh', '刷新停止态会话')
  const request = makeRequest('req_refresh_stop_001', session.id, '刷新后仍在停止确认')
  const detail = makeDetail(
    session,
    [request],
    [
      { request_id: request.request_id, seq: 1, event: { kind: 'status', status: 'running' } },
      { request_id: request.request_id, seq: 2, event: { kind: 'stop_requested' } },
    ],
    { supportsInterrupt: true, activeRequestId: request.request_id, stopPending: true },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /刷新停止态会话/ }))
  expect(await screen.findByText('正在停止，等待确认')).toBeTruthy()
  const button = screen.getByRole('button', { name: /正在停止/ })
  expect(button.hasAttribute('disabled')).toBe(true)
  expect(button.getAttribute('aria-busy')).toBe('true')
  expect(screen.queryByText(/^已中断/)).toBeNull()

  // Missing capability field (old Server/Daemon) defaults to false even when active.
  const oldDetail = makeDetail(
    session,
    [request],
    [{ request_id: request.request_id, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: false, activeRequestId: request.request_id },
  )
  fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, oldDetail)
    throw new Error('unexpected request ' + url)
  })
  cleanup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /刷新停止态会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()
})

test('web_chat_stop_server_error_and_offline_state_do_not_fake_interrupted', async () => {
  const session = makeSession('clw_ses_stop_error', '停止失败会话')
  const requestId = 'req_stop_error_00001'
  const request = makeRequest(requestId, session.id, '停止会失败的会话')
  let detail: any = makeDetail(
    session,
    [request],
    [{ request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: true, activeRequestId: requestId },
    )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    if (url === `/api/sessions/${session.id}/stop` && init?.method === 'POST') {
      return json(409, { error: 'no_active_turn', state: 'failed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /停止失败会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '停止' }))
  expect(
    await screen.findByText('当前没有可停止的运行，任务可能已经结束。'),
  ).toBeTruthy()
  expect(screen.queryByText(/正在停止/)).toBeNull()
  expect(screen.queryByText(/^已中断/)).toBeNull()
  const retryButton = screen.getByRole('button', { name: '停止' })
  expect(retryButton.hasAttribute('disabled')).toBe(false)

  // Offline environment: the control stays visible but disabled with a reason.
  const offlineEnvironments = environments.map((item) => ({
    ...item,
    status: 'offline' as const,
  }))
  cleanup()
  render(<Chat {...baseProps} environments={offlineEnvironments} />)
  await user.click(await screen.findByRole('button', { name: /停止失败会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  const disabledStop = screen.getByRole('button', { name: '停止' })
  expect(disabledStop.hasAttribute('disabled')).toBe(true)
  const disabledReason = screen.getByText(/暂时无法停止/)
  expect(disabledReason.id).toBeTruthy()
  expect(disabledStop.getAttribute('aria-describedby')).toBe(disabledReason.id)
})

test('web_chat_offline_detail_refresh_keeps_known_stop_capability_disabled', async () => {
  const session = makeSession('clw_ses_offline_refresh', '离线刷新能力会话')
  const requestId = 'req_offline_refresh_01'
  const request = makeRequest(requestId, session.id, '离线时刷新详情')
  const runningEvents = [
    { request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } },
  ]
  // The server reports supports_interrupt:false when no current generation is
  // available; while offline that is "unknown", not an explicit unsupported instance.
  let detail: unknown = makeDetail(session, [request], runningEvents, {
    supportsInterrupt: true,
    activeRequestId: requestId,
  })
  let detailReads = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url.startsWith(`/api/sessions/${session.id}/events`) && (!init?.method || init.method === 'GET')) {
      return json(200, {
        session_id: session.id,
        events: [],
        latest_seq: 1,
        last_seq: 1,
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      detailReads += 1
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /离线刷新能力会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(false)

  const offlineEnvironments = environments.map((item) => ({
    ...item,
    status: 'offline' as const,
    connection_generation: null,
  }))
  detail = makeDetail(
    session,
    [request],
    [
      ...runningEvents,
      {
        request_id: requestId,
        seq: 2,
        event: { kind: 'text', message_id: 'msg_offline_applied', text: '离线刷新响应已应用' },
      },
    ],
    { supportsInterrupt: false, activeRequestId: requestId },
  )
  view.rerender(<Chat {...baseProps} environments={offlineEnvironments} chatResync={1} />)
  // Wait for an observable change from the stage-2 detail response so the
  // disabled-button assertions cannot pass against stage-1 state.
  expect(await screen.findByText('离线刷新响应已应用')).toBeTruthy()
  expect(detailReads).toBe(2)
  const disabledStop = screen.getByRole('button', { name: '停止' })
  expect(disabledStop.hasAttribute('disabled')).toBe(true)
  const reason = screen.getByText('运行环境当前离线、已撤销或不可用，暂时无法停止。')
  expect(reason.id).toBeTruthy()
  expect(disabledStop.getAttribute('aria-describedby')).toBe(reason.id)

  // A later authoritative detail from an online current generation explicitly
  // reports unsupported, so the button must disappear rather than stay disabled.
  view.rerender(<Chat {...baseProps} chatResync={2} />)
  await waitFor(() => expect(detailReads).toBe(3))
  await waitFor(() => expect(screen.queryByRole('button', { name: '停止' })).toBeNull())
})

test('web_chat_new_generation_unknown_preserves_known_support_until_authoritative_result', async () => {
  const session = makeSession('clw_ses_unknown_generation', '新代次能力未知会话')
  const requestId = 'req_unknown_generation_1'
  const request = makeRequest(requestId, session.id, '重连后核对停止能力')
  const runningEvent = {
    request_id: requestId,
    seq: 1,
    event: { kind: 'status', status: 'running' },
  }
  function detailWith(
    supportsInterrupt: boolean,
    interruptCapability: 'supported' | 'unsupported' | 'unknown',
    marker?: { seq: number; text: string },
  ) {
    return makeDetail(
      session,
      [request],
      [
        runningEvent,
        ...(marker
          ? [
              {
                request_id: requestId,
                seq: marker.seq,
                event: {
                  kind: 'text',
                  message_id: `msg_unknown_generation_${marker.seq}`,
                  text: marker.text,
                },
              },
            ]
          : []),
      ],
      { supportsInterrupt, interruptCapability, activeRequestId: requestId },
    )
  }

  let detail = detailWith(true, 'supported')
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (
      url.startsWith(`/api/sessions/${session.id}/events`) &&
      (!init?.method || init.method === 'GET')
    ) {
      return json(200, {
        session_id: session.id,
        events: [],
        latest_seq: detail.latest_seq,
        last_seq: detail.latest_seq,
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /新代次能力未知会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(false)

  const reconnectedEnvironments = environments.map((item) => ({
    ...item,
    connection_generation: 8,
  }))
  detail = detailWith(false, 'unknown', { seq: 2, text: '新代次未知能力响应已应用' })
  view.rerender(
    <Chat {...baseProps} environments={reconnectedEnvironments} chatResync={1} />,
  )
  expect(await screen.findByText('新代次未知能力响应已应用')).toBeTruthy()
  const unknownStop = screen.getByRole('button', { name: '停止' })
  expect(unknownStop.hasAttribute('disabled')).toBe(true)
  const unknownReason = screen.getByText('当前连接尚未确认实例是否支持主动停止，暂时无法停止。')
  expect(unknownReason.id).toBeTruthy()
  expect(unknownStop.getAttribute('aria-describedby')).toBe(unknownReason.id)

  detail = detailWith(true, 'supported', { seq: 3, text: '新代次支持能力响应已应用' })
  view.rerender(
    <Chat {...baseProps} environments={reconnectedEnvironments} chatResync={2} />,
  )
  expect(await screen.findByText('新代次支持能力响应已应用')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(false)

  detail = detailWith(false, 'unknown', { seq: 4, text: '再次未知能力响应已应用' })
  view.rerender(
    <Chat {...baseProps} environments={reconnectedEnvironments} chatResync={3} />,
  )
  expect(await screen.findByText('再次未知能力响应已应用')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(true)

  detail = detailWith(false, 'unsupported', { seq: 5, text: '权威不支持响应已应用' })
  view.rerender(
    <Chat {...baseProps} environments={reconnectedEnvironments} chatResync={4} />,
  )
  expect(await screen.findByText('权威不支持响应已应用')).toBeTruthy()
  await waitFor(() => expect(screen.queryByRole('button', { name: '停止' })).toBeNull())
})

test('web_chat_unknown_interrupt_capability_without_known_support_never_enables_stop', async () => {
  const session = makeSession('clw_ses_unknown_initial', '首次能力未知会话')
  const requestId = 'req_unknown_initial_001'
  const request = makeRequest(requestId, session.id, '尚未确认停止能力')
  let detail = makeDetail(
    session,
    [request],
    [{ request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: false, interruptCapability: 'unknown', activeRequestId: requestId },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (
      url.startsWith(`/api/sessions/${session.id}/events`) &&
      (!init?.method || init.method === 'GET')
    ) {
      return json(200, {
        session_id: session.id,
        events: [],
        latest_seq: detail.latest_seq,
        last_seq: detail.latest_seq,
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /首次能力未知会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '停止' })).toBeNull()

  detail = makeDetail(
    session,
    [request],
    [
      { request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } },
      {
        request_id: requestId,
        seq: 2,
        event: {
          kind: 'text',
          message_id: 'msg_unknown_initial_supported',
          text: '首次权威支持响应已应用',
        },
      },
    ],
    { supportsInterrupt: true, interruptCapability: 'supported', activeRequestId: requestId },
  )
  view.rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('首次权威支持响应已应用')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(false)
})

test('web_chat_stop_without_valid_connection_generation_disabled_with_reason', async () => {
  const session = makeSession('clw_ses_no_generation', '无连接代次会话')
  const requestId = 'req_no_generation_0001'
  const request = makeRequest(requestId, session.id, '等待连接代次')
  const detail = makeDetail(
    session,
    [request],
    [{ request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: true, activeRequestId: requestId },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(
    <Chat
      {...baseProps}
      environments={[{ ...environments[0]!, connection_generation: null }]}
    />,
  )
  await user.click(await screen.findByRole('button', { name: /无连接代次会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  const disabledStop = screen.getByRole('button', { name: '停止' })
  expect(disabledStop.hasAttribute('disabled')).toBe(true)
  const reason = screen.getByText('无法确认运行环境连接代次，暂时无法停止。')
  expect(reason.id).toBeTruthy()
  expect(disabledStop.getAttribute('aria-describedby')).toBe(reason.id)

  view.rerender(
    <Chat
      {...baseProps}
      environments={[{ ...environments[0]!, connection_generation: 0 }]}
    />,
  )
  const zeroGenerationStop = screen.getByRole('button', { name: '停止' })
  expect(zeroGenerationStop.hasAttribute('disabled')).toBe(true)
  expect(zeroGenerationStop.getAttribute('aria-describedby')).toBe(reason.id)
})

test('web_chat_wss_stop_failed_clears_local_pending_and_restores_stop_button', async () => {
  const session = makeSession('clw_ses_wss_failed', '多浏览器停止失败会话')
  const requestId = 'req_wss_stop_failed_01'
  const request = makeRequest(requestId, session.id, '另一浏览器停止失败')
  const detail = makeDetail(
    session,
    [request],
    [{ request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } }],
    { supportsInterrupt: true, activeRequestId: requestId },
  )
  let stopCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    if (url === `/api/sessions/${session.id}/stop` && init?.method === 'POST') {
      stopCalls += 1
      return json(202, { state: 'stop_requested', request_id: requestId })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /多浏览器停止失败会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '停止' }))
  await waitFor(() => expect(stopCalls).toBe(1))
  expect(await screen.findByText('正在停止，等待确认')).toBeTruthy()

  // Another tab's forwarded stop ends with stop_failed over WSS: the persisted
  // server lifecycle must override this tab's local pending flag, restore the
  // button and show the safe reason.
  view.rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        chatEvent(1, session.id, requestId, 2, { kind: 'stop_requested' }),
        chatEvent(2, session.id, requestId, 3, {
          kind: 'stop_failed',
          error: 'not_active',
        }),
      ]}
    />,
  )
  expect(
    await screen.findByText('当前没有可停止的运行，任务可能已经结束。'),
  ).toBeTruthy()
  await waitFor(() => expect(screen.queryByText('正在停止，等待确认')).toBeNull())
  expect(screen.queryByText(/正在停止/)).toBeNull()
  expect(screen.queryByText(/^已中断/)).toBeNull()
  const retry = screen.getByRole('button', { name: '停止' })
  expect(retry.hasAttribute('disabled')).toBe(false)
  expect(retry.getAttribute('aria-busy')).toBe('false')
})

test('web_chat_detail_stop_failed_without_local_state_shows_reason_and_reenables_stop', async () => {
  const session = makeSession('clw_ses_detail_failed', '详情停止失败会话')
  const requestId = 'req_detail_stop_failed'
  const request = makeRequest(requestId, session.id, '详情里有停止失败事件')
  const detail = makeDetail(
    session,
    [request],
    [
      { request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } },
      { request_id: requestId, seq: 2, event: { kind: 'stop_requested' } },
      { request_id: requestId, seq: 3, event: { kind: 'stop_failed', error: 'unauthorized' } },
    ],
    { supportsInterrupt: true, activeRequestId: requestId, stopPending: false },
  )
  let stopCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    if (url === `/api/sessions/${session.id}/stop` && init?.method === 'POST') {
      stopCalls += 1
      return json(202, { state: 'stop_requested', request_id: requestId })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /详情停止失败会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(
    await screen.findByText('执行账号或连接未通过核对，停止请求未生效。'),
  ).toBeTruthy()
  expect(screen.queryByText(/正在停止/)).toBeNull()
  expect(screen.queryByText(/^已中断/)).toBeNull()
  const button = screen.getByRole('button', { name: '停止' })
  expect(button.hasAttribute('disabled')).toBe(false)
  await user.click(button)
  await waitFor(() => expect(stopCalls).toBe(1))
})

test('web_chat_stop_while_waiting_approval_converges_pending_interaction_without_authorizing', async () => {
  const session = makeSession('clw_ses_stop_wait', '等待审批停止会话')
  const requestId = 'req_waiting_stop_0001'
  const request = makeRequest(requestId, session.id, '等待审批时停止')
  const detail = makeDetail(
    session,
    [request],
    [{ request_id: requestId, seq: 1, event: permissionEvent('per_stop_ui') }],
    {
      supportsInterrupt: true,
      activeRequestId: requestId,
      interactions: [permissionInteraction('per_stop_ui', requestId)],
    },
  )
  const posts: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    if (init?.method === 'POST') {
      posts.push(url)
      if (url.endsWith('/stop')) return json(202, { state: 'stop_requested', request_id: requestId })
      throw new Error('interaction reply must not be posted while stopping')
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const view = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /等待审批停止会话/ }))
  expect(await screen.findByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '停止' }))
  expect(await screen.findByText('正在停止，等待确认')).toBeTruthy()

  view.rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        chatEvent(1, session.id, requestId, 2, {
          kind: 'terminal',
          status: 'interrupted',
          error: 'user',
        }),
        chatEvent(2, session.id, requestId, 3, {
          kind: 'interaction_resolved',
          interaction_kind: 'permission',
          item_id: 'per_stop_ui',
          state: 'expired',
          outcome: 'expired',
        }),
      ]}
    />,
  )
  expect(await screen.findByText('已中断（用户停止）')).toBeTruthy()
  expect(await screen.findByText('已过期')).toBeTruthy()
  expect(screen.getByText('待办已过期，不能继续处理。')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.queryByRole('button', { name: '拒绝' })).toBeNull()
  expect(posts.filter((url) => url.includes('/interactions/'))).toEqual([])
})
