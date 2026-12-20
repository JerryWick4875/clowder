import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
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

const sessionA = {
  id: 'clw_ses_a',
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
  updated_at: 100,
  first_message: '需要审批与回答',
}

const sessionB = {
  ...sessionA,
  id: 'clw_ses_b',
  first_message: '另一个会话',
}

const requestA = {
  request_id: 'req_a_interaction_001',
  session_id: 'clw_ses_a',
  text: '请处理文件并选择部署选项',
  state: 'accepted',
  error: null,
  created_at: 1,
  updated_at: 100,
}

const requestB = {
  request_id: 'req_b_interaction_001',
  session_id: 'clw_ses_b',
  text: '乙会话的问题',
  state: 'accepted',
  error: null,
  created_at: 1,
  updated_at: 100,
}

function permissionInteraction(overrides: Record<string, unknown> = {}) {
  return {
    interaction_id: 'permission:per_1',
    request_id: requestA.request_id,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'permission',
    item_id: 'per_1',
    state: 'pending',
    spec: {
      kind: 'permission',
      permission_id: 'per_1',
      action: 'write',
      resources: [
        {
          raw: 'notes.txt',
          resolved: '/work/project/notes.txt',
          outside_workspace: false,
        },
        { raw: '../secret.txt', outside_workspace: true },
      ],
      message: '写入 notes.txt 并更新配置',
      source_tool: 'call_write_1',
      working_directory: '/work/project',
      options: ['once', 'reject'],
    },
    decision: null,
    answer_summary: null,
    outcome: null,
    created_at: 100,
    updated_at: 100,
    ...overrides,
  }
}

function questionInteraction(overrides: Record<string, unknown> = {}) {
  return {
    interaction_id: 'question:frm_1',
    request_id: requestA.request_id,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'question',
    item_id: 'frm_1',
    state: 'pending',
    spec: {
      kind: 'question',
      form_id: 'frm_1',
      title: '请选择部署选项',
      description: '仅用于本次演示部署',
      cancellable: true,
      unsupported: false,
      fields: [
        {
          key: 'env',
          kind: 'string',
          title: '环境',
          description: '选择部署环境',
          required: true,
          custom: false,
          options: [
            { value: 'staging', label: '预发布', description: '内部测试环境' },
            { value: 'prod', label: '生产' },
          ],
        },
        {
          key: 'note',
          kind: 'string',
          title: '备注',
          required: true,
          custom: true,
          options: [],
        },
        {
          key: 'regions',
          kind: 'multiselect',
          title: '区域',
          required: true,
          custom: false,
          options: [
            { value: 'sh', label: '上海' },
            { value: 'bj', label: '北京' },
          ],
        },
      ],
    },
    decision: null,
    answer_summary: null,
    outcome: null,
    created_at: 101,
    updated_at: 101,
    ...overrides,
  }
}

function detailA(
  interactions: unknown[],
  extra: Record<string, unknown> = {},
) {
  return {
    session: sessionA,
    requests: [requestA],
    events: [
      {
        request_id: requestA.request_id,
        seq: 1,
        event: {
          kind: 'permission',
          permission_id: 'per_1',
          action: 'write',
          resources: [
            {
              raw: 'notes.txt',
              resolved: '/work/project/notes.txt',
              outside_workspace: false,
            },
            { raw: '../secret.txt', outside_workspace: true },
          ],
          message: '写入 notes.txt 并更新配置',
          source_tool: 'call_write_1',
          working_directory: '/work/project',
          options: ['once', 'reject'],
        },
        created_at: 100,
      },
    ],
    interactions,
    latest_seq: 1,
    pending_interaction_count: interactions.filter((item) => {
      const state = (item as { state?: string }).state
      return state === 'pending' || state === 'claimed' || state === 'uncertain'
    }).length,
    target_capabilities: { interactions: ['permission', 'question'] },
    ...extra,
  }
}

const props = {
  environments,
  csrfToken: 'csrf-token-123',
  connection: 'connected' as const,
  target,
  chatEvents: [] as ChatEventMessage[],
  chatResync: 0,
  onSessionExpired: vi.fn(),
}

test('web_interaction_renders_permission_and_form_origin_scope_location_and_supported_options_only', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, detailA([permissionInteraction(), questionInteraction()]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))

  const permissionCard = await screen.findByRole('article', { name: '权限审批' })
  expect(within(permissionCard).getByText('写入 notes.txt 并更新配置')).toBeTruthy()
  expect(within(permissionCard).getByText('写入文件')).toBeTruthy()
  expect(within(permissionCard).getByText('write')).toBeTruthy()
  expect(within(permissionCard).getByText('call_write_1')).toBeTruthy()
  expect(within(permissionCard).getByText('notes.txt')).toBeTruthy()
  expect(within(permissionCard).getByText('/work/project/notes.txt')).toBeTruthy()
  expect(within(permissionCard).getByText('../secret.txt')).toBeTruthy()
  expect(within(permissionCard).getByText('超出工作目录')).toBeTruthy()
  expect(within(permissionCard).getByText('作用范围')).toBeTruthy()
  expect(within(permissionCard).getByText('执行位置')).toBeTruthy()
  expect(within(permissionCard).getByText('设备：laptop')).toBeTruthy()
  expect(within(permissionCard).getByText('系统账号：alice')).toBeTruthy()
  expect(within(permissionCard).getByText('实例：opencode-work')).toBeTruthy()
  expect(within(permissionCard).getByText('/work/project')).toBeTruthy()
  expect(within(permissionCard).getByText(/尚未处理.*等待你的审批/)).toBeTruthy()
  expect(within(permissionCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  expect(within(permissionCard).getByRole('button', { name: '拒绝' })).toBeTruthy()
  expect(within(permissionCard).queryByRole('button', { name: /始终|always/i })).toBeNull()

  const questionCard = await screen.findByRole('article', { name: '提问' })
  expect(within(questionCard).getByText('请选择部署选项')).toBeTruthy()
  expect(within(questionCard).getByText('仅用于本次演示部署')).toBeTruthy()
  expect(within(questionCard).getByText('环境')).toBeTruthy()
  expect(within(questionCard).getByText('选择部署环境')).toBeTruthy()
  expect(within(questionCard).getByText('预发布')).toBeTruthy()
  expect(within(questionCard).getByText('内部测试环境')).toBeTruthy()
  expect(within(questionCard).getByText('生产')).toBeTruthy()
  expect(within(questionCard).getByLabelText('备注')).toBeTruthy()
  expect(within(questionCard).getByText('区域')).toBeTruthy()
  expect(within(questionCard).getByRole('checkbox', { name: '上海' })).toBeTruthy()
  expect(within(questionCard).getByRole('checkbox', { name: '北京' })).toBeTruthy()
  expect(within(questionCard).getByRole('button', { name: '提交回答' })).toBeTruthy()
  expect(within(questionCard).getByRole('button', { name: '取消提问' })).toBeTruthy()
  expect(within(questionCard).getByText(/尚未处理.*等待你的回答/)).toBeTruthy()
  expect(within(questionCard).queryByRole('button', { name: /始终|always/i })).toBeNull()

  expect(screen.queryByText('运行中')).toBeNull()
  expect(screen.getByText('等待处理')).toBeTruthy()
})

test('web_interaction_renders_command_permission_action_as_execute_command', async () => {
  const commandPermission = permissionInteraction({
    interaction_id: 'permission:per_command',
    item_id: 'per_command',
    spec: {
      kind: 'permission',
      permission_id: 'per_command',
      action: 'command',
      resources: [{ raw: 'uname -a' }],
      message: '运行 shell 命令',
      source_tool: 'shell',
      working_directory: '/work/project',
      options: ['once', 'reject'],
    },
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(
        200,
        detailA([commandPermission], {
          events: [
            {
              request_id: requestA.request_id,
              seq: 1,
              event: {
                kind: 'permission',
                permission_id: 'per_command',
                action: 'command',
                resources: [{ raw: 'uname -a' }],
                message: '运行 shell 命令',
                source_tool: 'shell',
                working_directory: '/work/project',
                options: ['once', 'reject'],
              },
              created_at: 100,
            },
          ],
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))

  const permissionCard = await screen.findByRole('article', { name: '权限审批' })
  expect(within(permissionCard).getByText('执行命令')).toBeTruthy()
  expect(within(permissionCard).getByText('command')).toBeTruthy()
  expect(within(permissionCard).getByText('shell')).toBeTruthy()
  expect(within(permissionCard).queryByText('未分类操作')).toBeNull()
  expect(within(permissionCard).queryByText('unknown')).toBeNull()
})

test('web_interaction_submits_allow_deny_and_form_answer_and_disables_duplicate_clicks', async () => {
  const posts: {
    url: string
    method: string
    credentials: RequestCredentials | undefined
    csrf: string | null
    body: unknown
  }[] = []
  const firstGate = deferred<Response>()
  const answerGate = deferred<Response>()
  let posted = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA] })
    }
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(
        200,
        detailA([
          permissionInteraction(),
          permissionInteraction({
            interaction_id: 'permission:per_2',
            item_id: 'per_2',
            spec: {
              kind: 'permission',
              permission_id: 'per_2',
              action: 'delete',
              resources: [{ raw: 'old.log', resolved: '/work/project/old.log' }],
              message: '删除旧日志',
              working_directory: '/work/project',
              options: ['once', 'reject'],
            },
          }),
          questionInteraction(),
        ]),
      )
    }
    if (url.includes('/api/sessions/clw_ses_a/interactions/') && init?.method === 'POST') {
      posted += 1
      const body = JSON.parse(String(init.body)) as { decision?: string }
      posts.push({
        url,
        method: init.method,
        credentials: init.credentials,
        csrf: new Headers(init.headers).get('X-CSRF-Token'),
        body,
      })
      if (body.decision === 'once' && posts.length === 1) return firstGate.promise
      if (body.decision === 'reply' && posts.filter((item) => (item.body as { decision?: string }).decision === 'reply').length === 1) {
        return answerGate.promise
      }
      return json(202, { state: 'claimed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))

  const allowCard = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const allowButton = within(allowCard).getByRole('button', { name: '仅允许这一次' })
  await user.dblClick(allowButton)
  await user.click(allowButton)
  expect(allowButton).toHaveProperty('disabled', true)
  expect(allowButton.getAttribute('aria-busy')).toBe('true')
  expect(posts).toHaveLength(1)
  expect(posts[0]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/permission%3Aper_1/reply',
    method: 'POST',
    credentials: 'same-origin',
    csrf: 'csrf-token-123',
    body: { decision: 'once' },
  })
  firstGate.resolve(json(202, { state: 'claimed' }))
  await within(allowCard).findByText('已提交，等待确认')
  expect(within(allowCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(allowCard).getByText(/已提交「仅允许这一次」/)).toBeTruthy()
  expect(posted).toBe(1)

  const denyCard = (await screen.findByText('删除旧日志')).closest('article') as HTMLElement
  await user.type(within(denyCard).getByLabelText('拒绝说明（可选）'), ' 暂不删除 ')
  await user.click(within(denyCard).getByRole('button', { name: '拒绝' }))
  await within(denyCard).findByText('已提交，等待确认')
  expect(posts).toHaveLength(2)
  expect(posts[1]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/permission%3Aper_2/reply',
    method: 'POST',
    credentials: 'same-origin',
    csrf: 'csrf-token-123',
    body: { decision: 'reject', message: '暂不删除' },
  })

  const questionCard = (await screen.findByText('请选择部署选项')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(questionCard).getByRole('radio', { name: '预发布' }))
  await user.type(within(questionCard).getByLabelText('备注'), '请使用测试数据库')
  await user.click(within(questionCard).getByRole('checkbox', { name: '上海' }))
  const replyButton = within(questionCard).getByRole('button', { name: '提交回答' })
  await user.dblClick(replyButton)
  await user.click(replyButton)
  expect(replyButton).toHaveProperty('disabled', true)
  expect(posts).toHaveLength(3)
  expect(posts[2]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/question%3Afrm_1/reply',
    method: 'POST',
    credentials: 'same-origin',
    csrf: 'csrf-token-123',
    body: {
      decision: 'reply',
      answer: { env: 'staging', note: '请使用测试数据库', regions: ['sh'] },
    },
  })
  answerGate.resolve(json(202, { state: 'claimed' }))
  await within(questionCard).findByText('已提交，等待确认')
  expect(within(questionCard).queryByRole('button', { name: '提交回答' })).toBeNull()
  expect(within(questionCard).queryByRole('button', { name: '取消提问' })).toBeNull()
})

test('web_interaction_conflict_or_expired_converges_to_server_final_decision', async () => {
  let conflictResolved = false
  let expiredResolved = false
  let detailCalls = 0
  const posts: { url: string; body: unknown }[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      return json(
        200,
        detailA([
          permissionInteraction(
            conflictResolved
              ? {
                  interaction_id: 'permission:per_conflict',
                  item_id: 'per_conflict',
                  state: 'applied',
                  decision: 'reject',
                  outcome: 'applied',
                  updated_at: 200,
                  spec: {
                    kind: 'permission',
                    permission_id: 'per_conflict',
                    action: 'write',
                    resources: [{ raw: 'conflict.txt' }],
                    message: '其他页面会拒绝',
                    working_directory: '/work/project',
                    options: ['once', 'reject'],
                  },
                }
              : {
                  interaction_id: 'permission:per_conflict',
                  item_id: 'per_conflict',
                  spec: {
                    kind: 'permission',
                    permission_id: 'per_conflict',
                    action: 'write',
                    resources: [{ raw: 'conflict.txt' }],
                    message: '其他页面会拒绝',
                    working_directory: '/work/project',
                    options: ['once', 'reject'],
                  },
                },
          ),
          permissionInteraction(
            expiredResolved
              ? {
                  interaction_id: 'permission:per_expired',
                  item_id: 'per_expired',
                  state: 'expired',
                  outcome: 'expired',
                  updated_at: 300,
                  spec: {
                    kind: 'permission',
                    permission_id: 'per_expired',
                    action: 'delete',
                    resources: [{ raw: 'expired.txt' }],
                    message: '很快就会过期',
                    working_directory: '/work/project',
                    options: ['once', 'reject'],
                  },
                }
              : {
                  interaction_id: 'permission:per_expired',
                  item_id: 'per_expired',
                  spec: {
                    kind: 'permission',
                    permission_id: 'per_expired',
                    action: 'delete',
                    resources: [{ raw: 'expired.txt' }],
                    message: '很快就会过期',
                    working_directory: '/work/project',
                    options: ['once', 'reject'],
                  },
                },
          ),
        ]),
      )
    }
    if (url.includes('/api/sessions/clw_ses_a/interactions/') && init?.method === 'POST') {
      posts.push({ url, body: JSON.parse(String(init.body)) })
      if (url.includes('per_conflict')) {
        conflictResolved = true
        return json(409, { state: 'applied', outcome: 'applied' })
      }
      if (url.includes('per_expired')) {
        expiredResolved = true
        return json(409, { state: 'expired', outcome: 'expired' })
      }
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))

  const conflictCard = (await screen.findByText('其他页面会拒绝')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(conflictCard).getByRole('button', { name: '仅允许这一次' }))
  await within(conflictCard).findByText(/已确认/)
  expect(within(conflictCard).getByText('已拒绝')).toBeTruthy()
  expect(within(conflictCard).getByText('已处理')).toBeTruthy()
  expect(
    within(conflictCard).getByText(/已在其他页面处理或已过期，已同步服务端最新结果/),
  ).toBeTruthy()
  expect(within(conflictCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(conflictCard).queryByRole('button', { name: '拒绝' })).toBeNull()
  expect(within(conflictCard).queryByRole('button', { name: /重试/ })).toBeNull()
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(posts[0]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/permission%3Aper_conflict/reply',
    body: { decision: 'once' },
  })

  const expiredCard = (await screen.findByText('很快就会过期')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(expiredCard).getByRole('button', { name: '仅允许这一次' }))
  await within(expiredCard).findByText('已过期')
  expect(within(expiredCard).getByText('待办已过期，不能继续处理。')).toBeTruthy()
  expect(within(expiredCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(expiredCard).queryByRole('button', { name: /重试/ })).toBeNull()
  expect(posts[1]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/permission%3Aper_expired/reply',
    body: { decision: 'once' },
  })
})

test('web_interaction_wss_broadcast_updates_second_client_and_isolates_switched_session', async () => {
  let firstResolved = false
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(
        200,
        detailA([
          permissionInteraction(
            firstResolved
              ? {
                  state: 'applied',
                  decision: 'once',
                  outcome: 'applied',
                  updated_at: 400,
                }
              : {},
          ),
        ]),
      )
    }
    if (url === '/api/sessions/clw_ses_b') {
      return json(200, {
        session: sessionB,
        requests: [requestB],
        events: [
          {
            request_id: requestB.request_id,
            seq: 1,
            event: { kind: 'question', form_id: 'frm_b' },
          },
        ],
        interactions: [
          questionInteraction({
            interaction_id: 'question:frm_b',
            request_id: requestB.request_id,
            item_id: 'frm_b',
            spec: {
              kind: 'question',
              form_id: 'frm_b',
              title: '乙会话的问题',
              cancellable: false,
              unsupported: false,
              fields: [
                {
                  key: 'answer',
                  kind: 'string',
                  title: '乙回答',
                  required: true,
                  custom: true,
                  options: [],
                },
              ],
            },
          }),
        ],
        latest_seq: 1,
        pending_interaction_count: 1,
        target_capabilities: { interactions: ['permission', 'question'] },
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const first = render(<Chat {...props} />)
  const second = render(<Chat {...props} />)
  const firstClient = within(first.container)
  const secondClient = within(second.container)

  await user.click(await firstClient.findByRole('button', { name: /需要审批与回答/ }))
  await user.click(await secondClient.findByRole('button', { name: /需要审批与回答/ }))
  const firstCard = (await firstClient.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const secondCard = (await secondClient.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(within(firstCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  expect(within(secondCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()

  const claimedEvent: ChatEventMessage = {
    nonce: 1,
    data: {
      type: 'chat_event',
      session_id: sessionA.id,
      request_id: requestA.request_id,
      seq: 2,
      event: {
        kind: 'interaction_claimed',
        interaction_kind: 'permission',
        item_id: 'per_1',
        by: 'account:1',
      },
    },
  }
  const resolvedEvent: ChatEventMessage = {
    nonce: 2,
    data: {
      type: 'chat_event',
      session_id: sessionA.id,
      request_id: requestA.request_id,
      seq: 3,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'permission',
        item_id: 'per_1',
        state: 'applied',
        outcome: 'applied',
        decision: 'once',
      },
    },
  }
  firstResolved = true
  second.rerender(<Chat {...props} chatEvents={[claimedEvent]} />)
  await within(secondCard).findByText('已提交，等待确认')
  expect(within(secondCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(firstCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()

  second.rerender(<Chat {...props} chatEvents={[claimedEvent, resolvedEvent]} />)
  await within(secondCard).findByText(/已确认/)
  expect(within(secondCard).getByText('仅允许这一次')).toBeTruthy()
  expect(within(secondCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()

  // Switching sessions in the second client must not leak A's resolved card or
  // errors into B, and an untargeted broadcast for A must stay out of B.
  await user.click(secondClient.getByRole('button', { name: /另一个会话/ }))
  const questionCard = await secondClient.findByRole('article', { name: '提问' })
  expect(within(questionCard).getByRole('button', { name: '提交回答' })).toBeTruthy()
  const laterA: ChatEventMessage = {
    nonce: 3,
    data: {
      type: 'chat_event',
      session_id: sessionA.id,
      request_id: requestA.request_id,
      seq: 4,
      event: {
        kind: 'interaction_resolved',
        interaction_kind: 'permission',
        item_id: 'per_1',
        state: 'applied',
        outcome: 'applied',
        decision: 'reject',
      },
    },
  }
  second.rerender(<Chat {...props} chatEvents={[laterA]} />)
  expect(secondClient.queryByText(/已确认/)).toBeNull()
  expect(secondClient.queryByText('写入 notes.txt 并更新配置')).toBeNull()
  expect(within(questionCard).getByRole('button', { name: '提交回答' })).toBeTruthy()

  await user.click(secondClient.getByRole('button', { name: /需要审批与回答/ }))
  const reloadedA = (await secondClient.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(within(reloadedA).getByText(/已确认/)).toBeTruthy()
  expect(within(reloadedA).getByText('仅允许这一次')).toBeTruthy()
  expect(within(reloadedA).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_unsupported_and_cancellable_follow_spec', async () => {
  const posts: { url: string; body: unknown }[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(
        200,
        detailA([
          permissionInteraction({
            interaction_id: 'permission:per_once',
            item_id: 'per_once',
            spec: {
              kind: 'permission',
              permission_id: 'per_once',
              action: 'read',
              resources: [{ raw: 'only.txt' }],
              message: '仅提供一次选项',
              working_directory: '/work/project',
              options: ['once'],
            },
          }),
          questionInteraction({
            interaction_id: 'question:frm_unsupported',
            item_id: 'frm_unsupported',
            spec: {
              kind: 'question',
              form_id: 'frm_unsupported',
              title: '包含不支持字段的问题',
              cancellable: true,
              unsupported: true,
              fields: [
                {
                  key: 'file',
                  kind: 'external',
                  title: '外部文件',
                  required: true,
                  custom: false,
                  options: [],
                },
              ],
            },
          }),
          questionInteraction({
            interaction_id: 'question:frm_locked',
            item_id: 'frm_locked',
            spec: {
              kind: 'question',
              form_id: 'frm_locked',
              title: '不可取消的问题',
              cancellable: false,
              unsupported: false,
              fields: [
                {
                  key: 'free',
                  kind: 'string',
                  title: '自由填写',
                  required: false,
                  custom: true,
                  options: [],
                },
              ],
            },
          }),
        ]),
      )
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      posts.push({ url, body: JSON.parse(String(init.body)) })
      return json(202, { state: 'claimed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))

  const onceCard = (await screen.findByText('仅提供一次选项')).closest(
    'article',
  ) as HTMLElement
  expect(within(onceCard).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  expect(within(onceCard).queryByRole('button', { name: '拒绝' })).toBeNull()
  expect(within(onceCard).queryByLabelText('拒绝说明（可选）')).toBeNull()

  const unsupportedCard = (await screen.findByText('包含不支持字段的问题')).closest(
    'article',
  ) as HTMLElement
  expect(
    within(unsupportedCard).getByText(/无法在此回答，但可以取消该提问/),
  ).toBeTruthy()
  expect(within(unsupportedCard).getByText('不支持的字段类型：external')).toBeTruthy()
  expect(within(unsupportedCard).queryByRole('button', { name: '提交回答' })).toBeNull()
  expect(within(unsupportedCard).getByRole('button', { name: '取消提问' })).toBeTruthy()
  await user.type(within(unsupportedCard).getByLabelText('取消说明（可选）'), '不处理')
  await user.click(within(unsupportedCard).getByRole('button', { name: '取消提问' }))
  await within(unsupportedCard).findByText('已提交，等待确认')
  expect(posts[0]).toMatchObject({
    url: '/api/sessions/clw_ses_a/interactions/question%3Afrm_unsupported/reply',
    body: { decision: 'cancel', message: '不处理' },
  })

  const lockedCard = (await screen.findByText('不可取消的问题')).closest(
    'article',
  ) as HTMLElement
  expect(within(lockedCard).getByRole('button', { name: '提交回答' })).toBeTruthy()
  expect(within(lockedCard).queryByRole('button', { name: '取消提问' })).toBeNull()
  expect(within(lockedCard).queryByLabelText('取消说明（可选）')).toBeNull()
})

test('web_interaction_form_validation_and_error_aria', async () => {
  const posts: { body: unknown }[] = []
  let rejectWithServerError = false
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([questionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      posts.push({ body: JSON.parse(String(init.body)) })
      if (rejectWithServerError) {
        return json(422, { error: 'invalid_answer', state: 'pending' })
      }
      return json(202, { state: 'claimed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('请选择部署选项')).closest('article') as HTMLElement
  const submit = within(card).getByRole('button', { name: '提交回答' })
  submit.focus()
  expect(document.activeElement).toBe(submit)
  await user.click(submit)
  expect(posts).toHaveLength(0)
  const envGroup = within(card).getByRole('group', { name: /环境/ })
  expect(envGroup.getAttribute('aria-invalid')).toBe('true')
  const error = within(card).getByText('环境为必填项。')
  expect(error.getAttribute('role')).toBe('alert')
  expect(envGroup.getAttribute('aria-describedby')).toContain(error.id)
  expect(within(card).getByText('备注为必填项。')).toBeTruthy()
  expect(within(card).getByText('区域为必填项。')).toBeTruthy()

  await user.click(within(card).getByRole('radio', { name: '预发布' }))
  await user.type(within(card).getByLabelText('备注'), '补充说明')
  await user.click(within(card).getByRole('checkbox', { name: '北京' }))
  rejectWithServerError = true
  await user.click(submit)
  const alert = await within(card).findByText('回答内容不符合提问提供的字段或选项。')
  expect(alert.getAttribute('role')).toBe('alert')
  expect(submit.getAttribute('aria-describedby')).toBe(alert.id)
  expect(card.getAttribute('aria-describedby')).toBe(alert.id)
  expect(posts).toHaveLength(1)
  expect(posts[0]?.body).toEqual({
    decision: 'reply',
    answer: { env: 'staging', note: '补充说明', regions: ['bj'] },
  })
})

test('web_interaction_late_response_after_switch_does_not_leak_into_current_session', async () => {
  let conflictResolved = false
  const gate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(
        200,
        detailA([
          permissionInteraction(
            conflictResolved
              ? {
                  interaction_id: 'permission:per_1',
                  state: 'applied',
                  decision: 'reject',
                  outcome: 'applied',
                  updated_at: 500,
                }
              : {},
          ),
        ]),
      )
    }
    if (url === '/api/sessions/clw_ses_b') {
      return json(200, {
        session: sessionB,
        requests: [requestB],
        events: [],
        interactions: [],
        latest_seq: 0,
        pending_interaction_count: 0,
        target_capabilities: { interactions: ['permission', 'question'] },
      })
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return gate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))

  await user.click(screen.getByRole('button', { name: /另一个会话/ }))
  expect(await screen.findByText('乙会话的问题')).toBeTruthy()
  conflictResolved = true
  gate.resolve(json(409, { state: 'applied', outcome: 'applied' }))
  await waitFor(() => expect(fetchMock.mock.calls.some(([url]) => String(url).includes('interactions/'))).toBe(true))
  expect(screen.queryByText('写入 notes.txt 并更新配置')).toBeNull()
  expect(screen.queryByText(/已在其他页面处理/)).toBeNull()
  expect(screen.queryByText(/已拒绝/)).toBeNull()
  expect(screen.getByText('乙会话的问题')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /需要审批与回答/ }))
  const reloadedCard = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await within(reloadedCard).findByText('已拒绝')
  expect(within(reloadedCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_renders_regardless_of_theme_attributes', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, detailA([permissionInteraction(), questionInteraction()]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  for (const [theme, palette] of [
    ['light', null],
    ['dark', null],
    ['light', 'pine'],
    ['dark', 'pine'],
  ] as const) {
    document.documentElement.dataset.theme = theme
    if (palette) document.documentElement.dataset.palette = palette
    else delete document.documentElement.dataset.palette
    const view = render(<Chat {...props} />)
    await user.click(await view.findByRole('button', { name: /需要审批与回答/ }))
    expect(await view.findByRole('article', { name: '权限审批' })).toBeTruthy()
    expect(await view.findByRole('article', { name: '提问' })).toBeTruthy()
    expect(view.getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
    expect(view.getByRole('button', { name: '提交回答' })).toBeTruthy()
    view.unmount()
  }
})

test('web_interaction_404_missing_or_cross_session_blocks_and_refreshes', async () => {
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      return json(
        200,
        detailA([
          permissionInteraction({
            interaction_id: 'permission:per_missing',
            item_id: 'per_missing',
            spec: {
              kind: 'permission',
              permission_id: 'per_missing',
              action: 'read',
              resources: [{ raw: 'missing.txt' }],
              message: '跨会话或未知交互',
              working_directory: '/work/project',
              options: ['once', 'reject'],
            },
          }),
        ]),
      )
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return json(404, { error: 'not_found' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('跨会话或未知交互')).closest('article') as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('无法提交')
  const alert = within(card).getByText(/待办不存在、已被移除或不属于当前会话/)
  expect(alert.getAttribute('role')).toBe('alert')
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(card).getByRole('button', { name: '重新核对状态' })).toBeTruthy()
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
})

test('web_interaction_conflict_claimed_waits_for_final_result', async () => {
  let claimed = false
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(
        200,
        detailA([
          permissionInteraction(
            claimed
              ? {
                  state: 'claimed',
                  decision: null,
                  updated_at: 150,
                }
              : {},
          ),
        ]),
      )
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      claimed = true
      return json(409, { state: 'claimed', outcome: null })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('已提交，等待确认')
  expect(
    within(card).getByText('该待办已被其他页面处理，正在等待最终结果。'),
  ).toBeTruthy()
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(card).queryByRole('button', { name: '拒绝' })).toBeNull()
})

test('web_interaction_network_error_shows_uncertain_and_allows_retry', async () => {
  let postCalls = 0
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      postCalls += 1
      if (postCalls === 1) throw new TypeError('connection lost')
      return json(202, { state: 'claimed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const allow = within(card).getByRole('button', { name: '仅允许这一次' })
  await user.click(allow)
  await within(card).findByText(/无法连接服务器，提交结果不确定/)
  expect(allow.getAttribute('aria-busy')).toBe('false')
  expect(allow).toHaveProperty('disabled', false)
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('已提交，等待确认')
  expect(postCalls).toBe(2)
})

test('web_interaction_401_expires_session_and_clears_busy', async () => {
  const onSessionExpired = vi.fn()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return json(401, { error: 'unauthenticated' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} onSessionExpired={onSessionExpired} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const allow = within(card).getByRole('button', { name: '仅允许这一次' })
  await user.click(allow)
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
  expect(allow.getAttribute('aria-busy')).toBe('false')
  expect(allow).toHaveProperty('disabled', false)
})

test('web_interaction_transient_conflict_recovers_after_refresh', async () => {
  const detailGate = deferred<Response>()
  let detailCalls = 0
  let postCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      if (detailCalls === 1) return json(200, detailA([permissionInteraction()]))
      return detailGate.promise
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      postCalls += 1
      if (postCalls === 1) return json(409, { state: 'pending' })
      return json(202, { state: 'claimed' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('无法提交')
  expect(within(card).getByRole('button', { name: '重新核对状态' })).toBeTruthy()
  detailGate.resolve(json(200, detailA([permissionInteraction()])))
  const retry = await within(card).findByRole('button', { name: '仅允许这一次' })
  expect(retry).toHaveProperty('disabled', false)
  expect(within(card).getByRole('alert')).toBeTruthy()
  await user.click(retry)
  await within(card).findByText('已提交，等待确认')
  expect(postCalls).toBe(2)
})

test('web_interaction_422_unsupported_stays_blocked_after_refresh', async () => {
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return json(422, { error: 'unsupported', state: 'pending' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('当前运行环境不支持处理此待办类型，无法提交。')
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  await user.click(within(card).getByRole('button', { name: '重新核对状态' }))
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(within(card).getByText('无法提交')).toBeTruthy()
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_unknown_state_is_read_only', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, detailA([permissionInteraction({ state: 'future_state' })]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(within(card).getByText('状态未知')).toBeTruthy()
  expect(within(card).getByText(/未识别的待办状态，暂时只能只读查看/)).toBeTruthy()
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(card).queryByRole('button', { name: '拒绝' })).toBeNull()
})

test('web_interaction_missing_capabilities_or_offline_environment_fails_closed', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, detailA([permissionInteraction()], { target_capabilities: null }))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const first = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = await screen.findByText('写入 notes.txt 并更新配置')
  const cardParent = card.closest('article') as HTMLElement
  expect(within(cardParent).getByText('未获取到运行环境能力，暂不能提交。')).toBeTruthy()
  expect(within(cardParent).getByText('未获取到运行环境能力，暂不能提交决定。')).toBeTruthy()
  expect(within(cardParent).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  first.unmount()

  const offlineEnvironments = environments.map((item) => ({ ...item, status: 'offline' as const }))
  const offlineFetch = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, detailA([permissionInteraction()]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', offlineFetch)
  render(<Chat {...props} environments={offlineEnvironments} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const offlineCard = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(
    within(offlineCard).getByText('运行环境当前离线、已撤销或不可用，暂不能提交。'),
  ).toBeTruthy()
  expect(
    within(offlineCard).getByText('运行环境当前离线、已撤销或不可用，暂不能提交决定。'),
  ).toBeTruthy()
  expect(within(offlineCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_legacy_permission_and_simplified_question_events_keep_old_behavior', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: sessionA,
        requests: [requestA],
        events: [
          {
            request_id: requestA.request_id,
            seq: 1,
            event: { kind: 'permission', permission_id: 'per_legacy', action: 'write' },
          },
          {
            request_id: requestA.request_id,
            seq: 2,
            event: { kind: 'question', form_id: 'frm_legacy' },
          },
        ],
        interactions: [],
        latest_seq: 2,
        pending_interaction_count: 0,
        target_capabilities: { interactions: ['permission', 'question'] },
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  expect(await screen.findByText('等待授权')).toBeTruthy()
  expect(screen.getByText('操作：写入文件')).toBeTruthy()
  expect(screen.getByText('运行中')).toBeTruthy()
  expect(screen.queryByRole('article', { name: '权限审批' })).toBeNull()
  expect(screen.queryByRole('article', { name: '提问' })).toBeNull()
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.queryByRole('button', { name: '提交回答' })).toBeNull()
})

test('web_interaction_restores_focus_to_card_when_action_buttons_unmount', async () => {
  const gate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return gate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const allow = within(card).getByRole('button', { name: '仅允许这一次' })
  allow.focus()
  expect(document.activeElement).toBe(allow)
  await user.keyboard('{Enter}')
  gate.resolve(json(202, { state: 'claimed' }))
  await within(card).findByText('已提交，等待确认')
  await waitFor(() => expect(document.activeElement).toBe(card))
  expect(card.getAttribute('tabindex')).toBe('-1')
})

test('web_interaction_late_response_updates_original_session_state_after_switch', async () => {
  const gate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    if (url === '/api/sessions/clw_ses_b') {
      return json(200, {
        session: sessionB,
        requests: [requestB],
        events: [],
        interactions: [],
        latest_seq: 0,
        pending_interaction_count: 0,
        target_capabilities: { interactions: ['permission', 'question'] },
      })
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return gate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))

  await user.click(screen.getByRole('button', { name: /另一个会话/ }))
  expect(await screen.findByText('乙会话的问题')).toBeTruthy()
  gate.resolve(json(202, { state: 'claimed' }))
  await waitFor(() =>
    expect(fetchMock.mock.calls.some(([url]) => String(url).includes('interactions/'))).toBe(true),
  )
  expect(screen.queryByText('写入 notes.txt 并更新配置')).toBeNull()
  expect(screen.queryByText('已提交，等待确认')).toBeNull()

  await user.click(screen.getByRole('button', { name: /需要审批与回答/ }))
  const returnedCard = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await within(returnedCard).findByText('已提交，等待确认')
  expect(within(returnedCard).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_wss_resolution_restores_focus_from_unmounted_input_to_card', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  const rejectMessage = within(card).getByLabelText('拒绝说明（可选）')
  rejectMessage.focus()
  expect(document.activeElement).toBe(rejectMessage)
  rerender(
    <Chat
      {...props}
      chatEvents={[
        {
          nonce: 1,
          data: {
            type: 'chat_event',
            session_id: sessionA.id,
            request_id: requestA.request_id,
            seq: 2,
            event: {
              kind: 'interaction_resolved',
              interaction_kind: 'permission',
              item_id: 'per_1',
              state: 'applied',
              outcome: 'applied',
              decision: 'once',
            },
          },
        },
      ]}
    />,
  )
  await within(card).findByText(/已确认/)
  expect(rejectMessage.isConnected).toBe(false)
  await waitFor(() => expect(document.activeElement).toBe(card))
  expect(card.getAttribute('tabindex')).toBe('-1')
})

test('web_interaction_recheck_unmount_restores_focus_to_card', async () => {
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      detailCalls += 1
      if (detailCalls === 2) return json(500, { error: 'internal_error' })
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return json(409, { state: 'pending' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('无法提交')
  const recheck = within(card).getByRole('button', { name: '重新核对状态' })
  await user.click(recheck)
  const allow = await within(card).findByRole('button', { name: '仅允许这一次' })
  expect(allow).toBeTruthy()
  expect(recheck.isConnected).toBe(false)
  await waitFor(() => expect(document.activeElement).toBe(card))
})

test('web_interaction_wss_unknown_resolved_state_is_read_only', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(within(card).getByRole('button', { name: '仅允许这一次' })).toBeTruthy()
  rerender(
    <Chat
      {...props}
      chatEvents={[
        {
          nonce: 1,
          data: {
            type: 'chat_event',
            session_id: sessionA.id,
            request_id: requestA.request_id,
            seq: 2,
            event: {
              kind: 'interaction_resolved',
              interaction_kind: 'permission',
              item_id: 'per_1',
              state: 'future_resolved',
              outcome: 'future_outcome',
            },
          },
        },
      ]}
    />,
  )
  await within(card).findByText('状态未知')
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(card).queryByRole('button', { name: '拒绝' })).toBeNull()
})

test('web_interaction_null_environment_status_shows_unknown_state_reason', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(
        200,
        detailA([permissionInteraction()], {
          session: { ...sessionA, environment_id: 'env_missing' },
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  expect(within(card).getByText('未获取到运行环境状态，暂不能提交。')).toBeTruthy()
  expect(within(card).getByText('未获取到运行环境状态，暂不能提交决定。')).toBeTruthy()
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})

test('web_interaction_environment_unavailable_conflict_uses_specific_copy', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a' && (!init?.method || init.method === 'GET')) {
      return json(200, detailA([permissionInteraction()]))
    }
    if (url.includes('/interactions/') && init?.method === 'POST') {
      return json(409, { error: 'environment_unavailable', state: 'pending' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /需要审批与回答/ }))
  const card = (await screen.findByText('写入 notes.txt 并更新配置')).closest(
    'article',
  ) as HTMLElement
  await user.click(within(card).getByRole('button', { name: '仅允许这一次' }))
  await within(card).findByText('运行环境当前不可用，无法提交待办。')
  expect(within(card).getByText('无法提交')).toBeTruthy()
  expect(within(card).queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(within(card).getByRole('button', { name: '重新核对状态' })).toBeTruthy()
})
