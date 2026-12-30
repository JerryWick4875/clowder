import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { App } from '../src/App'
import { Chat, type ChatEventMessage } from '../src/Chat'
import type { ChatTarget, TargetEnvironment } from '../src/TargetSelection'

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

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

function fakeWebSocketClass() {
  return class FakeWebSocket {
    static instances: FakeWebSocket[] = []
    url: string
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

    open() {
      this.onopen?.(new Event('open'))
    }

    serverClose(code: number, reason: string) {
      this.onclose?.({ code, reason, wasClean: false } as CloseEvent)
    }

    serverMessage(data: unknown) {
      this.onmessage?.({ data: JSON.stringify(data) } as MessageEvent)
    }
  }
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

const baseProps = {
  environments,
  csrfToken: 'csrf-token-123',
  connection: 'connected' as const,
  target,
  chatEvents: [] as ChatEventMessage[],
  chatResync: 0,
  onSessionExpired: vi.fn(),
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

function makeRequest(id: string, sessionId: string, text: string): {
  request_id: string
  session_id: string
  text: string
  state: string
  error: string | null
  created_at: number
  updated_at: number
} {
  return {
    request_id: id,
    session_id: sessionId,
    text,
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 10,
  }
}

function permissionSpec(itemId: string) {
  return {
    kind: 'permission',
    permission_id: itemId,
    action: 'write',
    resources: [
      { raw: 'notes.txt', resolved: '/work/project/notes.txt', outside_workspace: false },
    ],
    message: '写入 notes.txt',
    source_tool: 'call_write',
    working_directory: '/work/project',
    options: ['once', 'reject'],
  }
}

function questionSpec(formId: string) {
  return {
    kind: 'question',
    form_id: formId,
    title: '选择部署环境',
    description: '仅用于恢复测试',
    cancellable: true,
    unsupported: false,
    fields: [
      {
        key: 'env',
        kind: 'string',
        title: '环境',
        required: true,
        custom: false,
        options: [
          { value: 'staging', label: '预发布' },
          { value: 'prod', label: '生产' },
        ],
      },
    ],
  }
}

function permissionInteraction(
  itemId: string,
  requestId: string,
  state = 'pending',
  overrides: Record<string, unknown> = {},
) {
  return {
    interaction_id: `permission:${itemId}`,
    request_id: requestId,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'permission',
    item_id: itemId,
    state,
    spec: permissionSpec(itemId),
    decision: state === 'applied' ? 'once' : null,
    answer_summary: null,
    outcome: state === 'pending' ? null : 'applied',
    created_at: 10,
    updated_at: state === 'pending' ? 10 : 20,
    ...overrides,
  }
}

function questionInteraction(
  formId: string,
  requestId: string,
  state: string,
  overrides: Record<string, unknown> = {},
) {
  return {
    interaction_id: `question:${formId}`,
    request_id: requestId,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'question',
    item_id: formId,
    state,
    spec: questionSpec(formId),
    decision: state === 'applied' ? 'reply' : null,
    answer_summary: state === 'applied' ? '预发布' : null,
    outcome: state === 'pending' ? null : 'applied',
    created_at: 10,
    updated_at: state === 'pending' ? 10 : 20,
    ...overrides,
  }
}

function detailPayload(
  session: ReturnType<typeof makeSession>,
  options: {
    requests?: ReturnType<typeof makeRequest>[]
    events?: unknown[]
    interactions?: unknown[]
    latestSeq?: number
    lastSeq?: number
    hasMore?: boolean
    nextCursor?: number | null
    activeRequestId?: string | null
    stopPending?: boolean
  } = {},
) {
  const events = options.events ?? []
  const requests = options.requests ?? []
  const interactions = options.interactions ?? []
  const eventsMax = events.reduce<number>(
    (max, item) => Math.max(max, Number((item as { seq?: number }).seq ?? 0)),
    0,
  )
  const latestSeq = options.latestSeq ?? eventsMax
  return {
    session,
    requests,
    events,
    interactions,
    latest_seq: latestSeq,
    last_seq: options.lastSeq ?? latestSeq,
    has_more: options.hasMore ?? false,
    next_cursor: options.nextCursor ?? null,
    pending_interaction_count: interactions.filter((item) =>
      ['pending', 'claimed', 'uncertain'].includes(String((item as { state?: string }).state)),
    ).length,
    target_capabilities: { interactions: ['permission', 'question'], supports_interrupt: true },
    active_request_id: options.activeRequestId ?? null,
    stop_pending: options.stopPending ?? false,
  }
}

function eventPage(
  events: unknown[],
  options: {
    latestSeq: number
    lastSeq: number
    hasMore: boolean
    nextCursor: number | null
  },
) {
  return {
    session_id: 'clw_ses_recovery',
    events,
    latest_seq: options.latestSeq,
    last_seq: options.lastSeq,
    has_more: options.hasMore,
    next_cursor: options.nextCursor,
  }
}

test('web_refresh_and_second_browser_restore_history_status_and_pending_interactions', async () => {
  const session = makeSession('clw_ses_recovery', '恢复会话的问题')
  const request = makeRequest('req_recovery_0000001', session.id, '恢复会话的问题')
  const latestPageEvents = [
    {
      request_id: request.request_id,
      seq: 3,
      event: {
        kind: 'tool',
        message_id: 'msg_hist',
        tool_call_id: 'tool_hist',
        name: 'read',
        state: 'succeeded',
      },
    },
    {
      request_id: request.request_id,
      seq: 4,
      event: { kind: 'status', status: 'running' },
    },
  ]
  const olderPageEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: { kind: 'delta', message_id: 'msg_hist', delta: '完整' },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: {
        kind: 'text',
        message_id: 'msg_hist',
        text: '完整历史回答',
      },
    },
  ]
  const interactions = [
    permissionInteraction('per_pending', request.request_id, 'pending'),
    questionInteraction('frm_done', request.request_id, 'applied'),
  ]
  const latestDetail = detailPayload(session, {
    requests: [request],
    events: latestPageEvents,
    interactions,
    latestSeq: 4,
    lastSeq: 4,
    hasMore: true,
    nextCursor: 3,
    activeRequestId: request.request_id,
  })
  const requestsLog: string[] = []
  const postedBodies: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    requestsLog.push(url)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      postedBodies.push(body)
      return json(202, {
        session,
        request: {
          ...request,
          request_id: String(body.request_id),
          text: String(body.text),
        },
      })
    }
    if (url === `/api/sessions/${session.id}`) {
      return json(200, latestDetail)
    }
    if (url === `/api/sessions/${session.id}/events?before_seq=3&limit=200`) {
      return json(
        200,
        eventPage(olderPageEvents, {
          latestSeq: 4,
          lastSeq: 2,
          hasMore: false,
          nextCursor: null,
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()

  const first = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /恢复会话的问题/ }))
  expect(await screen.findByText('完整历史回答')).toBeTruthy()
  expect(screen.getByText('工具调用：read')).toBeTruthy()
  expect(screen.getByText('等待处理')).toBeTruthy()
  const pendingCard = screen
    .getByRole('article', { name: '权限审批' })
    .closest('article') as HTMLElement
  expect(within(pendingCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  const appliedCard = screen.getByRole('article', { name: '提问' }) as HTMLElement
  expect(within(appliedCard).getByText('已处理')).toBeTruthy()
  expect(appliedCard.textContent).toContain('已确认：已回答（预发布）。')
  expect(within(appliedCard).queryByRole('button', { name: /提交|回答|取消/ })).toBeNull()
  expect(
    fetchMock.mock.calls.some(
      ([url]) => String(url) === `/api/sessions/${session.id}/events?before_seq=3&limit=200`,
    ),
  ).toBe(true)
  expect(screen.getAllByText('完整历史回答')).toHaveLength(1)
  first.unmount()

  // A fresh render (page refresh or a second independent browser) restores
  // the same persisted history, status and pending interactions.
  requestsLog.length = 0
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /恢复会话的问题/ }))
  expect(await screen.findByText('完整历史回答')).toBeTruthy()
  expect(screen.getByText('工具调用：read')).toBeTruthy()
  expect(screen.getByText('等待处理')).toBeTruthy()
  const restoredPending = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(restoredPending).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  const restoredApplied = screen.getByRole('article', { name: '提问' }) as HTMLElement
  expect(within(restoredApplied).getByText('已处理')).toBeTruthy()
  expect(within(restoredApplied).queryByRole('button', { name: /提交|回答|取消/ })).toBeNull()
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(screen.getAllByText('完整历史回答')).toHaveLength(1)
  expect(screen.getAllByText('工具调用：read')).toHaveLength(1)
  expect(requestsLog).toContain(`/api/sessions/${session.id}/events?before_seq=3&limit=200`)

  // Continuing the restored conversation reuses the same Clowder session.
  const box = screen.getByRole('textbox', { name: '消息' })
  await user.type(box, '恢复后续聊')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(postedBodies).toHaveLength(1))
  expect(postedBodies[0]?.session_id).toBe(session.id)
  expect(postedBodies[0]?.text).toBe('恢复后续聊')
  expect(postedBodies[0]).not.toHaveProperty('environment_id')
})

test('web_resync_fetches_incremental_events_since_seq_without_duplicating_or_reopening_resolved_interactions', async () => {
  const session = makeSession('clw_ses_recovery', '增量恢复会话')
  const request = makeRequest('req_recovery_0000001', session.id, '增量恢复会话')
  const initialEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: { kind: 'delta', message_id: 'msg_base', delta: '旧' },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: { kind: 'text', message_id: 'msg_base', text: '已有回答' },
    },
    {
      request_id: request.request_id,
      seq: 3,
      event: { kind: 'status', status: 'running' },
    },
  ]
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents,
    interactions: [permissionInteraction('per_live', request.request_id, 'pending')],
    latestSeq: 3,
    lastSeq: 3,
    hasMore: false,
  })
  const staleDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents.slice(0, 2),
    // Even if an old snapshot still says pending, the resolved event and the
    // monotonic interaction merge must keep the decision terminal.
    interactions: [permissionInteraction('per_live', request.request_id, 'pending')],
    latestSeq: 3,
    lastSeq: 3,
    hasMore: false,
  })
  const afterPageOne = [
    {
      request_id: request.request_id,
      seq: 4,
      event: { kind: 'delta', message_id: 'msg_new', delta: '增量' },
    },
    {
      request_id: request.request_id,
      seq: 5,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'permission',
        item_id: 'per_live',
        state: 'applied',
        outcome: 'applied',
        decision: 'once',
      },
    },
  ]
  const afterPageTwo = [
    {
      request_id: request.request_id,
      seq: 6,
      event: { kind: 'text', message_id: 'msg_new', text: '增量补出的回答' },
    },
    {
      request_id: request.request_id,
      seq: 7,
      event: { kind: 'terminal', status: 'succeeded', error: null },
    },
  ]
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, detailCalls === 1 ? initialDetail : staleDetail)
    }
    if (url === `/api/sessions/${session.id}/events?after_seq=3&limit=200`) {
      return json(
        200,
        eventPage(afterPageOne, {
          latestSeq: 7,
          lastSeq: 5,
          hasMore: true,
          nextCursor: 5,
        }),
      )
    }
    if (url === `/api/sessions/${session.id}/events?after_seq=5&limit=200`) {
      return json(
        200,
        eventPage(afterPageTwo, {
          latestSeq: 7,
          lastSeq: 7,
          hasMore: false,
          nextCursor: null,
        }),
      )
    }
    if (url === `/api/sessions/${session.id}/events?after_seq=7&limit=200`) {
      return json(
        200,
        eventPage([], {
          latestSeq: 7,
          lastSeq: 0,
          hasMore: false,
          nextCursor: null,
        }),
      )
    }
    if (url.includes('/interactions/')) {
      throw new Error('resolved interaction must not be replied to again: ' + url)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /增量恢复会话/ }))
  expect(await screen.findByText('已有回答')).toBeTruthy()
  const pendingCard = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(pendingCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()

  rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('增量补出的回答')).toBeTruthy()
  expect(screen.getByText('已完成')).toBeTruthy()
  expect(screen.getByText(/实时事件存在缺口/)).toBeTruthy()
  expect(fetchMock.mock.calls.map(([url]) => String(url))).toEqual(
    expect.arrayContaining([
      `/api/sessions/${session.id}/events?after_seq=3&limit=200`,
      `/api/sessions/${session.id}/events?after_seq=5&limit=200`,
    ]),
  )
  expect(screen.getAllByText('已有回答')).toHaveLength(1)
  expect(screen.getAllByText('增量补出的回答')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  const resolvedCard = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(resolvedCard).getByText('已处理')).toBeTruthy()
  expect(resolvedCard.textContent).toContain('已确认：仅允许这一次。')
  expect(within(resolvedCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(resolvedCard).queryByRole('button', { name: '拒绝' })).toBeNull()
  expect(fetchMock.mock.calls.some(([url]) => String(url).includes('/interactions/'))).toBe(false)

  // Another stale-snapshot resync with no new events still cannot reopen it.
  rerender(<Chat {...baseProps} chatResync={2} />)
  await waitFor(() =>
    expect(
      fetchMock.mock.calls.some(
        ([url]) =>
          String(url) === `/api/sessions/${session.id}/events?after_seq=7&limit=200`,
      ),
    ).toBe(true),
  )
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(3))
  const stillResolved = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(stillResolved).getByText('已处理')).toBeTruthy()
  expect(within(stillResolved).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.getAllByText('增量补出的回答')).toHaveLength(1)
})

test('web_session_history_loads_older_pages_with_loading_error_and_retry', async () => {
  const session = makeSession('clw_ses_recovery', '分页加载较早历史')
  const request = makeRequest('req_recovery_0000001', session.id, '分页加载较早历史')
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: [
      {
        request_id: request.request_id,
        seq: 3,
        event: { kind: 'text', message_id: 'msg_latest', text: '最新消息' },
      },
    ],
    interactions: [],
    latestSeq: 3,
    lastSeq: 3,
    hasMore: true,
    nextCursor: 3,
  })
  const beforeGate = deferred<Response>()
  let beforeCalls = 0
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, initialDetail)
    if (url === `/api/sessions/${session.id}/events?before_seq=3&limit=200`) {
      beforeCalls += 1
      if (beforeCalls === 1) return beforeGate.promise
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq: 1,
              event: { kind: 'text', message_id: 'msg_old_1', text: '更早消息一' },
            },
            {
              request_id: request.request_id,
              seq: 2,
              event: { kind: 'text', message_id: 'msg_old_2', text: '更早消息二' },
            },
          ],
          { latestSeq: 3, lastSeq: 2, hasMore: false, nextCursor: null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /分页加载较早历史/ }))
  expect(await screen.findByText('最新消息')).toBeTruthy()
  expect(await screen.findByText('正在加载更早历史…')).toBeTruthy()
  // First-page detail loading ends before older pages finish backfilling.
  expect(screen.queryByText('正在加载会话历史…')).toBeNull()
  beforeGate.resolve(json(500, { error: 'internal_error' }))
  expect(await screen.findByText('无法加载更早历史，请稍后重试。')).toBeTruthy()
  expect(screen.getByRole('alert').textContent).toContain('无法加载更早历史')
  const retry = screen.getByRole('button', { name: '重试加载更早历史' })
  await user.click(retry)
  await waitFor(() => expect(beforeCalls).toBe(2))
  expect(await screen.findByText('更早消息一')).toBeTruthy()
  expect(screen.getByText('更早消息二')).toBeTruthy()
  expect(screen.queryByText('正在加载更早历史…')).toBeNull()
  expect(screen.queryByText('无法加载更早历史，请稍后重试。')).toBeNull()
  const region = screen.getByRole('region', { name: '消息历史' })
  await waitFor(() => expect(document.activeElement).toBe(region))
  expect(beforeCalls).toBe(2)
})

test('web_session_history_auto_older_pages_are_bounded_and_manual_button_continues', async () => {
  const session = makeSession('clw_ses_recovery', '分页上限会话')
  const request = makeRequest('req_recovery_0000001', session.id, '分页上限会话')
  const startSeq = 12
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: [
      {
        request_id: request.request_id,
        seq: startSeq,
        event: { kind: 'text', message_id: `msg_${startSeq}`, text: `历史消息${startSeq}` },
      },
    ],
    interactions: [],
    latestSeq: startSeq,
    lastSeq: startSeq,
    hasMore: true,
    nextCursor: startSeq,
  })
  let beforeCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, initialDetail)
    if (url.startsWith(`/api/sessions/${session.id}/events?before_seq=`)) {
      beforeCalls += 1
      const cursor = Number(new URL(url, 'https://example.invalid').searchParams.get('before_seq'))
      const seq = cursor - 1
      const hasMore = seq > 1
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq,
              event: {
                kind: 'text',
                message_id: `msg_${seq}`,
                text: seq === 1 ? '最早消息一' : `历史消息${seq}`,
              },
            },
          ],
          {
            latestSeq: startSeq,
            lastSeq: seq,
            hasMore,
            nextCursor: hasMore ? seq : null,
          },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /分页上限会话/ }))
  expect(await screen.findByText('历史消息12')).toBeTruthy()
  await waitFor(() => expect(beforeCalls).toBe(5))
  await waitFor(() => expect(screen.queryByText('正在加载更早历史…')).toBeNull())
  expect(screen.getByText('历史消息7')).toBeTruthy()
  expect(screen.queryByText('最早消息一')).toBeNull()
  const region = screen.getByRole('region', { name: '消息历史' })
  const more = screen.getByRole('button', { name: '加载更早历史' })
  await user.click(more)
  await waitFor(() => expect(beforeCalls).toBe(10))
  expect(await screen.findByText('历史消息2')).toBeTruthy()
  // The manual batch leaves the next button visible; focus still moves to the
  // message history region after the clicked button unmounts.
  expect(screen.getByRole('button', { name: '加载更早历史' })).toBeTruthy()
  await waitFor(() => expect(document.activeElement).toBe(region))
  await user.click(screen.getByRole('button', { name: '加载更早历史' }))
  expect(await screen.findByText('最早消息一')).toBeTruthy()
  expect(beforeCalls).toBe(11)
  await waitFor(() => expect(screen.queryByRole('button', { name: '加载更早历史' })).toBeNull())
  await waitFor(() => expect(document.activeElement).toBe(region))
})

test('web_non_incremental_detail_refresh_continues_one_bounded_older_batch', async () => {
  const session = makeSession('clw_ses_recovery', '刷新续批会话')
  const request = makeRequest('req_recovery_0000001', session.id, '刷新续批会话')
  const startSeq = 12
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: [
      {
        request_id: request.request_id,
        seq: startSeq,
        event: { kind: 'text', message_id: `msg_${startSeq}`, text: `历史消息${startSeq}` },
      },
    ],
    interactions: [],
    latestSeq: startSeq,
    lastSeq: startSeq,
    hasMore: true,
    nextCursor: startSeq,
  })
  let beforeCalls = 0
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, initialDetail)
    if (url.startsWith(`/api/sessions/${session.id}/events?before_seq=`)) {
      beforeCalls += 1
      const cursor = Number(new URL(url, 'https://example.invalid').searchParams.get('before_seq'))
      const seq = cursor - 1
      const hasMore = seq > 1
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq,
              event: {
                kind: 'text',
                message_id: `msg_${seq}`,
                text: seq === 1 ? '最早消息一' : `历史消息${seq}`,
              },
            },
          ],
          { latestSeq: startSeq, lastSeq: seq, hasMore, nextCursor: hasMore ? seq : null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /刷新续批会话/ }))
  expect(await screen.findByText('历史消息12')).toBeTruthy()
  await waitFor(() => expect(beforeCalls).toBe(5))
  await waitFor(() => expect(screen.queryByText('正在加载更早历史…')).toBeNull())
  // An unknown request event triggers a non-incremental detail refresh; while
  // history is still incomplete it automatically continues one bounded batch
  // of up to 5 older pages (documented tradeoff in README/ADR).
  rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        {
          nonce: 1,
          data: {
            type: 'chat_event',
            session_id: session.id,
            request_id: 'req_unknown_refresh_0001',
            seq: 99,
            event: { kind: 'status', status: 'running' },
          },
        },
      ]}
    />,
  )
  await waitFor(() => expect(beforeCalls).toBe(10))
  expect(await screen.findByText('历史消息2')).toBeTruthy()
  expect(screen.getByRole('button', { name: '加载更早历史' })).toBeTruthy()
})

test('web_incremental_resync_failure_reports_error_and_preserves_cursor_for_large_gap', async () => {
  const session = makeSession('clw_ses_gap', '大缺口会话')
  const request = makeRequest('req_gap_000000000001', session.id, '大缺口会话')
  const initialEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: { kind: 'text', message_id: 'msg_initial', text: '初始回答' },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: { kind: 'status', status: 'running' },
    },
  ]
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents,
    latestSeq: 2,
    lastSeq: 2,
    hasMore: false,
  })
  const gapEvents = Array.from({ length: 400 }, (_, index) => {
    const seq = index + 3
    if (seq === 3) {
      return {
        request_id: request.request_id,
        seq,
        event: { kind: 'text', message_id: 'msg_gap_start', text: '缺口起点回答' },
      }
    }
    if (seq === 402) {
      return {
        request_id: request.request_id,
        seq,
        event: { kind: 'text', message_id: 'msg_gap_end', text: '缺口终点回答' },
      }
    }
    return {
      request_id: request.request_id,
      seq,
      event: { kind: 'delta', message_id: 'msg_gap_body', delta: 'x' },
    }
  })
  const latestPage = gapEvents.slice(200) // seq 203..402, gap starts at seq 3
  const detailAfterGap = detailPayload(session, {
    requests: [request],
    events: latestPage,
    latestSeq: 402,
    lastSeq: 402,
    hasMore: true,
    nextCursor: 203,
  })
  let detailCalls = 0
  let afterAttempts = 0
  const afterRequests: string[] = []
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, detailCalls === 1 ? initialDetail : detailAfterGap)
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?after_seq=`)) {
      afterRequests.push(url)
      afterAttempts += 1
      const cursor = Number(new URL(url, 'https://example.invalid').searchParams.get('after_seq'))
      if (afterAttempts === 1) return json(500, { error: 'internal_error' })
      if (cursor === 2) {
        return json(
          200,
          eventPage(gapEvents.slice(0, 200), {
            latestSeq: 402,
            lastSeq: 202,
            hasMore: true,
            nextCursor: 202,
          }),
        )
      }
      if (cursor === 202) {
        return json(
          200,
          eventPage(gapEvents.slice(200), {
            latestSeq: 402,
            lastSeq: 402,
            hasMore: false,
            nextCursor: null,
          }),
        )
      }
      throw new Error('unexpected after cursor ' + cursor)
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /大缺口会话/ }))
  expect(await screen.findByText('初始回答')).toBeTruthy()

  rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('无法补齐缺失的会话事件，请稍后重试。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试补齐事件' })).toBeTruthy()
  expect(screen.queryByText('缺口起点回答')).toBeNull()
  // Detail fallback shows the latest page but must not advance the persisted
  // cursor across the >200 event gap (retry still starts at after_seq=2).
  expect(await screen.findByText('缺口终点回答')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '重试补齐事件' }))
  expect(await screen.findByText('缺口起点回答')).toBeTruthy()
  await waitFor(() => expect(screen.queryByText('无法补齐缺失的会话事件，请稍后重试。')).toBeNull())
  const historyRegion = screen.getByRole('region', { name: '消息历史' })
  await waitFor(() => expect(document.activeElement).toBe(historyRegion))
  expect(screen.getAllByText('缺口终点回答')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(afterRequests.filter((url) => url.includes('after_seq=2&limit=200')).length).toBe(2)
  expect(afterRequests).toContain(`/api/sessions/${session.id}/events?after_seq=202&limit=200`)
  expect(afterRequests.some((url) => url.includes('after_seq=402'))).toBe(false)
})

test('web_zero_cursor_resync_recovers_large_event_history_from_after_seq_zero', async () => {
  const session = makeSession('clw_ses_zero', '零游标会话')
  const request = makeRequest('req_zero_cursor_000001', session.id, '零游标会话')
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: [],
    interactions: [],
    latestSeq: 0,
    lastSeq: 0,
    hasMore: false,
    activeRequestId: request.request_id,
  })
  const allEvents = Array.from({ length: 1000 }, (_, index) => {
    const seq = index + 1
    if (seq === 1000) {
      return {
        request_id: request.request_id,
        seq,
        event: { kind: 'terminal', status: 'succeeded', error: null },
      }
    }
    return {
      request_id: request.request_id,
      seq,
      event: { kind: 'delta', message_id: 'msg_zero_body', delta: 'x' },
    }
  })
  const latestDetail = detailPayload(session, {
    requests: [request],
    events: allEvents.slice(800),
    interactions: [],
    latestSeq: 1000,
    lastSeq: 1000,
    hasMore: true,
    nextCursor: 801,
  })
  let detailCalls = 0
  const afterRequests: string[] = []
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, detailCalls === 1 ? initialDetail : latestDetail)
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?after_seq=`)) {
      afterRequests.push(url)
      const parsedUrl = new URL(url, 'https://example.invalid')
      expect(parsedUrl.searchParams.get('limit')).toBe('200')
      const cursor = Number(parsedUrl.searchParams.get('after_seq'))
      if (cursor >= 1000) {
        return json(
          200,
          eventPage([], {
            latestSeq: 1000,
            lastSeq: 0,
            hasMore: false,
            nextCursor: null,
          }),
        )
      }
      const end = Math.min(cursor + 200, 1000)
      return json(
        200,
        eventPage(allEvents.slice(cursor, end), {
          latestSeq: 1000,
          lastSeq: end,
          hasMore: end < 1000,
          nextCursor: end < 1000 ? end : null,
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { container, rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /零游标会话/ }))
  expect(await screen.findByText('已提交，等待上游输出。')).toBeTruthy()
  // Normal first load with last_seq=0 does not issue incremental requests.
  expect(afterRequests).toHaveLength(0)

  rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('x'.repeat(999))).toBeTruthy()
  await waitFor(() => expect(afterRequests).toHaveLength(5))
  expect(afterRequests).toEqual([
    `/api/sessions/${session.id}/events?after_seq=0&limit=200`,
    `/api/sessions/${session.id}/events?after_seq=200&limit=200`,
    `/api/sessions/${session.id}/events?after_seq=400&limit=200`,
    `/api/sessions/${session.id}/events?after_seq=600&limit=200`,
    `/api/sessions/${session.id}/events?after_seq=800&limit=200`,
  ])
  expect(afterRequests.some((url) => url.includes('before_seq='))).toBe(false)
  expect(screen.getAllByText('已完成')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(container.textContent?.includes('x'.repeat(1000))).toBe(false)

  // The persisted cursor advanced to 1000: a later resync continues from there
  // and does not re-fetch or duplicate the already merged history.
  rerender(<Chat {...baseProps} chatResync={2} />)
  await waitFor(() => expect(afterRequests).toHaveLength(6))
  expect(afterRequests[5]).toBe(`/api/sessions/${session.id}/events?after_seq=1000&limit=200`)
  expect(afterRequests.filter((url) => url.includes('after_seq=0&limit=200'))).toHaveLength(1)
  expect(screen.getAllByText('x'.repeat(999))).toHaveLength(1)
  expect(container.textContent?.includes('x'.repeat(1000))).toBe(false)
})

test('web_empty_session_refresh_polls_after_seq_zero_once_without_request_loops', async () => {
  const session = makeSession('clw_ses_empty', '空事件会话')
  const request = makeRequest('req_empty_events_00001', session.id, '空事件会话')
  const emptyDetail = detailPayload(session, {
    requests: [request],
    events: [],
    interactions: [],
    latestSeq: 0,
    lastSeq: 0,
    hasMore: false,
    activeRequestId: request.request_id,
  })
  let detailCalls = 0
  const afterRequests: string[] = []
  const beforeRequests: string[] = []
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, emptyDetail)
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?after_seq=`)) {
      afterRequests.push(url)
      return json(
        200,
        eventPage([], {
          latestSeq: 0,
          lastSeq: 0,
          hasMore: false,
          nextCursor: null,
        }),
      )
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?before_seq=`)) {
      beforeRequests.push(url)
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /空事件会话/ }))
  expect(await screen.findByText('已提交，等待上游输出。')).toBeTruthy()
  expect(afterRequests).toHaveLength(0)
  expect(beforeRequests).toHaveLength(0)

  rerender(<Chat {...baseProps} chatResync={1} />)
  await waitFor(() => expect(detailCalls).toBe(2))
  expect(afterRequests).toEqual([`/api/sessions/${session.id}/events?after_seq=0&limit=200`])
  expect(beforeRequests).toHaveLength(0)

  rerender(<Chat {...baseProps} chatResync={2} />)
  await waitFor(() => expect(detailCalls).toBe(3))
  expect(afterRequests).toHaveLength(2)
  expect(afterRequests.every((url) => url.endsWith('after_seq=0&limit=200'))).toBe(true)
  expect(beforeRequests).toHaveLength(0)
})

test('web_incremental_sync_keeps_error_when_detail_refresh_fails', async () => {
  const session = makeSession('clw_ses_sync_detail_fail', '同步后详情失败会话')
  const request = makeRequest('req_sync_detail_00001', session.id, '同步后详情失败会话')
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: [
      {
        request_id: request.request_id,
        seq: 1,
        event: { kind: 'text', message_id: 'msg_init', text: '初始文本' },
      },
      {
        request_id: request.request_id,
        seq: 2,
        event: { kind: 'status', status: 'running' },
      },
    ],
    latestSeq: 2,
    lastSeq: 2,
    hasMore: false,
  })
  let detailCalls = 0
  let afterOk = false
  let detailFails = false
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      if (detailCalls > 1 && detailFails) return json(500, { error: 'internal_error' })
      return json(200, initialDetail)
    }
    if (url === `/api/sessions/${session.id}/events?after_seq=2&limit=200`) {
      if (!afterOk) return json(500, { error: 'internal_error' })
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq: 3,
              event: { kind: 'text', message_id: 'msg_new', text: '补齐文本' },
            },
          ],
          { latestSeq: 3, lastSeq: 3, hasMore: false, nextCursor: null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /同步后详情失败会话/ }))
  expect(await screen.findByText('初始文本')).toBeTruthy()
  rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('无法补齐缺失的会话事件，请稍后重试。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试补齐事件' })).toBeTruthy()

  afterOk = true
  detailFails = true
  await user.click(screen.getByRole('button', { name: '重试补齐事件' }))
  expect(await screen.findByText('无法加载会话历史，请稍后重试。')).toBeTruthy()
  // Incremental events succeeded, but the detail refresh failed, so the sync
  // error entry and retry affordance must remain visible.
  expect(screen.getByText('无法补齐缺失的会话事件，请稍后重试。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试补齐事件' })).toBeTruthy()
})

test('web_connection_reconnect_triggers_incremental_after_seq_sync', async () => {
  const session = makeSession('clw_ses_reconnect', '重连增量会话')
  const request = makeRequest('req_reconnect_000001', session.id, '重连增量会话')
  const initialEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: { kind: 'text', message_id: 'msg_before', text: '重连前回答' },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: { kind: 'status', status: 'running' },
    },
  ]
  const staleDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents,
    latestSeq: 2,
    lastSeq: 2,
    hasMore: false,
  })
  const afterRequests: string[] = []
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, staleDetail)
    if (url === `/api/sessions/${session.id}/events?after_seq=2&limit=200`) {
      afterRequests.push(url)
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq: 3,
              event: { kind: 'text', message_id: 'msg_after', text: '重连补齐回答' },
            },
          ],
          { latestSeq: 3, lastSeq: 3, hasMore: false, nextCursor: null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} connection="reconnecting" />)
  await user.click(await screen.findByRole('button', { name: /重连增量会话/ }))
  expect(await screen.findByText('重连前回答')).toBeTruthy()
  rerender(<Chat {...baseProps} connection="connected" />)
  expect(await screen.findByText('重连补齐回答')).toBeTruthy()
  expect(afterRequests).toEqual([`/api/sessions/${session.id}/events?after_seq=2&limit=200`])
  expect(screen.getAllByText('重连补齐回答')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
})

test('web_reconnect_after_server_restart_restores_directory_and_incremental_events_without_auto_resend', async () => {
  class FakeWebSocket {
    static instances: FakeWebSocket[] = []
    url: string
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

    open() {
      this.onopen?.(new Event('open'))
    }

    serverClose(code: number, reason: string) {
      this.onclose?.({ code, reason, wasClean: false } as CloseEvent)
    }

    serverMessage(data: unknown) {
      this.onmessage?.({ data: JSON.stringify(data) } as MessageEvent)
    }
  }
  vi.stubGlobal('WebSocket', FakeWebSocket)

  const session = makeSession('clw_ses_restart', '重启后的会话')
  const request = makeRequest('req_restart_00000001', session.id, '重启后的会话')
  const initialEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: {
        kind: 'tool',
        message_id: 'msg_restart',
        tool_call_id: 'tool_restart_read',
        name: 'read',
        state: 'succeeded',
      },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: { kind: 'text', message_id: 'msg_restart', text: '重启前回答' },
    },
  ]
  const afterEvents = [
    ...initialEvents,
    {
      request_id: request.request_id,
      seq: 3,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'permission',
        item_id: 'per_restart',
        state: 'applied',
        outcome: 'applied',
        decision: 'once',
      },
    },
    {
      request_id: request.request_id,
      seq: 4,
      event: {
        kind: 'text',
        message_id: 'msg_restart_after',
        text: '重启后补齐回答',
      },
    },
    {
      request_id: request.request_id,
      seq: 5,
      event: { kind: 'terminal', status: 'succeeded', error: null },
    },
  ]
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents,
    interactions: [permissionInteraction('per_restart', request.request_id, 'pending')],
    latestSeq: 2,
    lastSeq: 2,
    hasMore: false,
  })
  const afterDetail = detailPayload(session, {
    requests: [request],
    events: afterEvents,
    interactions: [permissionInteraction('per_restart', request.request_id, 'applied')],
    latestSeq: 5,
    lastSeq: 5,
    hasMore: false,
  })
  const offlineEnvironment = {
    id: 'env_laptop_alice',
    name: 'laptop',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'offline',
    schedulable: false,
    connection_generation: null,
  }
  const onlineEnvironment = {
    id: 'env_laptop_alice',
    name: 'laptop',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'online',
    schedulable: true,
    connection_generation: 8,
  }
  let serverRestarted = false
  let environmentCalls = 0
  const afterRequests: string[] = []
  const posts: Record<string, unknown>[] = []
  const replyWrites: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      return json(200, { account: { username: 'alice' }, csrf_token: 'csrf-token-123' })
    }
    if (url === '/api/environments') {
      environmentCalls += 1
      return json(200, {
        environments: [serverRestarted ? onlineEnvironment : offlineEnvironment],
      })
    }
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      return json(202, { session, request })
    }
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      return json(200, serverRestarted ? afterDetail : initialDetail)
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?after_seq=`)) {
      afterRequests.push(url)
      const parsed = new URL(url, 'https://example.invalid')
      const cursor = Number(parsed.searchParams.get('after_seq'))
      return json(
        200,
        eventPage(
          afterEvents.filter((item) => item.seq > cursor),
          { latestSeq: 5, lastSeq: 5, hasMore: false, nextCursor: null },
        ),
      )
    }
    if (url.includes('/interactions/')) {
      replyWrites.push(url)
      return json(202, {})
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const firstSocket = FakeWebSocket.instances[0]!
  await act(async () => {
    firstSocket.open()
    firstSocket.serverMessage({
      type: 'directory',
      environments: [offlineEnvironment],
      invitations: [],
    })
  })
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  await user.click(await screen.findByRole('button', { name: /重启后的会话/ }))
  expect(await screen.findByText('重启前回答')).toBeTruthy()
  expect(screen.getByText('工具调用：read')).toBeTruthy()
  expect(screen.getByRole('article', { name: '权限审批' })).toBeTruthy()

  const draftBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  await user.type(draftBox, '断线时保留的草稿')
  expect(draftBox.value).toBe('断线时保留的草稿')
  expect(posts).toHaveLength(0)
  expect(replyWrites).toHaveLength(0)

  act(() => firstSocket.serverClose(1006, ''))
  expect(await screen.findByText('实时连接已断开，正在重连…')).toBeTruthy()
  expect(screen.getByText('实时连接已断开，恢复后再发送；历史与草稿会保留。')).toBeTruthy()
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  expect(draftBox.value).toBe('断线时保留的草稿')
  expect(posts).toHaveLength(0)
  expect(replyWrites).toHaveLength(0)

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 4000 })
  const secondSocket = FakeWebSocket.instances[1]!
  serverRestarted = true
  await act(async () => {
    secondSocket.open()
    secondSocket.serverMessage({
      type: 'directory',
      environments: [onlineEnvironment],
      invitations: [],
    })
  })
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  expect(await screen.findByText('重启后补齐回答')).toBeTruthy()
  await waitFor(() =>
    expect(afterRequests).toContain(
      `/api/sessions/${session.id}/events?after_seq=2&limit=200`,
    ),
  )
  await waitFor(() => expect(environmentCalls).toBeGreaterThanOrEqual(2))
  await waitFor(() => expect(screen.getAllByText('在线').length).toBeGreaterThan(0))

  const history = screen.getByRole('region', { name: '消息历史' })
  expect(within(history).getAllByText('重启前回答')).toHaveLength(1)
  expect(within(history).getAllByText('重启后补齐回答')).toHaveLength(1)
  expect(within(history).getAllByText('工具调用：read')).toHaveLength(1)
  expect(within(history).getAllByText('已完成')).toHaveLength(2)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(
    screen.getByRole('article', { name: '一轮对话' }).getAttribute('data-state'),
  ).toBe('succeeded')
  const resolvedCard = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(resolvedCard).getByText('已处理')).toBeTruthy()
  expect(resolvedCard.textContent).toContain('已确认：仅允许这一次。')
  expect(within(resolvedCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(
    afterRequests.filter((url) => url.includes('after_seq=2&limit=200')),
  ).toHaveLength(1)
  const restoredDraft = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(restoredDraft.value).toBe('断线时保留的草稿')
  expect(restoredDraft.disabled).toBe(false)
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(false)
  expect(posts).toHaveLength(0)
  expect(replyWrites).toHaveLength(0)
})

test('web_renders_needs_verification_state_conservatively_and_preserves_draft', async () => {
  const session = {
    ...makeSession('clw_ses_verify', '待核对会话'),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
  }
  const request = {
    ...makeRequest('req_verify_00000001', session.id, '需要核对的原问题'),
    state: 'accepted',
    error: null,
  }
  const uncertainRequest = {
    ...makeRequest('req_verify_uncertain_1', session.id, '重启时未确认的问题'),
    state: 'uncertain',
    error: 'server_restarted',
  }
  const detail = {
    ...detailPayload(session, {
      requests: [request, uncertainRequest],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_verify', text: '已收到的部分回答' },
        },
        {
          request_id: request.request_id,
          seq: 2,
          event: { kind: 'terminal', status: 'incomplete', error: 'needs_verification' },
        },
      ],
      interactions: [
        permissionInteraction('per_verify', request.request_id, 'expired', {
          outcome: 'expired',
        }),
      ],
      latestSeq: 2,
      lastSeq: 2,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  let detailCalls = 0
  const posts: Record<string, unknown>[] = []
  const replyWrites: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      posts.push(body)
      return json(202, {
        session,
        request: {
          ...request,
          request_id: String(body.request_id),
          text: String(body.text),
        },
      })
    }
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, detail)
    }
    if (url.includes('/interactions/')) {
      replyWrites.push(url)
      return json(202, {})
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /待核对会话/ }))
  const banner = await screen.findByRole('region', { name: '结果待核对' })
  expect(within(banner).getByText('待核对')).toBeTruthy()
  expect(within(banner).getByText('结果待核对')).toBeTruthy()
  expect(banner.getAttribute('aria-live')).toBeNull()
  expect(
    within(banner).getByText('断线期间的事件缓存发生过截断，部分执行结果未能确认。'),
  ).toBeTruthy()
  expect(within(banner).getByText(/不会自动重发消息或审批决定/)).toBeTruthy()
  expect(screen.getByText('流已中断，结果待核对')).toBeTruthy()
  const verificationAnnouncement = await screen.findByText('会话结果待核对')
  expect(verificationAnnouncement.getAttribute('role')).toBe('status')
  const expiredCard = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(expiredCard).getByText('已过期')).toBeTruthy()
  expect(within(expiredCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()

  const draftBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  await user.type(draftBox, '保留的未提交草稿')
  expect(draftBox.value).toBe('保留的未提交草稿')
  expect(screen.queryByText('会话结果待核对')).toBeNull()
  expect(posts).toHaveLength(0)
  expect(replyWrites).toHaveLength(0)

  await user.click(within(banner).getByRole('button', { name: '核对最新状态' }))
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(draftBox.value).toBe('保留的未提交草稿')
  expect(screen.queryByText('会话结果待核对')).toBeNull()
  expect(posts).toHaveLength(0)
  expect(replyWrites).toHaveLength(0)

  function findTurn(text: string) {
    const turn = screen
      .getAllByRole('article', { name: '一轮对话' })
      .find((item) => item.textContent?.includes(text))
    if (!turn) throw new Error('missing turn ' + text)
    return turn
  }
  const verifyTurn = findTurn('需要核对的原问题')
  expect(within(verifyTurn).getByText('该请求结果待核对，不会自动重发。')).toBeTruthy()
  await user.click(
    within(verifyTurn).getByRole('button', { name: '按原请求 ID 重新核实' }),
  )
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toEqual({
    request_id: request.request_id,
    session_id: session.id,
    connection_generation: 7,
    text: request.text,
  })
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(3))
  expect((screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).value).toBe(
    '保留的未提交草稿',
  )

  const uncertainTurn = findTurn('重启时未确认的问题')
  const uncertainRetry = within(uncertainTurn).getByRole('button', {
    name: '按原请求 ID 重试',
  }) as HTMLButtonElement
  await waitFor(() => expect(uncertainRetry.disabled).toBe(false))
  await user.click(uncertainRetry)
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]).toEqual({
    request_id: uncertainRequest.request_id,
    session_id: session.id,
    connection_generation: 7,
    text: uncertainRequest.text,
  })
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(4))
  expect((screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).value).toBe(
    '保留的未提交草稿',
  )
  expect(posts).toHaveLength(2)
  expect(replyWrites).toHaveLength(0)
})

test('web_unavailable_native_session_explains_reason_disables_input_and_guides_new_session', async () => {
  const sessionA = makeSession('clw_ses_unavailable', '绑定变化的会话')
  const sessionB = makeSession('clw_ses_missing', '映射缺失的会话')
  const requestA = makeRequest('req_unavail_a_000001', sessionA.id, '绑定变化的会话')
  const requestB = makeRequest('req_unavail_b_000001', sessionB.id, '映射缺失的会话')
  const initialDetailA = {
    ...detailPayload(sessionA, {
      requests: [requestA],
      events: [
        {
          request_id: requestA.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_a', text: '绑定变化前的历史' },
        },
      ],
      latestSeq: 1,
      lastSeq: 1,
      hasMore: false,
    }),
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  const archivedDetailA = {
    ...detailPayload(sessionA, {
      requests: [{ ...requestA, state: 'failed', error: 'session_binding_changed' }],
      events: [
        {
          request_id: requestA.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_a', text: '绑定变化前的历史' },
        },
      ],
      latestSeq: 1,
      lastSeq: 1,
      hasMore: false,
    }),
    continuation_available: false,
    continuation_unavailable_reason: 'session_binding_changed',
  }
  const archivedDetailB = {
    ...detailPayload(sessionB, {
      requests: [requestB],
      events: [
        {
          request_id: requestB.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_b', text: '映射缺失前的历史' },
        },
      ],
      interactions: [permissionInteraction('per_missing', requestB.request_id, 'pending')],
      latestSeq: 1,
      lastSeq: 1,
      hasMore: false,
    }),
    continuation_available: false,
    continuation_unavailable_reason: 'session_mapping_missing',
  }
  let aArchived = false
  const posts: Record<string, unknown>[] = []
  const replyWrites: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      aArchived = true
      return json(409, { error: 'session_binding_changed', state: 'failed' })
    }
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === `/api/sessions/${sessionA.id}`) {
      return json(200, aArchived ? archivedDetailA : initialDetailA)
    }
    if (url === `/api/sessions/${sessionB.id}`) {
      return json(200, archivedDetailB)
    }
    if (url.includes('/interactions/')) {
      replyWrites.push(url)
      return json(202, {})
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /绑定变化的会话/ }))
  expect(await screen.findByText('绑定变化前的历史')).toBeTruthy()
  const draftBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(draftBox.disabled).toBe(false)
  await user.type(draftBox, '归档后仍保留的草稿')
  const sendButton = screen.getByRole('button', { name: '发送' }) as HTMLButtonElement
  sendButton.focus()
  await user.click(sendButton)
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toMatchObject({
    session_id: sessionA.id,
    text: '归档后仍保留的草稿',
  })

  const archiveBanner = await screen.findByRole('region', { name: '无法继续会话' })
  expect(within(archiveBanner).getByText('只读归档')).toBeTruthy()
  expect(within(archiveBanner).getByText('无法继续此会话')).toBeTruthy()
  expect(
    within(archiveBanner).getByText(
      '原生会话绑定已变化（目录或模型与当前会话不一致），无法继续此会话的原生上下文。',
    ),
  ).toBeTruthy()
  expect(within(archiveBanner).getByText(/历史记录已保留，仅可查阅/)).toBeTruthy()
  const newSessionShortcut = within(archiveBanner).getByRole('button', {
    name: '新建会话',
  })
  await waitFor(() => expect(document.activeElement).toBe(newSessionShortcut))
  expect(screen.getByText('绑定变化前的历史')).toBeTruthy()
  const archivedBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(archivedBox.disabled).toBe(true)
  expect(archivedBox.value).toBe('归档后仍保留的草稿')
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  expect(posts).toHaveLength(1)
  expect(replyWrites).toHaveLength(0)

  await user.click(within(archiveBanner).getByRole('button', { name: '新建会话' }))
  expect(screen.queryByRole('region', { name: '无法继续会话' })).toBeNull()
  const newBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(newBox.disabled).toBe(false)
  expect(screen.getByText('发送第一条消息')).toBeTruthy()
  expect(screen.getAllByText('laptop · alice · opencode-work').length).toBeGreaterThan(0)
  await user.type(newBox, '新会话草稿')

  await user.click(screen.getByRole('button', { name: /映射缺失的会话/ }))
  expect(await screen.findByText('映射缺失前的历史')).toBeTruthy()
  const missingBanner = await screen.findByRole('region', { name: '无法继续会话' })
  expect(
    within(missingBanner).getByText(
      '本地执行环境缺少该会话的原生上下文映射，无法继续此会话的原生上下文。',
    ),
  ).toBeTruthy()
  const missingBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(missingBox.disabled).toBe(true)
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  const archivedCard = screen.getByRole('article', { name: '权限审批' }) as HTMLElement
  expect(within(archivedCard).getByText('只读归档')).toBeTruthy()
  expect(
    within(archivedCard).getByText('该会话仅可只读查看，不能继续提交待办决定。'),
  ).toBeTruthy()
  expect(within(archivedCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(posts).toHaveLength(1)
  expect(replyWrites).toHaveLength(0)
})

test('web_two_browsers_converge_to_identical_history_and_interaction_state_after_disconnect', async () => {
  const session = makeSession('clw_ses_browsers', '双浏览器会话')
  const request = makeRequest('req_browsers_000001', session.id, '双浏览器会话')
  const initialEvents = [
    {
      request_id: request.request_id,
      seq: 1,
      event: {
        kind: 'tool',
        message_id: 'msg_browsers',
        tool_call_id: 'tool_browsers',
        name: 'read',
        state: 'succeeded',
      },
    },
    {
      request_id: request.request_id,
      seq: 2,
      event: { kind: 'text', message_id: 'msg_browsers', text: '共享历史回答' },
    },
  ]
  const initialDetail = detailPayload(session, {
    requests: [request],
    events: initialEvents,
    interactions: [
      permissionInteraction('per_shared', request.request_id, 'pending'),
      questionInteraction('frm_shared', request.request_id, 'pending'),
    ],
    latestSeq: 2,
    lastSeq: 2,
    hasMore: false,
  })
  const allEvents = [
    ...initialEvents,
    {
      request_id: request.request_id,
      seq: 3,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'permission',
        item_id: 'per_shared',
        state: 'applied',
        outcome: 'applied',
        decision: 'once',
      },
    },
    {
      request_id: request.request_id,
      seq: 4,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'question',
        item_id: 'frm_shared',
        state: 'expired',
        outcome: 'expired',
      },
    },
    {
      request_id: request.request_id,
      seq: 5,
      event: { kind: 'terminal', status: 'incomplete', error: 'needs_verification' },
    },
  ]
  const updatedSession = {
    ...session,
    needs_verification: true,
    verification_reason: 'buffer_truncated',
  }
  const serverDetail = {
    ...detailPayload(updatedSession, {
      requests: [request],
      events: allEvents,
      interactions: [
        permissionInteraction('per_shared', request.request_id, 'applied'),
        questionInteraction('frm_shared', request.request_id, 'expired', {
          outcome: 'expired',
        }),
      ],
      latestSeq: 5,
      lastSeq: 5,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  let serverUpdated = false
  const afterRequests: string[] = []
  const writeCalls: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (init?.method === 'POST') {
      writeCalls.push(url)
      return json(202, { session, request })
    }
    if (url === '/api/sessions') {
      return json(200, { sessions: [serverUpdated ? updatedSession : session] })
    }
    if (url === `/api/sessions/${session.id}`) {
      return json(200, serverUpdated ? serverDetail : initialDetail)
    }
    if (url.startsWith(`/api/sessions/${session.id}/events?after_seq=`)) {
      afterRequests.push(url)
      const parsed = new URL(url, 'https://example.invalid')
      const cursor = Number(parsed.searchParams.get('after_seq'))
      const events = allEvents.filter((item) => item.seq > cursor)
      return json(
        200,
        eventPage(events, { latestSeq: 5, lastSeq: 5, hasMore: false, nextCursor: null }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const browserA = render(<Chat {...baseProps} />)
  const browserB = render(<Chat {...baseProps} />)
  const containerA = browserA.container
  const containerB = browserB.container

  await user.click(
    await within(containerA).findByRole('button', { name: /双浏览器会话/ }),
  )
  await user.click(
    await within(containerB).findByRole('button', { name: /双浏览器会话/ }),
  )
  expect(await within(containerA).findByText('共享历史回答')).toBeTruthy()
  expect(await within(containerB).findByText('共享历史回答')).toBeTruthy()
  expect(within(containerA).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  expect(within(containerB).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  expect(within(containerA).getByRole('button', { name: '提交回答' })).toBeTruthy()
  expect(within(containerB).getByRole('button', { name: '提交回答' })).toBeTruthy()

  const boxA = within(containerA).getByRole('textbox', { name: '消息' })
  const boxB = within(containerB).getByRole('textbox', { name: '消息' })
  await user.type(boxA, 'A 草稿')
  await user.type(boxB, 'B 草稿')

  browserA.rerender(<Chat {...baseProps} connection="reconnecting" />)
  browserB.rerender(<Chat {...baseProps} connection="reconnecting" />)
  expect(
    within(containerA).getByText('实时连接已断开，恢复后再发送；历史与草稿会保留。'),
  ).toBeTruthy()
  expect(
    within(containerB).getByText('实时连接已断开，恢复后再发送；历史与草稿会保留。'),
  ).toBeTruthy()
  expect(
    (within(containerA).getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  expect(
    (within(containerB).getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  expect(writeCalls).toHaveLength(0)

  serverUpdated = true
  browserA.rerender(<Chat {...baseProps} connection="connected" />)
  await within(containerA).findByText('流已中断，结果待核对')
  const bannerA = within(containerA).getByRole('region', { name: '结果待核对' })
  await waitFor(() => expect(within(bannerA).getByText('待核对')).toBeTruthy())
  await waitFor(() => expect(within(containerA).getByText('已过期')).toBeTruthy())
  const permissionA = within(containerA).getByRole('article', {
    name: '权限审批',
  }) as HTMLElement
  expect(within(permissionA).getByText('已处理')).toBeTruthy()
  expect(permissionA.textContent).toContain('已确认：仅允许这一次。')
  expect(within(permissionA).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(containerA).queryByRole('button', { name: '提交回答' })).toBeNull()
  await waitFor(() =>
    expect(within(containerA).getByText('共享历史回答')).toBeTruthy(),
  )

  browserB.rerender(<Chat {...baseProps} connection="connected" />)
  await within(containerB).findByText('流已中断，结果待核对')
  const bannerB = within(containerB).getByRole('region', { name: '结果待核对' })
  await waitFor(() => expect(within(bannerB).getByText('待核对')).toBeTruthy())
  await waitFor(() => expect(within(containerB).getByText('已过期')).toBeTruthy())
  const permissionB = within(containerB).getByRole('article', {
    name: '权限审批',
  }) as HTMLElement
  expect(within(permissionB).getByText('已处理')).toBeTruthy()
  expect(permissionB.textContent).toContain('已确认：仅允许这一次。')
  expect(within(permissionB).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(containerB).queryByRole('button', { name: '提交回答' })).toBeNull()

  const historyA = within(containerA).getByRole('region', { name: '消息历史' }).textContent
  const historyB = within(containerB).getByRole('region', { name: '消息历史' }).textContent
  expect(historyA).toBe(historyB)
  expect(bannerA.textContent).toBe(bannerB.textContent)
  expect(bannerA.textContent).toContain('断线期间的事件缓存发生过截断，部分执行结果未能确认。')
  for (const container of [containerA, containerB]) {
    expect(within(container).getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
    expect(within(container).getAllByText('共享历史回答')).toHaveLength(1)
    expect(within(container).getAllByText('工具调用：read')).toHaveLength(1)
    expect(within(container).getAllByText('流已中断，结果待核对')).toHaveLength(1)
    const sessionButton = within(container).getByRole('button', { name: /双浏览器会话/ })
    expect(within(sessionButton).getByText('待核对')).toBeTruthy()
  }
  expect(
    (within(containerA).getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).value,
  ).toBe('A 草稿')
  expect(
    (within(containerB).getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).value,
  ).toBe('B 草稿')
  expect(afterRequests).toHaveLength(2)
  expect(
    afterRequests.filter(
      (url) => url === `/api/sessions/${session.id}/events?after_seq=2&limit=200`,
    ),
  ).toHaveLength(2)
  expect(writeCalls).toHaveLength(0)
})

test('web_verified_snapshot_replaces_conservative_needs_verification_terminal_and_clears_banner', async () => {
  const session = {
    ...makeSession('clw_ses_verified', '快照核对会话'),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
  }
  const request = makeRequest('req_verify_snapshot_1', session.id, '快照核对会话')
  const conservativeDetail = {
    ...detailPayload(session, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_verified', text: '已保存的部分回答' },
        },
        {
          request_id: request.request_id,
          seq: 2,
          event: { kind: 'terminal', status: 'incomplete', error: 'needs_verification' },
        },
      ],
      latestSeq: 2,
      lastSeq: 2,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  const verifiedSession = {
    ...session,
    needs_verification: false,
    verification_reason: null,
  }
  const verifiedDetail = {
    ...detailPayload(verifiedSession, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_verified', text: '已保存的部分回答' },
        },
        {
          request_id: request.request_id,
          seq: 3,
          event: { kind: 'terminal', status: 'succeeded', error: null },
        },
      ],
      latestSeq: 3,
      lastSeq: 3,
      hasMore: false,
    }),
    needs_verification: false,
    verification_reason: null,
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  let detailCalls = 0
  const posts: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (init?.method === 'POST') {
      posts.push(url)
      return json(202, {})
    }
    if (url === '/api/sessions') {
      return json(200, {
        sessions: [detailCalls === 0 ? session : verifiedSession],
      })
    }
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      return json(200, detailCalls === 1 ? conservativeDetail : verifiedDetail)
    }
    if (url === `/api/sessions/${session.id}/events?after_seq=2&limit=200`) {
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq: 3,
              event: { kind: 'terminal', status: 'succeeded', error: null },
            },
          ],
          { latestSeq: 3, lastSeq: 3, hasMore: false, nextCursor: null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /快照核对会话/ }))
  expect(await screen.findByRole('region', { name: '结果待核对' })).toBeTruthy()
  expect(screen.getByText('流已中断，结果待核对')).toBeTruthy()

  rerender(<Chat {...baseProps} chatResync={1} />)
  expect(await screen.findByText('已完成')).toBeTruthy()
  await waitFor(() =>
    expect(screen.queryByRole('region', { name: '结果待核对' })).toBeNull(),
  )
  expect(screen.queryByText('流已中断，结果待核对')).toBeNull()
  expect(screen.getAllByText('已保存的部分回答')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(
    screen.getByRole('article', { name: '一轮对话' }).getAttribute('data-state'),
  ).toBe('succeeded')
  expect(posts).toHaveLength(0)
})

test('web_archived_session_with_needs_verification_keeps_read_only_archive_guidance', async () => {
  const session = {
    ...makeSession('clw_ses_arch_verify', '归档待核对会话'),
    needs_verification: true,
    verification_reason: 'history_incomplete',
  }
  const request = makeRequest('req_arch_verify_0001', session.id, '归档待核对会话')
  const detail = {
    ...detailPayload(session, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_arch', text: '归档中的历史回答' },
        },
        {
          request_id: request.request_id,
          seq: 2,
          event: { kind: 'terminal', status: 'incomplete', error: 'needs_verification' },
        },
      ],
      latestSeq: 2,
      lastSeq: 2,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'history_incomplete',
    continuation_available: false,
    continuation_unavailable_reason: 'session_mapping_missing',
  }
  const posts: string[] = []
  const replies: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(url)
      return json(202, {})
    }
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, detail)
    if (url.includes('/interactions/')) {
      replies.push(url)
      return json(202, {})
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /归档待核对会话/ }))
  const archiveBanner = await screen.findByRole('region', { name: '无法继续会话' })
  const pendingBanner = await screen.findByRole('region', { name: '结果待核对' })
  expect(within(pendingBanner).getByText('待核对')).toBeTruthy()
  expect(
    within(pendingBanner).getByText('历史事件不完整，部分执行结果未能确认。'),
  ).toBeTruthy()
  expect(pendingBanner.textContent).toContain('当前会话为只读归档，请新建会话。')
  expect(pendingBanner.textContent).not.toContain('可显式手动重试原请求')
  expect(within(pendingBanner).queryByRole('button', { name: '核对最新状态' })).toBeNull()
  expect(screen.queryByRole('button', { name: /按原请求 ID/ })).toBeNull()
  expect(within(archiveBanner).getByRole('button', { name: '新建会话' })).toBeTruthy()
  expect(screen.getByText('归档中的历史回答')).toBeTruthy()
  const box = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(box.disabled).toBe(true)
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)
  expect(posts).toHaveLength(0)
  expect(replies).toHaveLength(0)
})

test('web_wss_verified_terminal_reconciles_needs_verification_without_manual_resync', async () => {
  const needsSession = {
    ...makeSession('clw_ses_wss_verify', '实时核实会话'),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
  }
  const verifiedSession = {
    ...needsSession,
    needs_verification: false,
    verification_reason: null,
  }
  const request = makeRequest('req_wss_verify_00001', needsSession.id, '实时核实会话')
  const conservativeDetail = {
    ...detailPayload(needsSession, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_wss_verify', text: '待核对历史回答' },
        },
        {
          request_id: request.request_id,
          seq: 2,
          event: { kind: 'terminal', status: 'incomplete', error: 'needs_verification' },
        },
      ],
      latestSeq: 2,
      lastSeq: 2,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'buffer_truncated',
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  const verifiedDetail = {
    ...detailPayload(verifiedSession, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_wss_verify', text: '待核对历史回答' },
        },
        {
          request_id: request.request_id,
          seq: 3,
          event: { kind: 'terminal', status: 'succeeded', error: null },
        },
      ],
      latestSeq: 3,
      lastSeq: 3,
      hasMore: false,
    }),
    needs_verification: false,
    verification_reason: null,
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  let serverVerified = false
  let detailCalls = 0
  let listCalls = 0
  const posts: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (init?.method === 'POST') {
      posts.push(url)
      return json(202, {})
    }
    if (url === '/api/sessions') {
      listCalls += 1
      return json(200, {
        sessions: [serverVerified ? verifiedSession : needsSession],
      })
    }
    if (url === `/api/sessions/${needsSession.id}`) {
      detailCalls += 1
      return json(200, serverVerified ? verifiedDetail : conservativeDetail)
    }
    if (url.startsWith(`/api/sessions/${needsSession.id}/events?after_seq=`)) {
      return json(
        200,
        eventPage(
          [
            {
              request_id: request.request_id,
              seq: 3,
              event: { kind: 'terminal', status: 'succeeded', error: null },
            },
          ],
          { latestSeq: 3, lastSeq: 3, hasMore: false, nextCursor: null },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...baseProps} />)
  await user.click(await screen.findByRole('button', { name: /实时核实会话/ }))
  expect(await screen.findByRole('region', { name: '结果待核对' })).toBeTruthy()
  expect(screen.getByText('流已中断，结果待核对')).toBeTruthy()
  const sessionButton = screen.getByRole('button', { name: /实时核实会话/ })
  expect(within(sessionButton).getByText('待核对')).toBeTruthy()
  expect(detailCalls).toBe(1)

  serverVerified = true
  rerender(
    <Chat
      {...baseProps}
      chatEvents={[
        {
          nonce: 1,
          data: {
            type: 'chat_event',
            session_id: needsSession.id,
            request_id: request.request_id,
            seq: 3,
            event: { kind: 'terminal', status: 'succeeded', error: null },
          },
        },
      ]}
    />,
  )
  expect(await screen.findByText('已完成')).toBeTruthy()
  await waitFor(() =>
    expect(screen.queryByRole('region', { name: '结果待核对' })).toBeNull(),
  )
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  await waitFor(() => expect(listCalls).toBeGreaterThanOrEqual(2))
  await waitFor(() =>
    expect(
      within(screen.getByRole('button', { name: /实时核实会话/ })).queryByText('待核对'),
    ).toBeNull(),
  )
  expect(screen.queryByText('流已中断，结果待核对')).toBeNull()
  expect(screen.queryByText('会话结果待核对')).toBeNull()
  expect(screen.getAllByText('待核对历史回答')).toHaveLength(1)
  expect(screen.getAllByRole('article', { name: '一轮对话' })).toHaveLength(1)
  expect(
    screen.getByRole('article', { name: '一轮对话' }).getAttribute('data-state'),
  ).toBe('succeeded')
  expect(posts).toHaveLength(0)
})

test('web_reconnect_rest_fallback_restores_directory_without_wss_snapshot', async () => {
  const FakeWebSocket = fakeWebSocketClass()
  vi.stubGlobal('WebSocket', FakeWebSocket)
  const offlineEnvironment = {
    id: 'env_rest_fallback',
    name: 'fallback-device',
    device_name: 'fallback-device',
    system_account: 'alice',
    status: 'offline',
    schedulable: false,
    connection_generation: null,
  }
  const onlineEnvironment = {
    ...offlineEnvironment,
    status: 'online',
    schedulable: true,
    connection_generation: 11,
  }
  let online = false
  let environmentCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      return json(200, { account: { username: 'alice' }, csrf_token: 'csrf-token-123' })
    }
    if (url === '/api/environments') {
      environmentCalls += 1
      return json(200, {
        environments: [online ? onlineEnvironment : offlineEnvironment],
      })
    }
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const firstSocket = FakeWebSocket.instances[0]!
  await act(async () => {
    firstSocket.open()
    firstSocket.serverMessage({
      type: 'directory',
      environments: [offlineEnvironment],
      invitations: [],
    })
  })
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  await waitFor(() => expect(environmentCalls).toBeGreaterThanOrEqual(1))

  act(() => firstSocket.serverClose(1006, ''))
  expect(await screen.findByText('实时连接已断开，正在重连…')).toBeTruthy()
  online = true
  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 4000 })
  const secondSocket = FakeWebSocket.instances[1]!
  // Reconnect without any WSS directory snapshot: only the REST fallback can
  // restore the directory.
  await act(async () => {
    secondSocket.open()
  })
  await waitFor(() => expect(environmentCalls).toBeGreaterThanOrEqual(2))
  await user.click(await screen.findByRole('button', { name: '环境与配对' }))
  const environmentId = await screen.findByText('env_rest_fallback')
  const row = environmentId.closest('li') as HTMLElement
  await waitFor(() => expect(within(row).getByText('在线')).toBeTruthy())
  expect(within(row).getByText('fallback-device')).toBeTruthy()
})

test('web_reconnect_rest_response_late_after_wss_snapshot_is_discarded', async () => {
  const FakeWebSocket = fakeWebSocketClass()
  vi.stubGlobal('WebSocket', FakeWebSocket)
  const offlineEnvironment = {
    id: 'env_epoch_initial',
    name: 'initial-device',
    device_name: 'initial-device',
    system_account: 'alice',
    status: 'offline',
    schedulable: false,
    connection_generation: null,
  }
  const wssEnvironment = {
    id: 'env_wss_source',
    name: 'wss-device',
    device_name: 'wss-device',
    system_account: 'alice',
    status: 'online',
    schedulable: true,
    connection_generation: 12,
  }
  const staleRestEnvironment = {
    id: 'env_rest_stale',
    name: 'rest-stale',
    device_name: 'rest-stale',
    system_account: 'alice',
    status: 'online',
    schedulable: true,
    connection_generation: 12,
  }
  const restGate = deferred<Response>()
  let environmentCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/auth/session') {
      return json(200, { account: { username: 'alice' }, csrf_token: 'csrf-token-123' })
    }
    if (url === '/api/environments') {
      environmentCalls += 1
      if (environmentCalls === 1) {
        return json(200, { environments: [offlineEnvironment] })
      }
      return restGate.promise
    }
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<App />)

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1))
  const firstSocket = FakeWebSocket.instances[0]!
  await act(async () => {
    firstSocket.open()
    firstSocket.serverMessage({
      type: 'directory',
      environments: [offlineEnvironment],
      invitations: [],
    })
  })
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  act(() => firstSocket.serverClose(1006, ''))
  expect(await screen.findByText('实时连接已断开，正在重连…')).toBeTruthy()

  await waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), { timeout: 4000 })
  const secondSocket = FakeWebSocket.instances[1]!
  await act(async () => {
    secondSocket.open()
  })
  // The reconnect REST refresh is now in flight; the WSS snapshot arrives
  // after it started and must win over the late REST response.
  await waitFor(() => expect(environmentCalls).toBeGreaterThanOrEqual(2))
  await act(async () => {
    secondSocket.serverMessage({
      type: 'directory',
      environments: [wssEnvironment],
      invitations: [],
    })
  })
  expect(await screen.findByText('实时连接正常')).toBeTruthy()
  expect(screen.getByText('env_wss_source')).toBeTruthy()

  await act(async () => {
    restGate.resolve(json(200, { environments: [staleRestEnvironment] }))
    await new Promise((resolve) => setTimeout(resolve, 10))
  })
  expect(screen.getByText('env_wss_source')).toBeTruthy()
  expect(screen.getByText('wss-device')).toBeTruthy()
  expect(screen.queryByText('env_rest_stale')).toBeNull()
  expect(screen.queryByText('rest-stale')).toBeNull()
})

test('web_continuation_lock_from_session_mismatch_unlocks_when_detail_available', async () => {
  const session = makeSession('clw_ses_unlock', '解锁会话')
  const request = makeRequest('req_unlock_first_0001', session.id, '解锁会话')
  const detailFields = (continuationAvailable: boolean) => ({
    ...detailPayload(session, {
      requests: [request],
      events: [
        {
          request_id: request.request_id,
          seq: 1,
          event: { kind: 'text', message_id: 'msg_unlock', text: '解锁前历史' },
        },
      ],
      latestSeq: 1,
      lastSeq: 1,
      hasMore: false,
    }),
    continuation_available: continuationAvailable,
    continuation_unavailable_reason: null,
  })
  const initialDetail = detailFields(true)
  const unlockedDetail = detailFields(true)
  const detailGate = deferred<Response>()
  let detailCalls = 0
  const posts: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      return json(409, { error: 'session_mismatch', state: 'failed' })
    }
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) {
      detailCalls += 1
      if (detailCalls === 1) return json(200, initialDetail)
      return detailGate.promise
    }
    if (url.includes('/interactions/')) {
      throw new Error('continuation lock must not reply to interactions: ' + url)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /解锁会话/ }))
  expect(await screen.findByText('解锁前历史')).toBeTruthy()
  const box = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  await user.type(box, '不会丢的草稿')
  const sendButton = screen.getByRole('button', { name: '发送' }) as HTMLButtonElement
  sendButton.focus()
  await user.click(sendButton)
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toMatchObject({
    session_id: session.id,
    text: '不会丢的草稿',
  })
  expect(await screen.findByRole('region', { name: '无法继续会话' })).toBeTruthy()
  expect(
    (screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).disabled,
  ).toBe(true)
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(true)

  await act(async () => {
    detailGate.resolve(json(200, unlockedDetail))
    await detailGate.promise
  })
  await waitFor(() =>
    expect(screen.queryByRole('region', { name: '无法继续会话' })).toBeNull(),
  )
  const restoredBox = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  expect(restoredBox.disabled).toBe(false)
  expect(restoredBox.value).toBe('不会丢的草稿')
  expect(
    (screen.getByRole('button', { name: '发送' }) as HTMLButtonElement).disabled,
  ).toBe(false)
  expect(detailCalls).toBeGreaterThanOrEqual(2)
  expect(posts).toHaveLength(1)
})

test('web_manual_request_retry_keeps_same_session_draft_retry_feedback', async () => {
  const session = {
    ...makeSession('clw_ses_keep_feedback', '保留反馈会话'),
    needs_verification: true,
    verification_reason: 'daemon_restarted',
  }
  const request = {
    ...makeRequest('req_keep_feedback_001', session.id, '原请求问题'),
    state: 'uncertain',
    error: 'server_restarted',
  }
  const detail = {
    ...detailPayload(session, {
      requests: [request],
      events: [],
      latestSeq: 0,
      lastSeq: 0,
      hasMore: false,
    }),
    needs_verification: true,
    verification_reason: 'daemon_restarted',
    continuation_available: true,
    continuation_unavailable_reason: null,
  }
  const posts: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      posts.push(body)
      if (posts.length === 1) {
        return json(503, { error: 'request_timeout', state: 'uncertain' })
      }
      return json(202, {
        session,
        request: {
          ...request,
          request_id: String(body.request_id),
          text: String(body.text),
          state: 'accepted',
          error: null,
        },
      })
    }
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === `/api/sessions/${session.id}`) return json(200, detail)
    if (url.includes('/interactions/')) {
      throw new Error('manual retry must not reply to interactions: ' + url)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...baseProps} />)

  await user.click(await screen.findByRole('button', { name: /保留反馈会话/ }))
  expect(await screen.findByRole('region', { name: '结果待核对' })).toBeTruthy()
  const box = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  await user.type(box, '草稿里的新问题')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  const composerRetry = await screen.findByRole('button', { name: '重试提交' })
  expect(box.value).toBe('草稿里的新问题')
  expect(screen.getByText(/草稿未变，重试将复用请求 ID/)).toBeTruthy()

  const requestRetry = screen.getByRole('button', { name: '按原请求 ID 重试' })
  await user.click(requestRetry)
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]).toEqual({
    request_id: request.request_id,
    session_id: session.id,
    connection_generation: 7,
    text: request.text,
  })
  await waitFor(() =>
    expect(screen.getByRole('button', { name: '重试提交' })).toBe(composerRetry),
  )
  expect(
    (screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement).value,
  ).toBe('草稿里的新问题')
  expect(posts).toHaveLength(2)
})

async function openMobileChat(uncertain = false) {
  const Socket = fakeWebSocketClass()
  vi.stubGlobal('WebSocket', Socket)
  const session = makeSession('clw_ses_recovery', '手机会话')
  const request = makeRequest('req_mobile_0000001', session.id, '检查运行情况')
  const detail = detailPayload(session, {
    requests: uncertain ? [request, { ...makeRequest('req_uncertain_001', session.id, '待核对请求'), state: 'uncertain' }] : [request],
    activeRequestId: request.request_id,
    interactions: [permissionInteraction('notes', request.request_id)],
  })
  const login = { account: { username: 'alice' }, csrf_token: baseProps.csrfToken }
  const other = makeSession('clw_ses_other', '另一会话')
  const gates = new Map<string, Promise<Response>>()
  const reads: string[] = []
  const writes: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (init?.method === 'POST') {
      writes.push(url)
      return json(409, {})
    }
    reads.push(url)
    if (url === '/api/session-activity') return json(200, { items: [] })
    const gate = gates.get(url)
    if (gate) return gate
    if (url === '/api/auth/session') return json(200, login)
    if (url === '/api/environments') {
      return json(200, { environments: [{ ...environments[0], name: 'laptop', schedulable: true }] })
    }
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/sessions') return json(200, { sessions: [session, other] })
    if (url === '/api/sessions/' + session.id) return json(200, detail)
    if (url.includes('/events?')) return json(200, { ...detail, session_id: session.id })
    throw new Error('Unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<App />)
  await waitFor(() => expect(Socket.instances).toHaveLength(1))
  act(() => Socket.instances[0]!.open())
  await user.click(await screen.findByRole('button', { name: /手机会话/ }))
  await screen.findByText('待审批')
  const box = screen.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement
  await user.type(box, '未发草稿')
  reads.length = 0
  return { gates, other, user, box, reads, writes, detail, login, fetchMock, Socket }
}

function resumePage() {
  window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }))
  document.dispatchEvent(new Event('visibilitychange'))
}

test('foreground_reconciles_once', async () => {
  const { reads, writes, box, detail } = await openMobileChat()
  act(() => window.dispatchEvent(new Event('pagehide')))
  detail.interactions = [permissionInteraction('notes', detail.requests[0]!.request_id, 'applied')]
  await act(async () => resumePage())
  expect(reads).toEqual([
    '/api/auth/session',
    '/api/environments',
    '/api/sessions/clw_ses_recovery',
    '/api/sessions/clw_ses_recovery/events?after_seq=0&limit=200',
    '/api/session-activity',
  ])
  expect(screen.getByText('已处理')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(box.value).toBe('未发草稿')
  expect(document.activeElement).toBe(box)
  expect(writes).toEqual([])
})

test('ime_enter_not_sent', async () => {
  const { writes, box, login, fetchMock } = await openMobileChat()
  const check = deferred<Response>()
  fetchMock.mockReturnValueOnce(check.promise)
  fireEvent.compositionStart(box)
  fireEvent.keyDown(box, { key: 'Enter' })
  act(resumePage)
  fireEvent.keyDown(box, { key: 'Enter', isComposing: true })
  fireEvent.compositionEnd(box)
  fireEvent.keyDown(box, { key: 'Enter', keyCode: 229 })
  expect(writes).toEqual([])
  expect(screen.getByText(/正在核对登录/)).toBeTruthy()
  for (const name of ['发送', '仅允许这一次', '拒绝', '停止']) {
    expect(screen.getByRole('button', { name })).toHaveProperty('disabled', true)
  }
  fireEvent.keyDown(box, { key: 'Enter' })
  await act(async () => check.resolve(json(200, login)))
  expect(writes).toEqual([])
  expect(box.value).toBe('未发草稿')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
})

test('stale_reply_after_switch', async () => {
  const { user, gates, reads, other, writes, box } = await openMobileChat()
  const first = deferred<Response>()
  const second = deferred<Response>()
  gates.set('/api/sessions/clw_ses_recovery', first.promise)
  gates.set('/api/sessions/' + other.id, second.promise)
  await act(async () => resumePage())
  expect(reads.at(-1)).toBe('/api/sessions/clw_ses_recovery')
  await user.click(screen.getByRole('button', { name: /另一会话/ }))
  expect(reads.filter((url) => url === '/api/auth/session')).toHaveLength(2)
  expect(box.value).toBe('')
  await user.type(box, '另一份草稿')
  await act(async () => first.resolve(json(401, {})))
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  await act(async () => second.resolve(json(200, detailPayload(other))))
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(box.value).toBe('另一份草稿')
  expect(screen.queryByText('待审批')).toBeNull()
  gates.clear()
  await user.click(screen.getByRole('button', { name: /手机会话/ }))
  expect(box.value).toBe('未发草稿')
  expect(writes).toEqual([])
})

test.each(['expired', 'different account', 'new login'])('expired_login_clears_drafts (%s)', async (reason) => {
  const { fetchMock, user, box, login, reads } = await openMobileChat()
  const post = deferred<Response>()
  fetchMock.mockReturnValueOnce(post.promise)
  await user.click(screen.getByRole('button', { name: '发送' }))
  const changedLogin = { ...login, account: { username: reason === 'different account' ? 'bob' : 'alice' }, csrf_token: 'another-login' }
  fetchMock.mockResolvedValueOnce(reason === 'expired' ? json(401, {}) : json(200, changedLogin))
  await act(async () => resumePage())
  expect(screen.getByText('登录已失效，请重新登录')).toBeTruthy()
  expect(box.isConnected).toBe(false)
  expect(reads).toEqual([])
  fetchMock.mockResolvedValueOnce(json(200, changedLogin))
  await user.click(screen.getByRole('button', { name: '登录' }))
  await user.click(await screen.findByRole('button', { name: /手机会话/ }))
  await act(async () => post.resolve(json(401, {})))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
})

test('offline and WSS reconnect share the foreground check and keep offline targets read-only', async () => {
  const { user, Socket, reads, writes, box, gates } = await openMobileChat()
  const permission = screen.getByRole('button', { name: '仅允许这一次' })
  act(() => window.dispatchEvent(new Event('offline')))
  expect(permission).toHaveProperty('disabled', true)
  act(() => Socket.instances[0]!.serverClose(1006, ''))
  await waitFor(() => expect(Socket.instances).toHaveLength(2), { timeout: 3000 })
  const check = deferred<Response>()
  gates.set('/api/environments', check.promise)
  await act(async () => {
    window.dispatchEvent(new Event('online'))
    resumePage()
    Socket.instances[1]!.open()
  })
  expect(reads).toEqual(['/api/auth/session', '/api/environments'])
  await user.click(permission)
  await act(async () => check.resolve(json(200, {
    environments: [{ ...environments[0], name: 'laptop', status: 'offline', connection_generation: null }],
  })))
  expect(screen.queryByText(/正在核对登录/)).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(screen.getByRole('button', { name: '停止' })).toHaveProperty('disabled', true)
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(box.value).toBe('未发草稿')
  expect(writes).toEqual([])
})

test.each(['session', 'detail', 'cursor gap', 'event read'])('recovery stays read-only until retry after %s failure', async (failure) => {
  const { gates, user, reads, writes, box } = await openMobileChat()
  const events = '/api/sessions/clw_ses_recovery/events?after_seq=0&limit=200'
  if (failure === 'session') gates.set('/api/auth/session', Promise.resolve(json(503, {})))
  if (failure === 'detail') gates.set('/api/sessions/clw_ses_recovery', Promise.resolve(json(503, {})))
  if (failure === 'event read') gates.set(events, Promise.resolve(json(503, {})))
  if (failure === 'cursor gap') {
    gates.set(events, Promise.resolve(json(200, eventPage([], {
      latestSeq: 2, lastSeq: 2, hasMore: false, nextCursor: null,
    }))))
  }
  await act(async () => resumePage())
  expect(screen.getByText(/可能已过期/)).toBeTruthy()
  if (failure !== 'cursor gap') expect(screen.getByText(/登录、目录或会话读取失败/)).toBeTruthy()
  expect(screen.getByText('检查运行情况')).toBeTruthy()
  expect(box.value).toBe('未发草稿')
  for (const name of ['仅允许这一次', '停止', '发送']) {
    expect(screen.getByRole('button', { name })).toHaveProperty('disabled', true)
  }
  gates.clear()
  reads.length = 0
  await user.click(screen.getByRole('button', { name: '重新核对' }))
  expect(reads.slice(-2)).toEqual([events, '/api/session-activity'])
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(writes).toEqual([])
})

test('changes during a snapshot coalesce into one final read without reopening approval', async () => {
  const { Socket, gates, detail, reads, writes } = await openMobileChat()
  const first = deferred<Response>()
  const url = '/api/sessions/clw_ses_recovery'
  gates.set(url, first.promise)
  await act(async () => resumePage())
  const event = {
    type: 'chat_event',
    session_id: detail.session.id,
    request_id: detail.requests[0]!.request_id,
    seq: 1,
    event: { kind: 'interaction_resolved', interaction_kind: 'permission', item_id: 'notes', state: 'applied', outcome: 'applied', decision: 'once' },
  }
  await act(async () => {
    Socket.instances[0]!.serverMessage(event)
    Socket.instances[0]!.serverMessage({ type: 'chat_resync' })
    resumePage()
  })
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  const last = deferred<Response>()
  gates.set(url, last.promise)
  await act(async () => first.resolve(json(200, detail)))
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  await act(async () => last.resolve(json(200, detail)))
  expect(reads.filter((path) => path === url)).toHaveLength(2)
  expect(reads.filter((path) => path === '/api/auth/session')).toHaveLength(1)
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(writes).toEqual([])
})

test('a new connection generation permits fresh chat but not a stale permission', async () => {
  const { gates, writes } = await openMobileChat()
  gates.set('/api/environments', Promise.resolve(json(200, {
    environments: [{ ...environments[0], name: 'laptop', connection_generation: 8 }],
  })))
  await act(async () => resumePage())
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(screen.getByRole('button', { name: '仅允许这一次' })).toHaveProperty('disabled', true)
  expect(writes).toEqual([])
})

test('reselecting the same session discards an older check even if it returns 401', async () => {
  const { user, gates, reads, box } = await openMobileChat()
  const old = deferred<Response>()
  gates.set('/api/auth/session', old.promise)
  await act(async () => resumePage())
  gates.clear()
  await user.click(screen.getByRole('button', { name: /手机会话/ }))
  expect(reads.filter((url) => url === '/api/auth/session')).toHaveLength(2)
  await act(async () => old.resolve(json(401, {})))
  expect(screen.getByRole('textbox', { name: '消息' })).toBe(box)
  expect(box.value).toBe('未发草稿')
})

test('with no selected session only identity, directory and activity are rechecked', async () => {
  const { user, reads, writes, box } = await openMobileChat()
  await user.click(screen.getByRole('button', { name: '新会话' }))
  await user.type(box, '新会话输入')
  reads.length = 0
  await act(async () => resumePage())
  expect(reads).toEqual(['/api/auth/session', '/api/environments', '/api/session-activity'])
  expect(box.value).toBe('新会话输入')
  expect(writes).toEqual([])
})

test('an explicit WSS gap only reads and never replays an uncertain request', async () => {
  const { user, Socket, gates, reads, writes, login } = await openMobileChat(true)
  const check = deferred<Response>()
  gates.set('/api/auth/session', check.promise)
  const retry = screen.getByRole('button', { name: '按原请求 ID 重试' })
  act(() => Socket.instances[0]!.serverMessage({ type: 'chat_resync' }))
  expect(retry).toHaveProperty('disabled', true)
  await user.click(retry)
  expect(reads).toEqual(['/api/auth/session'])
  await act(async () => check.resolve(json(200, login)))
  expect(retry).toHaveProperty('disabled', false)
  expect(writes).toEqual([])
})

test.each(['foreground', 'failed handshake'])('login changes during WSS reconnect on %s', async (trigger) => {
  const { Socket, gates, box, writes } = await openMobileChat()
  act(() => Socket.instances[0]!.serverClose(1006, ''))
  gates.set('/api/auth/session', Promise.resolve(json(200, {
    account: { username: trigger === 'foreground' ? 'bob' : 'alice' },
    csrf_token: 'new-login',
  })))
  if (trigger === 'foreground') {
    await act(async () => resumePage())
  } else {
    await waitFor(() => expect(Socket.instances).toHaveLength(2), { timeout: 3000 })
    act(() => Socket.instances[1]!.serverClose(1006, ''))
  }
  await waitFor(() => expect(box.isConnected).toBe(false), { timeout: 1800 })
  expect(screen.getByText('登录已失效，请重新登录')).toBeTruthy()
  expect(Socket.instances).toHaveLength(trigger === 'foreground' ? 1 : 2)
  expect(writes).toEqual([])
})

test('a live event ahead of the cursor holds approval until the missing decision is read', async () => {
  const { Socket, gates, detail, reads, writes, user } = await openMobileChat()
  const first = deferred<Response>()
  const events = '/api/sessions/clw_ses_recovery/events?after_seq='
  const requestId = detail.requests[0]!.request_id
  const text = {
    request_id: requestId,
    seq: 3,
    event: { kind: 'text', message_id: 'msg3', text: '第三条事件' },
  }
  gates.set(events + '0&limit=200', first.promise)
  await act(async () => resumePage())
  expect(reads.at(-1)).toBe(events + '0&limit=200')
  await act(async () => {
    Socket.instances[0]!.serverMessage({ type: 'chat_event', session_id: detail.session.id, ...text })
  })
  expect(screen.getByText('第三条事件')).toBeTruthy()
  const lag = { latestSeq: 1, lastSeq: 1, hasMore: false, nextCursor: null }
  gates.set(events + '1&limit=200', Promise.resolve(json(200, eventPage([], { ...lag, lastSeq: 0 }))))
  await act(async () => first.resolve(json(200, eventPage([
    { request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } },
  ], lag))))
  expect(screen.getByRole('button', { name: '仅允许这一次' })).toHaveProperty('disabled', true)
  expect(screen.getByText(/会话事件尚未补齐，请重新核对/)).toBeTruthy()
  expect(screen.queryByText(/读取失败/)).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '未发草稿')
  expect(reads.filter((url) => url.startsWith(events))).toEqual([
    events + '0&limit=200', events + '1&limit=200',
  ])
  const decision = {
    request_id: requestId,
    seq: 2,
    event: { kind: 'interaction_resolved', interaction_kind: 'permission', item_id: 'notes', state: 'applied', outcome: 'applied', decision: 'once' },
  }
  gates.set(events + '1&limit=200', Promise.resolve(json(200, eventPage(
    [decision, text], { ...lag, latestSeq: 3, lastSeq: 3 },
  ))))
  await user.click(screen.getByRole('button', { name: '重新核对' }))
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.getByText('已处理')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(writes).toEqual([])
})

test('offline reselect stays read-only until the online check completes even with an open WSS', async () => {
  const { user, reads, writes, box, gates, login } = await openMobileChat()
  const approve = screen.getByRole('button', { name: '仅允许这一次' })
  act(() => window.dispatchEvent(new Event('offline')))
  await user.click(screen.getByRole('button', { name: /手机会话/ }))
  await act(async () => resumePage())
  await user.type(box, '离线编辑')
  expect(approve).toHaveProperty('disabled', true)
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(reads).toEqual([])
  const check = deferred<Response>()
  gates.set('/api/auth/session', check.promise)
  act(() => window.dispatchEvent(new Event('online')))
  expect(approve).toHaveProperty('disabled', true)
  await act(async () => check.resolve(json(200, login)))
  expect(approve).toHaveProperty('disabled', false)
  expect(box.value).toBe('未发草稿离线编辑')
  expect(writes).toEqual([])
})

test('a verified login alone keeps writes blocked during WSS reconnect', async () => {
  const { Socket, reads, writes, box } = await openMobileChat()
  act(() => Socket.instances[0]!.serverClose(1006, ''))
  await act(async () => resumePage())
  expect(reads.filter((url) => url === '/api/auth/session')).toHaveLength(1)
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(screen.getByRole('button', { name: '仅允许这一次' })).toHaveProperty('disabled', true)
  expect(box.value).toBe('未发草稿')
  expect(writes).toEqual([])
})

test.each([
  ['/api/auth/session', false],
  ['/api/environments', false],
  ['/api/sessions/clw_ses_recovery', true],
] as const)('回前台 %s 失败，仅登录与环境均核对通过后恢复活动读取，详情写入保持暂停', async (url, verified) => {
  const { gates, Socket, reads, other, box, writes } = await openMobileChat()
  gates.set(url, Promise.resolve(json(500, {})))
  vi.useFakeTimers()
  try {
    await act(async () => resumePage())
    const activities = () => reads.filter((path) => path === '/api/session-activity').length
    expect(activities()).toBe(verified ? 1 : 0)
    await act(async () => Socket.instances[0]!.serverMessage({
      type: 'chat_event', session_id: other.id, request_id: 'other_request', seq: 1,
      event: { kind: 'status', status: 'running' },
    }))
    expect(activities()).toBe(verified ? 2 : 0)
    await act(async () => vi.advanceTimersByTimeAsync(15_000))
    expect(activities()).toBe(verified ? 3 : 0)
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
    expect(box.value).toBe('未发草稿')
    expect(writes).toEqual([])
  } finally {
    vi.useRealTimers()
  }
})

test('开发任务按登录与会话绑定展示，断线及换号后丢弃旧结果', async () => {
  const Socket = fakeWebSocketClass()
  vi.stubGlobal('WebSocket', Socket)
  const trial = { repo: 'demo/client', revision: 'trial', binding: true }
  const account = { username: 'alice', ticket_trial: trial }
  const root = makeSession('root', '绑定会话')
  const detail = detailPayload(root, { requests: [makeRequest('request', root.id, '原对话内容')] })
  const task = {
    session_id: root.id, environment_id: root.environment_id, system_account: root.system_account,
    instance_id: root.instance_id, directory: root.canonical_directory, generation: 7,
    number: 42, branch: 'feat/42', head: 'c'.repeat(40), tree: 'a'.repeat(40),
    step: 'implement', phase: 'waiting', next: 'user', needs_review: false,
  }
  const reads = vi.fn(async (init: RequestInit) => json(200, { ...JSON.parse(String(init.body)), task }))
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    if (url === '/api/auth/session') return json(200, { account, csrf_token: baseProps.csrfToken })
    if (url === '/api/environments') return json(200, { environments: [{ ...environments[0], name: 'laptop', schedulable: true }] })
    if (url === '/api/pairing') return json(200, { invitations: [] })
    if (url === '/api/sessions') return json(200, { sessions: [makeSession('peer', '普通聊天'), root] })
    if (url === '/api/session-activity') return json(200, { items: [] })
    if (url === '/api/sessions/root') return json(200, detail)
    if (url === '/api/github/binding') return reads(init)
    throw new Error('Unexpected request ' + url)
  })
  render(<App />)
  await screen.findByText('普通聊天')
  act(() => Socket.instances[0]!.open())
  const panel = within(await screen.findByRole('region', { name: '开发任务' }))
  await panel.findByText('demo/client #42')
  expect(panel.getByText('下一步 · 本人')).toBeTruthy()
  fireEvent.click(panel.getByText('运行环境、工作树与版本'))
  expect(panel.getByText('feat/42')).toBeTruthy()
  expect(panel.getByText(task.head)).toBeTruthy()
  expect(panel.getByText(/laptop/)).toBeTruthy()
  expect(JSON.parse(String(reads.mock.calls[0]![0].body))).toEqual({
    action: 'overview', repo: trial.repo, revision: trial.revision, request_id: expect.any(String),
  })
  fireEvent.click(panel.getByRole('button', { name: '返回原会话' }))
  await screen.findByText('原对话内容')
  task.phase = 'unrecognized'
  fireEvent.click(panel.getByRole('button', { name: '刷新开发任务' }))
  await panel.findByText(/阶段未核实/)
  expect(panel.queryByText('下一步 · 本人')).toBeNull()
  task.session_id = 'missing'
  fireEvent.click(panel.getByRole('button', { name: '刷新开发任务' }))
  await panel.findByRole('alert')
  expect(panel.queryByText('feat/42')).toBeNull()
  expect(panel.queryByText('返回原会话')).toBeNull()
  task.session_id = root.id
  task.phase = 'waiting'
  fireEvent.click(panel.getByRole('button', { name: '刷新开发任务' }))
  await panel.findByText('feat/42')
  fireEvent(window, new Event('offline'))
  expect(screen.queryByText('feat/42')).toBeNull()
  expect(screen.queryByText('返回原会话')).toBeNull()
  fireEvent(window, new Event('online'))
  await screen.findByText('feat/42')
  fireEvent(window, new Event('blur'))
  expect(screen.queryByText('feat/42')).toBeNull()
  account.username = 'bob'
  fireEvent(window, new Event('focus'))
  await screen.findByText('登录已失效，请重新登录')
  expect(screen.queryByText('feat/42')).toBeNull()
  expect(reads).toHaveBeenCalledTimes(5)
})
