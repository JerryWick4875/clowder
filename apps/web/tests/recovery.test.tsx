import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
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

function makeRequest(id: string, sessionId: string, text: string) {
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
