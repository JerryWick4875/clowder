import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationTree } from '../src/DelegationTree'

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
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function targetSnapshot(overrides: Record<string, unknown> = {}) {
  return {
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    system_account: 'alice',
    directory: '/work/project',
    canonical_directory: '/work/project',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'default',
    ...overrides,
  }
}

function node(
  delegationId: string,
  depth: number,
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  const root = overrides.root_delegation_id ?? 'dlg_root_0123456789abcdef'
  return {
    delegation_id: delegationId,
    parent_session_id: 'clw_ses_a',
    parent_delegation_id: depth === 1 ? null : root,
    root_delegation_id: root,
    depth,
    caller_kind: 'http_browser',
    state: 'running',
    uncertain_reason: null,
    needs_verification: false,
    error_code: null,
    result_delivery_state: 'none',
    result_summary: null,
    target_snapshot: targetSnapshot(),
    child_session_id: 'ses_child_0123456789abcdef',
    child_request_id: 'creq_child_0123456789abcdef',
    controller_kind: 'http_browser',
    controller_id: 'browser:alice',
    controller_epoch: 3,
    next_action: null,
    created_at: 100,
    updated_at: 110,
    terminal_at: null,
    result_delivered_at: null,
    queued_supplements: [],
    cancel_operations: [],
    children: [],
    ...overrides,
  }
}

function page(roots: unknown[], overrides: Record<string, unknown> = {}) {
  return {
    session_id: 'clw_ses_a',
    roots,
    has_more: false,
    next_cursor: null,
    ...overrides,
  }
}

const ROOT_ID = 'dlg_root_0123456789abcdef'
const CHILD_ID = 'dlg_child_0123456789abcde'
const GRAND_ID = 'dlg_grand_0123456789abcde'

function completeRoot(): Record<string, unknown> {
  return node(ROOT_ID, 1, {
    state: 'waiting',
    controller_kind: 'http_browser',
    controller_id: 'browser:alice',
    controller_epoch: 4,
    result_delivery_state: 'none',
    queued_supplements: [
      {
        queue_id: 'qsup_01_0123456789abcdef',
        seq: 1,
        state: 'queued',
        text: '<script>alert("queue")</script>',
        controller_epoch: 4,
        error_code: null,
        materialized_request_id: null,
        created_at: 120,
        updated_at: 120,
      },
      {
        queue_id: 'qsup_02_0123456789abcdef',
        seq: 2,
        state: 'materialized',
        text: 'second queued supplement',
        controller_epoch: 4,
        error_code: null,
        materialized_request_id: 'req_mat_0123456789abcdef',
        created_at: 121,
        updated_at: 122,
      },
    ],
    cancel_operations: [
      {
        cancel_id: 'can_tree_0123456789abcdef01',
        scope: 'tree',
        status: 'accepted',
        expected_controller_epoch: 4,
        error_code: null,
        created_at: 500,
        updated_at: 501,
        targets: [
          { delegation_id: CHILD_ID, outcome: 'cancelled' },
          { delegation_id: ROOT_ID, outcome: 'cancelling' },
        ],
      },
    ],
    children: [
      node(CHILD_ID, 2, {
        state: 'uncertain',
        uncertain_reason: 'server_restarted',
        needs_verification: true,
        next_action: 'get_delegation',
        result_delivery_state: 'uncertain',
        child_session_id: null,
        child_request_id: null,
        result_summary: {
          text: '<script>alert("summary")</script>',
          truncated: true,
          error_code: 'result_delivery_unconfirmed',
        },
        children: [
          node(GRAND_ID, 3, {
            parent_delegation_id: CHILD_ID,
            state: 'succeeded',
            result_delivery_state: 'delivered',
            result_summary: {
              text: 'grandchild finished',
              truncated: false,
              error_code: null,
            },
            created_at: 140,
            updated_at: 150,
            terminal_at: 150,
            result_delivered_at: 151,
          }),
        ],
      }),
    ],
  })
}

const baseProps = {
  sessionId: 'clw_ses_a',
  connection: 'connected' as const,
  environmentStatus: 'online' as const,
}

test('首屏加载中显示只读状态，响应后渲染 depth 1→3 调用树且不展示敏感字段', async () => {
  const pending = deferred<Response>()
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => pending.promise)
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const root = completeRoot() as Record<string, unknown>
  root.task_text = 'TASK_TEXT_MUST_NOT_RENDER'
  root.secret = 'SECRET_MUST_NOT_RENDER'
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)

  expect(screen.getByRole('complementary', { name: '调用树面板' })).toBeTruthy()
  const loading = screen.getByRole('status')
  expect(loading.textContent).toContain('正在加载调用树…')
  expect(loading.getAttribute('aria-busy')).toBe('true')
  expect(fetchMock).toHaveBeenCalledTimes(1)
  const [url, init] = fetchMock.mock.calls[0] ?? []
  expect(url).toBe('/api/sessions/clw_ses_a/delegations?limit=20')
  expect(init).toMatchObject({ method: 'GET', credentials: 'same-origin' })
  expect(init?.signal).toBeInstanceOf(AbortSignal)

  await act(async () => {
    pending.resolve(json(200, page([root])))
  })

  const tree = await screen.findByRole('tree', { name: '调用树' })
  expect(tree).toBeTruthy()
  const items = within(tree).getAllByRole('treeitem')
  expect(items).toHaveLength(3)
  expect(items[0]?.getAttribute('aria-level')).toBe('1')
  expect(items[1]?.getAttribute('aria-level')).toBe('2')
  expect(items[2]?.getAttribute('aria-level')).toBe('3')
  expect(items[0]?.textContent).toContain(ROOT_ID)
  const technical = screen.getByRole('button', { name: '展开技术详情' })
  expect(technical.getAttribute('aria-expanded')).toBe('false')
  expect(within(tree).queryByRole('treeitem', { name: /控制器/ })).toBeNull()
  await userEvent.click(technical)
  expect(technical.getAttribute('aria-expanded')).toBe('true')
  expect(items[0]?.textContent).toContain('深度 1')
  expect(items[0]?.textContent).toContain('等待中')
  expect(items[0]?.textContent).toContain('控制器')
  expect(items[0]?.textContent).toContain('browser:alice')
  expect(items[0]?.textContent).toContain('epoch 4')
  expect(items[0]?.textContent).toContain('queued_supplements：2')
  expect(items[0]?.textContent).toContain('cancel_operations：1')
  expect(items[0]?.textContent).toContain('（100）')
  expect(items[1]?.textContent).toContain('不确定')
  expect(items[1]?.textContent).toContain('待核对')
  expect(items[1]?.textContent).toContain('下一步 get_delegation')
  expect(items[1]?.textContent).toContain('投递不确定')
  expect(items[2]?.textContent).toContain('已完成')
  expect(items[2]?.textContent).toContain('已投递')
  expect(screen.queryByText('TASK_TEXT_MUST_NOT_RENDER')).toBeNull()
  expect(screen.queryByText('SECRET_MUST_NOT_RENDER')).toBeNull()
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('选择 root/child 节点显示详情，安全渲染总结与队列文本且不提供取消、停止、发送等控制', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async () => json(200, page([completeRoot()])))
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const { container } = render(
    <DelegationTree {...baseProps} csrfToken="csrf" onSessionExpired={onSessionExpired} />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  const rootItem = within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) })
  const childItem = within(tree).getByRole('treeitem', { name: new RegExp(CHILD_ID) })
  const detail = screen.getByRole('region', { name: '子会话详情与控制权接管' })
  expect(within(detail).getByText('从调用树选择一个节点查看只读详情。')).toBeTruthy()

  await user.click(rootItem)
  expect(rootItem.getAttribute('aria-selected')).toBe('true')
  expect(within(detail).getAllByText(ROOT_ID).length).toBeGreaterThanOrEqual(1)
  expect(within(detail).getByText('无（根节点）')).toBeTruthy()
  expect(within(detail).getByText('等待中（waiting）')).toBeTruthy()
  expect(within(detail).getByText('http_browser / browser:alice / epoch 4')).toBeTruthy()
  expect(within(detail).getByText('ses_child_0123456789abcdef')).toBeTruthy()
  expect(within(detail).getByText('creq_child_0123456789abcdef')).toBeTruthy()
  expect(within(detail).getByText('env_laptop_alice')).toBeTruthy()
  expect(within(detail).getByText('opencode-work')).toBeTruthy()
  expect(within(detail).getByText('alice')).toBeTruthy()
  expect(within(detail).getAllByText('/work/project').length).toBe(2)
  expect(within(detail).getByText('litellm')).toBeTruthy()
  expect(within(detail).getByText('glm--glm-5.4')).toBeTruthy()
  expect(within(detail).getByText('default')).toBeTruthy()
  expect(within(detail).getByText('<script>alert("queue")</script>')).toBeTruthy()
  expect(within(detail).getByText(/排队中（queued）/)).toBeTruthy()
  expect(within(detail).getByText('second queued supplement')).toBeTruthy()
  expect(within(detail).getByText('materialized_request_id：req_mat_0123456789abcdef')).toBeTruthy()
  expect(within(detail).getByText(/整棵树（tree）/)).toBeTruthy()
  expect(within(detail).getByText(/已接受（accepted）/)).toBeTruthy()
  expect(within(detail).getByText(/已取消（cancelled）/)).toBeTruthy()
  expect(within(detail).getByText(/正在取消（cancelling）/)).toBeTruthy()
  expect(container.querySelector('script')).toBeNull()
  expect(container.querySelector('img')).toBeNull()
  expect(screen.queryByRole('link')).toBeNull()

  await user.click(childItem)
  expect(childItem.getAttribute('aria-selected')).toBe('true')
  expect(rootItem.getAttribute('aria-selected')).toBe('false')
  expect(within(detail).getByText('不确定（uncertain）')).toBeTruthy()
  expect(within(detail).getByText('server_restarted')).toBeTruthy()
  expect(within(detail).getByText('get_delegation')).toBeTruthy()
  expect(within(detail).getByText('投递不确定（uncertain）')).toBeTruthy()
  expect(within(detail).getByText(/result_delivery_unconfirmed/)).toBeTruthy()
  expect(within(detail).getByText('<script>alert("summary")</script>')).toBeTruthy()
  expect(within(detail).getAllByText('未确认').length).toBeGreaterThanOrEqual(2)
  expect(within(detail).getByText('已截断')).toBeTruthy()
  expect(container.querySelector('script')).toBeNull()
  expect(within(detail).getAllByRole('button', { name: /接管控制权/ })).toHaveLength(1)
  expect(within(screen.getByRole('region', { name: '取消控制' })).getByText('请先接管控制权')).toBeTruthy()
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('请先接管控制权')).toBeTruthy()
  expect(within(detail).getAllByRole('button')).toHaveLength(1)

  const buttons = screen.getAllByRole('button').map((button) => button.textContent ?? '')
  expect(buttons.filter((label) => /取消|停止|入队|重试发送|发送|批准/.test(label))).toHaveLength(0)
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('空 roots 显示空态且不提供加载更多或自动翻页', async () => {
  const fetchMock = vi.fn(async () => json(200, page([], { has_more: false, next_cursor: null })))
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)

  expect(await screen.findByText('暂无调用')).toBeTruthy()
  expect(screen.queryByRole('tree')).toBeNull()
  expect(screen.queryByRole('button', { name: '加载更多' })).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('加载更多按 next_cursor 只读 GET 追加去重，失败保留已加载并可重试，不自动翻页', async () => {
  const user = userEvent.setup()
  const rootOne = node(ROOT_ID, 1, { state: 'running' })
  const rootTwo = node('dlg_root2_0123456789abcdef', 1, {
    state: 'succeeded',
    root_delegation_id: 'dlg_root2_0123456789abcdef',
  })
  const cursor = 'cur/1+2='
  const secondPage = deferred<Response>()
  let calls = 0
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => {
    calls += 1
    if (calls === 1) {
      return json(
        200,
        page([rootOne], { has_more: true, next_cursor: cursor }),
      )
    }
    if (calls === 2) throw new Error('network down')
    return secondPage.promise
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationTree {...baseProps} onSessionExpired={vi.fn()} />)
  const tree = await screen.findByRole('tree', { name: '调用树' })
  expect(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) })).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(1)

  await user.click(screen.getByRole('button', { name: '加载更多' }))
  const loadMoreAlert = await screen.findByRole('alert')
  expect(loadMoreAlert.textContent).toContain('无法加载调用树，请稍后重试。')
  expect(screen.getByRole('button', { name: /重试加载更多/ })).toBeTruthy()
  expect(within(screen.getByRole('tree')).getByRole('treeitem', { name: new RegExp(ROOT_ID) })).toBeTruthy()
  expect(fetchMock.mock.calls[1]?.[0]).toBe(
    `/api/sessions/clw_ses_a/delegations?limit=20&cursor=${encodeURIComponent(cursor)}`,
  )
  expect(fetchMock).toHaveBeenCalledTimes(2)

  await user.click(screen.getByRole('button', { name: /重试加载更多/ }))
  await act(async () => {
    secondPage.resolve(json(200, page([rootOne, rootTwo], { has_more: false, next_cursor: null })))
  })
  expect(
    await within(screen.getByRole('tree')).findByRole('treeitem', {
      name: new RegExp('dlg_root2_0123456789abcdef'),
    }),
  ).toBeTruthy()
  expect(
    screen.getAllByRole('treeitem', { name: new RegExp(ROOT_ID) }),
  ).toHaveLength(1)
  expect(screen.queryByRole('button', { name: '加载更多' })).toBeNull()
  expect(screen.queryByRole('button', { name: /重试加载更多/ })).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(3)
  for (const [, init] of fetchMock.mock.calls) {
    expect(init).toMatchObject({ method: 'GET', credentials: 'same-origin' })
  }
})

test('404 与 403 统一安全映射且不误报会话失效', async () => {
  const onSessionExpired = vi.fn()
  const notFoundMock = vi.fn(async () =>
    json(404, { error: 'not_found', detail: 'SQL_SECRET_PATH /srv/private' }),
  )
  vi.stubGlobal('fetch', notFoundMock)
  const first = render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
  const notFoundAlert = await screen.findByRole('alert')
  expect(notFoundAlert.textContent).toContain('调用树不可用或无权查看')
  expect(screen.queryByRole('tree')).toBeNull()
  expect(screen.queryByText(/SQL_SECRET_PATH/)).toBeNull()
  expect(screen.queryByRole('button', { name: /重试/ })).toBeNull()
  expect(onSessionExpired).not.toHaveBeenCalled()
  first.unmount()

  vi.stubGlobal('fetch', vi.fn(async () => json(403, { error: 'forbidden' })))
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
  const forbiddenAlert = await screen.findByRole('alert')
  expect(forbiddenAlert.textContent).toContain('无权查看')
  expect(screen.queryByRole('tree')).toBeNull()
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('401 回调 onSessionExpired 且不渲染调用树', async () => {
  const onSessionExpired = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async () => json(401, { error: 'unauthenticated' })))
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)

  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain('登录已失效')
  expect(onSessionExpired).toHaveBeenCalledTimes(1)
  expect(screen.queryByRole('tree')).toBeNull()
})

test('网络错误与 5xx 显示可重试告警，重试成功后恢复树', async () => {
  const user = userEvent.setup()
  let call = 0
  const fetchMock = vi.fn(async () => {
    call += 1
    if (call === 1) throw new Error('offline')
    if (call === 2) return json(503, { error: 'internal_error' })
    return json(200, page([node(ROOT_ID, 1, { state: 'succeeded' })]))
  })
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)

  expect(await screen.findByRole('alert')).toBeTruthy()
  const retry = screen.getByRole('button', { name: /重试加载调用树/ })
  await user.click(retry)
  await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('无法加载调用树'))
  expect(screen.queryByRole('tree')).toBeNull()
  await user.click(screen.getByRole('button', { name: /重试加载调用树/ }))
  expect(await screen.findByRole('tree', { name: '调用树' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(3)
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('畸形 JSON 或畸形节点整包拒绝为安全可重试错误 UI', async () => {
  const valid = completeRoot() as Record<string, unknown>
  const variants: Array<{ name: string; response: () => Response }> = [
    { name: 'non-object', response: () => json(200, []) },
    {
      name: 'roots-not-array',
      response: () => json(200, { session_id: 'clw_ses_a', roots: {}, has_more: false, next_cursor: null }),
    },
    {
      name: 'missing-node-field',
      response: () => json(200, page([{ ...valid, delegation_id: undefined }])),
    },
    {
      name: 'illegal-state',
      response: () => json(200, page([{ ...valid, state: 'compromised' }])),
    },
    {
      name: 'missing-target-snapshot',
      response: () => json(200, page([{ ...valid, target_snapshot: { environment_id: 1 } }])),
    },
    {
      name: 'invalid-json',
      response: () =>
        new Response('RAW_SECRET not json', {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
    },
  ]
  for (const variant of variants) {
    const fetchMock = vi.fn(async () => variant.response())
    vi.stubGlobal('fetch', fetchMock)
    const onSessionExpired = vi.fn()
    const view = render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('调用树响应格式无效')
    expect(screen.queryByRole('tree')).toBeNull()
    expect(screen.queryByText(/RAW_SECRET/)).toBeNull()
    expect(screen.getByRole('button', { name: /重试加载调用树/ })).toBeTruthy()
    expect(onSessionExpired).not.toHaveBeenCalled()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    view.unmount()
  }
})

test('切换会话与卸载取消旧请求，迟到响应和迟到 401 不覆盖也不触发失效回调', async () => {
  const pendingA = deferred<Response>()
  const pendingB = deferred<Response>()
  const pendingC = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/clw_ses_a/')) return pendingA.promise
    if (url.includes('/clw_ses_b/')) return pendingB.promise
    return pendingC.promise
  })
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const view = render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
  const signalA = fetchMock.mock.calls[0]?.[1]?.signal
  expect(signalA?.aborted).toBe(false)

  view.rerender(
    <DelegationTree
      {...baseProps}
      sessionId="clw_ses_b"
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(signalA?.aborted).toBe(true)
  await act(async () => {
    pendingB.resolve(
      json(
        200,
        page(
          [node('dlg_root_b_0123456789abcd', 1, { parent_session_id: 'clw_ses_b' })],
          { session_id: 'clw_ses_b' },
        ),
      ),
    )
  })
  const treeB = await screen.findByRole('tree', { name: '调用树' })
  expect(within(treeB).getByRole('treeitem', { name: /dlg_root_b_0123456789abcd/ })).toBeTruthy()

  await act(async () => {
    pendingA.resolve(json(401, { error: 'unauthenticated' }))
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(within(screen.getByRole('tree')).queryByText(/dlg_root_0123456789abcdef/)).toBeNull()

  view.rerender(
    <DelegationTree
      {...baseProps}
      sessionId="clw_ses_c"
      onSessionExpired={onSessionExpired}
    />,
  )
  const signalC = fetchMock.mock.calls.at(-1)?.[1]?.signal
  expect(signalC?.aborted).toBe(false)
  view.unmount()
  expect(signalC?.aborted).toBe(true)
  await act(async () => {
    pendingC.resolve(json(401, { error: 'unauthenticated' }))
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('离线、重连与撤销显示只读快照提示，仍保留已加载树且不提供接管控件', async () => {
  const fetchMock = vi.fn(async () => json(200, page([completeRoot()])))
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const view = render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
  expect(await screen.findByRole('tree', { name: '调用树' })).toBeTruthy()

  view.rerender(
    <DelegationTree
      {...baseProps}
      connection="reconnecting"
      environmentStatus="offline"
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(screen.getByText(/目标环境离线/)).toBeTruthy()
  expect(screen.getByText(/实时连接已断开/)).toBeTruthy()
  expect(screen.getByText('离线只读')).toBeTruthy()
  expect(screen.getByRole('tree', { name: '调用树' })).toBeTruthy()
  expect(screen.getByRole('region', { name: '子会话详情与控制权接管' })).toBeTruthy()

  view.rerender(
    <DelegationTree
      {...baseProps}
      connection="connecting"
      environmentStatus="revoked"
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(screen.getByText(/已撤销/)).toBeTruthy()
  expect(screen.getByText(/实时连接正在建立/)).toBeTruthy()
  expect(screen.getByRole('tree', { name: '调用树' })).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(1)
  const buttons = screen.getAllByRole('button').map((button) => button.textContent ?? '')
  expect(buttons.some((label) => /取消|停止|接管|入队|重试发送|发送|批准/.test(label))).toBe(false)
})

test('不显示其他控制写区：只有查看/展开/选择/分页按钮且所有请求均为 GET', async () => {
  const user = userEvent.setup()
  const root = completeRoot()
  root.children = [
    node(CHILD_ID, 2, { state: 'running' }),
    node('dlg_child2_0123456789abcde', 2, {
      state: 'succeeded',
      parent_delegation_id: ROOT_ID,
    }),
  ]
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
    json(200, page([root])),
  )
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  render(<DelegationTree {...baseProps} onSessionExpired={onSessionExpired} />)
  await screen.findByRole('tree', { name: '调用树' })
  const buttons = screen.getAllByRole('button')
  for (const button of buttons) {
    const label = `${button.getAttribute('aria-label') ?? ''} ${button.textContent ?? ''}`
    expect(label).not.toMatch(/取消|停止|接管|入队|重试发送|发送|批准|取消操作/)
    expect(label).toMatch(/折叠|展开/)
  }
  expect(document.querySelectorAll('input, textarea, select')).toHaveLength(0)
  const child = screen.getByRole('treeitem', { name: new RegExp(CHILD_ID) })
  await user.click(child)
  expect(screen.getByRole('region', { name: '子会话详情与控制权接管' }).textContent).toContain(CHILD_ID)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  for (const [input, init] of fetchMock.mock.calls) {
    expect(String(input)).toBe('/api/sessions/clw_ses_a/delegations?limit=20')
    expect(init?.method).toBe('GET')
  }
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('重复 id、孤儿节点、超深嵌套安全截断，并支持展开折叠与键盘焦点导航', async () => {
  const duplicatedChild = node(CHILD_ID, 2, {
    state: 'succeeded',
    parent_delegation_id: ROOT_ID,
  })
  const orphan = node('dlg_orphan_0123456789abcde', 2, {
    state: 'failed',
    parent_delegation_id: 'dlg_missing_parent_0123456',
  })
  const tooDeep = node('dlg_deep_0123456789abcdef', 4, {
    parent_delegation_id: GRAND_ID,
    root_delegation_id: ROOT_ID,
  })
  const grandchild = node(GRAND_ID, 3, {
    state: 'running',
    parent_delegation_id: CHILD_ID,
    children: [tooDeep],
  })
  const firstChild = node(CHILD_ID, 2, {
    state: 'running',
    parent_delegation_id: ROOT_ID,
    children: [grandchild],
  })
  const root = node(ROOT_ID, 1, {
    state: 'waiting',
    children: [firstChild, duplicatedChild, orphan],
  })
  const duplicateRoot = node(ROOT_ID, 1, { state: 'failed' })
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => json(200, page([root, duplicateRoot]))),
  )
  render(<DelegationTree {...baseProps} onSessionExpired={vi.fn()} />)
  const tree = await screen.findByRole('tree', { name: '调用树' })
  let items = within(tree).getAllByRole('treeitem')
  expect(items).toHaveLength(3)
  expect(items.map((item) => item.getAttribute('aria-level'))).toEqual(['1', '2', '3'])
  expect(screen.queryByText(/dlg_orphan_0123456789abcde/)).toBeNull()
  expect(screen.queryByText(/dlg_deep_0123456789abcdef/)).toBeNull()
  expect(screen.getAllByRole('treeitem', { name: new RegExp(ROOT_ID) })).toHaveLength(1)
  expect(screen.getAllByRole('treeitem', { name: new RegExp(CHILD_ID) })).toHaveLength(1)

  items[0]?.focus()
  fireEvent.keyDown(items[0]!, { key: 'ArrowDown' })
  expect(document.activeElement).toBe(items[1])
  fireEvent.keyDown(items[1]!, { key: 'ArrowLeft' })
  expect(items[1]?.getAttribute('aria-expanded')).toBe('false')
  fireEvent.keyDown(items[1]!, { key: 'ArrowLeft' })
  expect(document.activeElement).toBe(items[0])

  const collapse = within(tree).getByRole('button', { name: `折叠 ${ROOT_ID}` })
  fireEvent.click(collapse)
  items = within(tree).getAllByRole('treeitem')
  expect(items).toHaveLength(1)
  fireEvent.click(within(tree).getByRole('button', { name: `展开 ${ROOT_ID}` }))
  items = within(tree).getAllByRole('treeitem')
  expect(items).toHaveLength(2)
  fireEvent.click(within(tree).getByRole('button', { name: `展开 ${CHILD_ID}` }))
  items = within(tree).getAllByRole('treeitem')
  expect(items).toHaveLength(3)

  fireEvent.click(items[2]!)
  expect(
    within(screen.getByRole('region', { name: '子会话详情与控制权接管' })).getByText(GRAND_ID),
  ).toBeTruthy()
})

test('connection 从 reconnecting 恢复 connected 会重新 GET 当前树并回调恢复快照', async () => {
  const updates: unknown[] = []
  const fetchMock = vi.fn(async () => json(200, page([node(ROOT_ID, 1)])))
  vi.stubGlobal('fetch', fetchMock)
  const view = render(
    <DelegationTree {...baseProps} connection="reconnecting" onSessionExpired={vi.fn()} onSnapshotUpdate={(update) => updates.push(update)} />,
  )
  await screen.findByRole('tree', { name: '调用树' })
  expect(fetchMock).toHaveBeenCalledTimes(1)
  view.rerender(
    <DelegationTree {...baseProps} connection="connected" onSessionExpired={vi.fn()} onSnapshotUpdate={(update) => updates.push(update)} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  expect(updates.length).toBeGreaterThanOrEqual(2)
  expect((updates.at(-1) as { sourceSessionId: string }).sourceSessionId).toBe('clw_ses_a')
})

test('分页成功后首页与后续页 child 都在刷新失败时失效，避免最后一页覆盖已知集合', async () => {
  const childOne = node(ROOT_ID, 1, { child_session_id: 'child_session_one' })
  const childTwo = node('dlg_root2_0123456789abcdef', 1, { child_session_id: 'child_session_two' })
  const updates: Array<{ knownChildSessionIds: string[]; invalidateChildSessionIds?: string[]; reason?: string }> = []
  let calls = 0
  const fetchMock = vi.fn(async () => {
    calls += 1
    if (calls === 1) return json(200, page([childOne], { has_more: true, next_cursor: 'next' }))
    if (calls === 2) return json(200, page([childTwo]))
    throw new Error('refresh failed')
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<DelegationTree {...baseProps} onSessionExpired={vi.fn()} onSnapshotUpdate={(update) => updates.push(update)} />)
  await screen.findByRole('tree', { name: '调用树' })
  await user.click(screen.getByRole('button', { name: '加载更多' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  fireEvent.focus(window)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(3))
  const knownChildren = updates.at(-1)?.knownChildSessionIds ?? []
  const tombstones = updates.at(-1)?.invalidateChildSessionIds ?? []
  expect(knownChildren).toEqual(expect.arrayContaining(['child_session_one', 'child_session_two']))
  expect(tombstones).toEqual(expect.arrayContaining(['child_session_one', 'child_session_two']))
  expect(updates.at(-1)?.reason).toBe('retryable')
})


test('树按 target_snapshot.environment_id 查找目标环境：父在线/目标离线禁用，父离线/目标在线可点击', async () => {
  const user = userEvent.setup()
  const targetSnapshotOffline = targetSnapshot({ environment_id: 'env_target' })
  const root = node(ROOT_ID, 1, { target_snapshot: targetSnapshotOffline, controller_epoch: 3 })
  let takeovers = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/takeover') && init?.method === 'POST') {
      takeovers += 1
      expect(JSON.parse(String(init.body))).toEqual({ expected_controller_epoch: 3 })
      return json(200, {
        delegation_id: ROOT_ID,
        controller_kind: 'http_browser',
        controller_id: 'browser:alice',
        controller_epoch: 4,
        previous_controller_kind: 'http_browser',
        previous_controller_id: 'browser:alice',
        previous_epoch: 3,
        changed: true,
        event_seq: 8,
        updated_at: 120,
      })
    }
    return json(200, page([root]))
  })
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const view = render(
    <DelegationTree
      {...baseProps}
      connection="connected"
      environmentStatus="online"
      environmentStatuses={{ env_parent: 'online', env_target: 'offline' }}
      csrfToken="csrf"
      onSessionExpired={onSessionExpired}
    />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const offlineButton = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  expect(offlineButton.disabled).toBe(true)
  expect(screen.getByText(/目标运行环境当前离线，恢复在线后才能从 Web 接管/)).toBeTruthy()
  expect(takeovers).toBe(0)

  view.rerender(
    <DelegationTree
      {...baseProps}
      connection="connected"
      environmentStatus="offline"
      environmentStatuses={{ env_parent: 'offline', env_target: 'online' }}
      csrfToken="csrf"
      onSessionExpired={onSessionExpired}
    />,
  )
  const onlineButton = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  expect(onlineButton.disabled).toBe(false)
  await user.click(onlineButton)
  await waitFor(() => expect(takeovers).toBe(1))
  expect(screen.getByText(/接管已提交，正在核对控制权/)).toBeTruthy()
})

test('目标环境缺失或未知、已撤销给出独立禁用原因', async () => {
  const user = userEvent.setup()
  const root = node(ROOT_ID, 1, {
    target_snapshot: targetSnapshot({ environment_id: 'env_target' }),
    controller_epoch: 3,
  })
  const fetchMock = vi.fn(async () => json(200, page([root])))
  vi.stubGlobal('fetch', fetchMock)
  const view = render(
    <DelegationTree
      {...baseProps}
      environmentStatuses={{ env_other: 'online' }}
      csrfToken="csrf"
      onSessionExpired={vi.fn()}
    />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText(/目标运行环境未在当前环境目录中确认，无法接管/)).toBeTruthy()

  view.rerender(
    <DelegationTree
      {...baseProps}
      environmentStatuses={{ env_other: 'online', env_target: 'revoked' }}
      csrfToken="csrf"
      onSessionExpired={vi.fn()}
    />,
  )
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText(/目标运行环境已撤销，无法从 Web 接管/)).toBeTruthy()
  expect(screen.queryByText(/未在当前环境目录中确认/)).toBeNull()
})

test.each([
  {
    name: '409 stale',
    status: 409,
    body: { error: 'stale_controller_epoch' },
    message: /控制权已被其他客户端更新/,
  },
  {
    name: '200 成功',
    status: 200,
    body: {
      delegation_id: ROOT_ID,
      controller_kind: 'http_browser',
      controller_id: 'browser:alice',
      controller_epoch: 4,
      previous_controller_kind: 'http_browser',
      previous_controller_id: 'browser:alice',
      previous_epoch: 3,
      changed: true,
      event_seq: 5,
      updated_at: 120,
    },
    message: /接管已提交，正在核对控制权/,
  },
  {
    name: '500',
    status: 500,
    body: { error: 'internal_error' },
    message: /服务器暂时无法接管/,
  },
])('节点 A $name 后切到节点 B：B 可接管且不显示 A 的文案', async ({ status, body, message }) => {
  const user = userEvent.setup()
  const nodeA = node(ROOT_ID, 1, {
    delegation_id: 'dlg_a_0123456789abcdef01',
    root_delegation_id: 'dlg_a_0123456789abcdef01',
    controller_epoch: 3,
  })
  const nodeB = node(ROOT_ID, 1, {
    delegation_id: 'dlg_b_0123456789abcdef01',
    root_delegation_id: 'dlg_b_0123456789abcdef01',
    controller_epoch: 3,
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/takeover') && init?.method === 'POST') {
      return json(status, body)
    }
    return json(200, page([nodeA, nodeB]))
  })
  vi.stubGlobal('fetch', fetchMock)
  render(
    <DelegationTree
      {...baseProps}
      connection="connected"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      csrfToken="csrf"
      onSessionExpired={vi.fn()}
    />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  await user.click(within(tree).getByRole('treeitem', { name: /dlg_a_0123456789abcdef01/ }))
  await user.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(message)).toBeTruthy())
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)

  await user.click(within(tree).getByRole('treeitem', { name: /dlg_b_0123456789abcdef01/ }))
  const buttonB = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  expect(buttonB.disabled).toBe(false)
  expect(screen.queryByText(message)).toBeNull()
  expect(screen.queryByRole('button', { name: /仅重新核实控制权/ })).toBeNull()
})

test('BroadcastChannel 通知先清快照再 GET，自投递与非本树条目忽略', async () => {
  const updates: Array<{ knownChildSessionIds: string[]; invalidateChildSessionIds?: string[]; reason?: string }> = []
  const timeline: string[] = []
  class FakeBroadcastChannel {
    name: string
    static instances: FakeBroadcastChannel[] = []
    listeners: Array<(event: MessageEvent<unknown>) => void> = []
    closed = false
    constructor(name: string) {
      this.name = name
      FakeBroadcastChannel.instances.push(this)
    }
    addEventListener(type: string, listener: (event: MessageEvent<unknown>) => void) {
      if (type === 'message') this.listeners.push(listener)
    }
    removeEventListener(type: string, listener: (event: MessageEvent<unknown>) => void) {
      if (type !== 'message') return
      this.listeners = this.listeners.filter((item) => item !== listener)
    }
    close() {
      this.closed = true
    }
    dispatch(data: unknown) {
      for (const listener of this.listeners) listener({ data } as MessageEvent<unknown>)
    }
  }
  vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
  const randomUuid = vi.spyOn(crypto, 'randomUUID').mockReturnValue('00000000-0000-4000-8000-000000000000')
  try {
    const root = node(ROOT_ID, 1, { child_session_id: 'child_bc_0123456789abcdef' })
    let fetchCount = 0
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      fetchCount += 1
      timeline.push('fetch')
      expect(init?.method).toBe('GET')
      return json(200, page([root]))
    })
    vi.stubGlobal('fetch', fetchMock)
    const view = render(
      <DelegationTree
        {...baseProps}
        connection="connected"
        environmentStatuses={{ env_laptop_alice: 'online' }}
        csrfToken="csrf"
        onSessionExpired={vi.fn()}
        onSnapshotUpdate={(update) => {
          timeline.push('snapshot')
          updates.push(update)
        }}
      />,
    )
    await screen.findByRole('tree', { name: '调用树' })
    expect(fetchCount).toBe(1)
    const channel = FakeBroadcastChannel.instances.at(-1)!
    timeline.length = 0
    updates.length = 0

    channel.dispatch({ delegation_id: 'dlg_not_in_this_tree', controller_epoch: 9, source: 'other-tab' })
    await waitFor(() => expect(fetchCount).toBe(1))
    expect(updates).toHaveLength(0)
    expect(timeline).toEqual([])

    channel.dispatch({ delegation_id: ROOT_ID, controller_epoch: 9, source: '00000000-0000-4000-8000-000000000000' })
    await waitFor(() => expect(fetchCount).toBe(1))
    expect(updates).toHaveLength(0)
    expect(timeline).toEqual([])

    channel.dispatch({ delegation_id: ROOT_ID, controller_epoch: 9, source: 'other-tab' })
    await waitFor(() => expect(fetchCount).toBe(2))
    expect(timeline.slice(0, 2)).toEqual(['snapshot', 'fetch'])
    expect(updates[0]?.reason).toBe('broadcast')
    expect(updates[0]?.invalidateChildSessionIds).toContain('child_bc_0123456789abcdef')
    view.unmount()
    expect(channel.closed).toBe(true)
  } finally {
    randomUuid.mockRestore()
  }
})

test('终态与 epoch 0 节点进入 invalidateChildSessionIds，可写节点才进入快照', async () => {
  const updates: Array<{
    snapshots: Array<{ childSessionId: string }>
    knownChildSessionIds: string[]
    invalidateChildSessionIds?: string[]
    reason?: string
  }> = []
  const terminal = node(ROOT_ID, 1, {
    delegation_id: 'dlg_terminal_0123456789ab',
    root_delegation_id: 'dlg_terminal_0123456789ab',
    state: 'succeeded',
    child_session_id: 'child_terminal',
    controller_epoch: 4,
  })
  const zeroEpoch = node(ROOT_ID, 1, {
    delegation_id: 'dlg_zero_0123456789abcdef',
    root_delegation_id: 'dlg_zero_0123456789abcdef',
    state: 'running',
    child_session_id: 'child_zero',
    controller_epoch: 0,
  })
  const writable = node(ROOT_ID, 1, {
    delegation_id: 'dlg_valid_0123456789abcde',
    root_delegation_id: 'dlg_valid_0123456789abcde',
    state: 'running',
    child_session_id: 'child_valid',
    controller_epoch: 5,
  })
  vi.stubGlobal('fetch', vi.fn(async () => json(200, page([terminal, zeroEpoch, writable]))))
  render(
    <DelegationTree
      {...baseProps}
      connection="connected"
      onSessionExpired={vi.fn()}
      onSnapshotUpdate={(update) => updates.push(update)}
    />,
  )
  await screen.findByRole('tree', { name: '调用树' })
  await waitFor(() => expect(updates.length).toBeGreaterThan(0))
  const update = updates.at(-1)!
  expect(update.knownChildSessionIds).toEqual(
    expect.arrayContaining(['child_terminal', 'child_zero', 'child_valid']),
  )
  expect(update.snapshots.map((item) => item.childSessionId)).toEqual(['child_valid'])
  expect(update.invalidateChildSessionIds).toEqual(
    expect.arrayContaining(['child_terminal', 'child_zero']),
  )
  expect(update.invalidateChildSessionIds).not.toContain('child_valid')
  expect(update.reason).toBe('terminal_or_invalid_epoch')
})

test('接管 404 在树级禁用入口且切换节点后仍保持禁用，不循环 POST', async () => {
  const user = userEvent.setup()
  const nodeA = node(ROOT_ID, 1, {
    delegation_id: 'dlg_a_404_0123456789abcd',
    root_delegation_id: 'dlg_a_404_0123456789abcd',
    controller_epoch: 3,
  })
  const nodeB = node(ROOT_ID, 1, {
    delegation_id: 'dlg_b_404_0123456789abcd',
    root_delegation_id: 'dlg_b_404_0123456789abcd',
    controller_epoch: 3,
  })
  let posts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/takeover') && init?.method === 'POST') {
      posts += 1
      return json(404, { error: 'not_found' })
    }
    return json(200, page([nodeA, nodeB]))
  })
  vi.stubGlobal('fetch', fetchMock)
  render(
    <DelegationTree
      {...baseProps}
      connection="connected"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      csrfToken="csrf"
      onSessionExpired={vi.fn()}
    />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  await user.click(within(tree).getByRole('treeitem', { name: /dlg_a_404_0123456789abcd/ }))
  await user.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(screen.getByText(/当前接管接口不可用或委派不存在/)).toBeTruthy())
  expect(posts).toBe(1)
  await user.click(within(tree).getByRole('treeitem', { name: /dlg_b_404_0123456789abcd/ }))
  const buttonB = screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement
  expect(buttonB.disabled).toBe(true)
  expect(screen.getByText(/当前接管接口不可用或委派不存在/)).toBeTruthy()
  expect(posts).toBe(1)
})

test('树投影按 operation.scope 计算未决，current_turn 未决不锁 child', async () => {
  const root = node(ROOT_ID, 1, {
    controller_id: 'account:1',
    controller_epoch: 7,
    cancel_operations: [{
      cancel_id: 'cancel-current', scope: 'current_turn', status: 'accepted', expected_controller_epoch: 7,
      error_code: null, created_at: 1, updated_at: 1, targets: [{ delegation_id: ROOT_ID, outcome: 'pending' }],
    }],
  })
  const fetchMock = vi.fn(async () => json(200, page([root])))
  vi.stubGlobal('fetch', fetchMock)
  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_child_0123456789abcdef: { childSessionId: 'ses_child_0123456789abcdef', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 } }}
      onSessionExpired={vi.fn()}
    />,
  )
  const tree = await screen.findByRole('tree', { name: '调用树' })
  await userEvent.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const detail = screen.getByRole('region', { name: '子会话详情与控制权接管' })
  const cancel = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancel).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancel).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  expect(detail).toBeTruthy()
})

test('树投影按 operation.scope 完整区分 child 未决、tree 子树未决、accepted 无未决与 sealed partially_confirmed 解锁', async () => {
  const user = userEvent.setup()
  const snapshotMap = {
    ses_child_root: { childSessionId: 'ses_child_root', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
    ses_child_sub: { childSessionId: 'ses_child_sub', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
  }

  // Case 1: child scope pending locks child & current_turn, leaves tree unlocked.
  let currentRoots = [
    node(ROOT_ID, 1, {
      controller_id: 'account:1',
      controller_epoch: 7,
      child_session_id: 'ses_child_root',
      cancel_operations: [{
        cancel_id: 'can-child', scope: 'child', status: 'accepted', expected_controller_epoch: 7,
        error_code: null, created_at: 1, updated_at: 1, targets: [{ delegation_id: ROOT_ID, outcome: 'cancelling' }],
      }],
    }),
  ]
  const cancelPosts: Array<Record<string, unknown>> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      cancelPosts.push({ url, body: JSON.parse(String(init.body)), key: new Headers(init.headers).get('Idempotency-Key') })
      return json(200, { cancel_id: 'can-new', status: 'confirmed', targets: [{ delegation_id: ROOT_ID, outcome: 'cancelled' }] })
    }
    return json(200, page(currentRoots))
  })
  vi.stubGlobal('fetch', fetchMock)

  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshotMap}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  let cancel = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancel).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancel).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancel).getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false)

  // Case 2: descendant tree scope pending locks tree & current_turn on root, leaves child unlocked.
  currentRoots = [
    node(ROOT_ID, 1, {
      controller_id: 'account:1',
      controller_epoch: 7,
      child_session_id: 'ses_child_root',
      cancel_operations: [],
      children: [
        node(CHILD_ID, 2, {
          parent_delegation_id: ROOT_ID,
          controller_id: 'account:1',
          controller_epoch: 7,
          child_session_id: 'ses_child_sub',
          cancel_operations: [{
            cancel_id: 'can-subtree', scope: 'tree', status: 'accepted', expected_controller_epoch: 7,
            error_code: null, created_at: 2, updated_at: 2, targets: [{ delegation_id: CHILD_ID, outcome: 'pending' }],
          }],
        }),
      ],
    }),
  ]
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      refreshNonce={1}
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshotMap}
      onSessionExpired={vi.fn()}
    />,
  )
  await waitFor(() => expect((within(screen.getByRole('region', { name: '取消控制' })).getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true))
  cancel = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancel).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancel).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)

  // Case 3: accepted with NO pending/cancelling & sealed partially_confirmed unlock all scopes and allow explicit new key POST.
  currentRoots = [
    node(ROOT_ID, 1, {
      controller_id: 'account:1',
      controller_epoch: 7,
      child_session_id: 'ses_child_root',
      cancel_operations: [
        {
          cancel_id: 'can-acc-sealed', scope: 'tree', status: 'accepted', expected_controller_epoch: 7,
          error_code: null, created_at: 3, updated_at: 3, targets: [{ delegation_id: ROOT_ID, outcome: 'epoch_fenced' }],
        },
        {
          cancel_id: 'can-part-sealed', scope: 'child', status: 'partially_confirmed', expected_controller_epoch: 7,
          error_code: null, created_at: 4, updated_at: 4, targets: [
            { delegation_id: ROOT_ID, outcome: 'cancelled' },
            { delegation_id: CHILD_ID, outcome: 'epoch_fenced' },
          ],
        },
      ],
    }),
  ]
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      refreshNonce={2}
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshotMap}
      onSessionExpired={vi.fn()}
    />,
  )
  await waitFor(() => expect((within(screen.getByRole('region', { name: '取消控制' })).getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false))
  cancel = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancel).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(false)
  expect((within(cancel).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  await user.click(within(cancel).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(cancelPosts).toHaveLength(1))
  expect(cancelPosts[0]!.key).toBeTruthy()
})

test('树级真实取消集成：root/child/grandchild、POST 到共享 GET 收敛、保留 operation result 与切换委派清空、不触发 detail reload', async () => {
  const user = userEvent.setup()
  const onTakeoverRefresh = vi.fn()
  let rootState = 'running'
  let treeGets = 0
  const postCalls: Array<{ url: string; body: Record<string, unknown>; epochHeader: string | null }> = []
  let gateSecondGet: ReturnType<typeof deferred<Response>> | null = null

  const buildRoots = () => [
    node(ROOT_ID, 1, {
      state: rootState,
      controller_id: 'account:1',
      controller_epoch: 7,
      child_session_id: 'ses_root',
      children: [
        node(CHILD_ID, 2, {
          parent_delegation_id: ROOT_ID,
          controller_id: 'account:1',
          controller_epoch: 7,
          child_session_id: 'ses_child',
          children: [
            node(GRAND_ID, 3, {
              parent_delegation_id: CHILD_ID,
              controller_id: 'account:1',
              controller_epoch: 7,
              child_session_id: 'ses_grand',
            }),
          ],
        }),
      ],
    }),
  ]

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      postCalls.push({
        url,
        body: JSON.parse(String(init.body)) as Record<string, unknown>,
        epochHeader: new Headers(init.headers).get('X-Controller-Epoch'),
      })
      return json(202, {
        cancel_id: url.includes(GRAND_ID) ? 'can_grand' : 'can_root',
        status: 'accepted',
        targets: [{ delegation_id: url.includes(GRAND_ID) ? GRAND_ID : ROOT_ID, outcome: 'pending' }],
      })
    }
    treeGets += 1
    if (treeGets === 2 && gateSecondGet) return gateSecondGet.promise
    return json(200, page(buildRoots()))
  })
  vi.stubGlobal('fetch', fetchMock)

  const snapshots = {
    ses_root: { childSessionId: 'ses_root', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
    ses_child: { childSessionId: 'ses_child', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
    ses_grand: { childSessionId: 'ses_grand', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
  }

  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onTakeoverRefresh={onTakeoverRefresh}
      onSessionExpired={vi.fn()}
    />,
  )

  const tree = await screen.findByRole('tree', { name: '调用树' })
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))

  // Gate the post-cancel shared GET to verify busy remains active until GET resolves.
  gateSecondGet = deferred<Response>()
  const cancelRoot = screen.getByRole('region', { name: '取消控制' })
  await user.click(within(cancelRoot).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(postCalls).toHaveLength(1))
  expect(postCalls[0]).toEqual({
    url: `/api/delegations/${ROOT_ID}/cancel`,
    body: { scope: 'tree', expected_controller_epoch: 7 },
    epochHeader: '7',
  })
  expect(within(cancelRoot).getByText('can_root')).toBeTruthy()
  expect((within(cancelRoot).getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  // Resolve shared GET still returning running: operation result preserved, button re-enabled, ZERO detail reload!
  await act(async () => {
    gateSecondGet!.resolve(json(200, page(buildRoots())))
    await gateSecondGet!.promise
  })
  await waitFor(() => expect((within(cancelRoot).getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(false))
  expect(within(cancelRoot).getByText('can_root')).toBeTruthy()
  expect(onTakeoverRefresh).not.toHaveBeenCalled()
  expect(treeGets).toBe(2)

  // Switch to grandchild -> old root operation result cleared; tree radio disabled for non-root; child cancel succeeds!
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(GRAND_ID) }))
  const cancelGrand = screen.getByRole('region', { name: '取消控制' })
  expect(within(cancelGrand).queryByText('can_root')).toBeNull()
  expect((within(cancelGrand).getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancelGrand).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(false)
  await user.click(within(cancelGrand).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(postCalls).toHaveLength(2))
  expect(postCalls[1]).toEqual({
    url: `/api/delegations/${GRAND_ID}/cancel`,
    body: { scope: 'child', expected_controller_epoch: 7 },
    epochHeader: '7',
  })
  expect(await within(cancelGrand).findByText('can_grand')).toBeTruthy()

  // Switch back to root and converge authoritative projection to terminal 'cancelled'.
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  rootState = 'cancelled'
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      refreshNonce={1}
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onTakeoverRefresh={onTakeoverRefresh}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(await within(screen.getByRole('region', { name: '取消控制' })).findByText('会话已结束，不能继续操作。')).toBeTruthy()
  expect(within(screen.getByRole('region', { name: '取消控制' })).queryByRole('button', { name: /取消控制/ })).toBeNull()
})

test('树级身份门控：parent_session、http_token 与非法 http_browser 禁发 POST，接管为 http_browser/account:1 后解锁取消', async () => {
  const user = userEvent.setup()
  let takenOver = false
  let cancelPosts = 0

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === `/api/delegations/${ROOT_ID}/takeover` && init?.method === 'POST') {
      takenOver = true
      return json(200, { delegation_id: ROOT_ID, controller_kind: 'http_browser', controller_id: 'account:1', controller_epoch: 4 })
    }
    if (url.endsWith('/cancel')) {
      cancelPosts += 1
      return json(200, { cancel_id: 'can_after_takeover', status: 'confirmed', targets: [{ delegation_id: ROOT_ID, outcome: 'cancelled' }] })
    }
    return json(200, page([
      node(ROOT_ID, 1, {
        controller_kind: takenOver ? 'http_browser' : 'parent_session',
        controller_id: takenOver ? 'account:1' : 'clw_ses_a',
        controller_epoch: takenOver ? 4 : 1,
        child_session_id: 'ses_root',
        children: [
          node(CHILD_ID, 2, {
            parent_delegation_id: ROOT_ID,
            controller_kind: 'http_token',
            controller_id: 'token:1',
            controller_epoch: 2,
            children: [
              node(GRAND_ID, 3, {
                parent_delegation_id: CHILD_ID,
                controller_kind: 'http_browser',
                controller_id: 'browser:alice',
                controller_epoch: 2,
              }),
            ],
          }),
        ],
      }),
    ]))
  })
  vi.stubGlobal('fetch', fetchMock)

  const snapshots: Record<string, { childSessionId: string; controllerKind: string; controllerId: string; controllerEpoch: number }> = {}
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSnapshotUpdate={(u) => {
        for (const s of u.snapshots) snapshots[s.childSessionId] = s
      }}
      onSessionExpired={vi.fn()}
    />,
  )

  const tree = await screen.findByRole('tree', { name: '调用树' })
  // Check parent_session, http_token, and illegal http_browser -> all show 请先接管控制权 with 0 cancel controls.
  for (const id of [ROOT_ID, CHILD_ID, GRAND_ID]) {
    await user.click(within(tree).getByRole('treeitem', { name: new RegExp(id) }))
    const cancel = screen.getByRole('region', { name: '取消控制' })
    expect(within(cancel).getByText('请先接管控制权')).toBeTruthy()
    expect(within(cancel).queryByRole('button', { name: /取消控制/ })).toBeNull()
    expect(cancel.querySelectorAll('input')).toHaveLength(0)
  }
  expect(cancelPosts).toBe(0)

  // Perform real takeover on ROOT_ID -> tree refreshes to http_browser/account:1 epoch 4, updating snapshot -> cancel unlocks!
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  await user.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(snapshots.ses_root?.controllerEpoch).toBe(4))
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ...snapshots }}
      onSessionExpired={vi.fn()}
    />,
  )
  const cancelAfter = screen.getByRole('region', { name: '取消控制' })
  const btn = within(cancelAfter).getByRole('button', { name: /取消控制/ }) as HTMLButtonElement
  expect(btn.disabled).toBe(false)
  await user.click(btn)
  await waitFor(() => expect(cancelPosts).toBe(1))
})

test('树级 submitting 与 tombstone 门控：submitting 无快照可取消，tombstone 只阻断 running child/tree 不阻断 current_turn', async () => {
  const user = userEvent.setup()
  const postCalls: Array<{ url: string; body: Record<string, unknown>; epochHeader: string | null }> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      postCalls.push({
        url,
        body: JSON.parse(String(init.body)) as Record<string, unknown>,
        epochHeader: new Headers(init.headers).get('X-Controller-Epoch'),
      })
      return json(200, { cancel_id: 'can_ok', status: 'confirmed', targets: [] })
    }
    return json(200, page([
      node(ROOT_ID, 1, {
        state: 'submitting',
        child_session_id: null,
        child_request_id: null,
        controller_id: 'account:1',
        controller_epoch: 5,
        children: [
          node(CHILD_ID, 2, {
            parent_delegation_id: ROOT_ID,
            state: 'running',
            child_session_id: 'ses_tombstoned',
            child_request_id: 'creq_1',
            controller_id: 'account:1',
            controller_epoch: 5,
          }),
        ],
      }),
    ]))
  })
  vi.stubGlobal('fetch', fetchMock)

  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_tombstoned: { childSessionId: 'ses_tombstoned', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 5 } }}
      tombstonedChildSessionIds={['ses_tombstoned']}
      onSessionExpired={vi.fn()}
    />,
  )

  const tree = await screen.findByRole('tree', { name: '调用树' })

  // 1) submitting root: current_turn disabled, tree enabled without snapshot or X-Controller-Epoch header.
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const cancelRoot = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancelRoot).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancelRoot).getByRole('radio', { name: '整棵树' }) as HTMLInputElement).disabled).toBe(false)
  await user.click(within(cancelRoot).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(postCalls).toHaveLength(1))
  expect(postCalls[0]).toEqual({
    url: `/api/delegations/${ROOT_ID}/cancel`,
    body: { scope: 'tree', expected_controller_epoch: 5 },
    epochHeader: null,
  })

  // 2) running child with tombstone: child radio disabled even after switching to current_turn; current_turn submits without header.
  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(CHILD_ID) }))
  const cancelChild = screen.getByRole('region', { name: '取消控制' })
  expect((within(cancelChild).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancelChild).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(false)
  await user.click(within(cancelChild).getByRole('radio', { name: '当前轮次' }))
  expect((within(cancelChild).getByRole('radio', { name: '单个子会话' }) as HTMLInputElement).disabled).toBe(true)
  await user.click(within(cancelChild).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(postCalls).toHaveLength(2))
  expect(postCalls[1]).toEqual({
    url: `/api/delegations/${CHILD_ID}/cancel`,
    body: { scope: 'current_turn', expected_controller_epoch: 5 },
    epochHeader: null,
  })
})

test('树级权威终态：初始 GET、409 already_terminal 等待最新 GET 隐藏入口与重开树 GET', async () => {
  const user = userEvent.setup()
  let state = 'running'
  let gets = 0
  const secondGetGate = deferred<Response>()

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      state = 'succeeded'
      return json(409, { error: 'already_terminal' })
    }
    gets += 1
    if (gets === 2) return secondGetGate.promise
    return json(200, page([node(ROOT_ID, 1, { state, controller_id: 'account:1', controller_epoch: 7 })]))
  })
  vi.stubGlobal('fetch', fetchMock)

  const snapshots = {
    ses_child_0123456789abcdef: { childSessionId: 'ses_child_0123456789abcdef', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 },
  }
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )

  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const cancel = screen.getByRole('region', { name: '取消控制' })
  await user.click(within(cancel).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(gets).toBe(2))
  // While authoritative GET is in flight, button stays rendered (disabled) — POST alone never fabricates terminal.
  expect(within(cancel).getByText('委派已结束，请以最新调用树为准。')).toBeTruthy()
  expect((within(cancel).getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)

  // Latest GET returns authoritative terminal 'succeeded' -> entry hidden!
  await act(async () => {
    secondGetGate.resolve(json(200, page([node(ROOT_ID, 1, { state: 'succeeded', controller_id: 'account:1', controller_epoch: 7 })])))
    await secondGetGate.promise
  })
  expect(await within(screen.getByRole('region', { name: '取消控制' })).findByText('会话已结束，不能继续操作。')).toBeTruthy()
  expect(within(screen.getByRole('region', { name: '取消控制' })).queryByRole('button', { name: /取消控制/ })).toBeNull()

  // Reopen tree (unmount & remount) -> initial GET returns terminal and immediately hides controls.
  view.unmount()
  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  expect(within(screen.getByRole('region', { name: '取消控制' })).getByText('会话已结束，不能继续操作。')).toBeTruthy()
  expect(within(screen.getByRole('region', { name: '取消控制' })).queryByRole('button', { name: /取消控制/ })).toBeNull()
  expect(gets).toBe(3)
})

test('树级 stale_controller_epoch：实际变化仅一次共享 GET 并失效旧 child 快照；未变化不写 tombstone 且 current_turn 不循环', async () => {
  const user = userEvent.setup()

  // Case A: Real controller epoch change (7 -> 8) -> EXACTLY 1 shared GET (no double GET!) + invalidateChildSessionIds includes child id.
  let epochA = 7
  let getsA = 0
  let postsA = 0
  const updatesA: Array<{ invalidateChildSessionIds?: string[]; reason?: string }> = []
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      postsA += 1
      epochA = 8
      return json(409, { error: 'stale_controller_epoch' })
    }
    getsA += 1
    return json(200, page([node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: epochA, child_session_id: 'ses_stale_a' })]))
  }))

  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_stale_a: { childSessionId: 'ses_stale_a', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 } }}
      onSnapshotUpdate={(u) => updatesA.push({ invalidateChildSessionIds: u.invalidateChildSessionIds, reason: u.reason })}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  await user.click(within(screen.getByRole('region', { name: '取消控制' })).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(getsA).toBe(2))
  // Allow microtasks to settle and verify there is NO second GET triggered!
  await act(async () => { await Promise.resolve() })
  expect(getsA).toBe(2)
  expect(postsA).toBe(1)
  const lastUpdateA = updatesA.at(-1)!
  expect(lastUpdateA.reason).toBe('stale_controller_epoch')
  expect(lastUpdateA.invalidateChildSessionIds).toEqual(['ses_stale_a'])

  // Case B: Unchanged identity/epoch after stale_controller_epoch on current_turn -> 1 shared GET, NO tombstone, blocks current_turn to prevent POST->GET->POST loop!
  cleanup()
  let getsB = 0
  let postsB = 0
  const updatesB: Array<{ invalidateChildSessionIds?: string[]; reason?: string }> = []
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      postsB += 1
      return json(409, { error: 'stale_controller_epoch' })
    }
    getsB += 1
    return json(200, page([node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 7, child_session_id: 'ses_stale_b' })]))
  }))

  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_stale_b: { childSessionId: 'ses_stale_b', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 } }}
      onSnapshotUpdate={(u) => updatesB.push({ invalidateChildSessionIds: u.invalidateChildSessionIds, reason: u.reason })}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const cancelB = screen.getByRole('region', { name: '取消控制' })
  await user.click(within(cancelB).getByRole('radio', { name: '当前轮次' }))
  await user.click(within(cancelB).getByRole('button', { name: /取消控制/ }))
  expect(await within(cancelB).findByText('请先接管控制权')).toBeTruthy()
  expect(getsB).toBe(2)
  expect(postsB).toBe(1)
  // Snapshot preserved, ZERO tombstone invalidations!
  expect(updatesB.at(-1)!.invalidateChildSessionIds).toEqual([])
  expect(updatesB.at(-1)!.reason).toBeUndefined()
  // All scopes including current_turn disabled; clicking again cannot send another POST!
  expect((within(cancelB).getByRole('radio', { name: '当前轮次' }) as HTMLInputElement).disabled).toBe(true)
  expect((within(cancelB).getByRole('button', { name: /取消控制/ }) as HTMLButtonElement).disabled).toBe(true)
  fireEvent.click(within(cancelB).getByRole('button', { name: /取消控制/ }))
  expect(postsB).toBe(1)
})

test('树级 409 invalid_state_transition 仅观察一次且不写 tombstone，401 只回调会话失效不写 tombstone 不刷新', async () => {
  const user = userEvent.setup()

  // 1) 409 invalid_state_transition -> 1 observation GET, 0 retries, no tombstone.
  let gets = 0
  let posts = 0
  const updates: Array<{ invalidateChildSessionIds?: string[]; reason?: string }> = []
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      posts += 1
      return json(409, { error: 'invalid_state_transition' })
    }
    gets += 1
    return json(200, page([node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 7 })]))
  }))

  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_child_0123456789abcdef: { childSessionId: 'ses_child_0123456789abcdef', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 } }}
      onSnapshotUpdate={(u) => updates.push({ invalidateChildSessionIds: u.invalidateChildSessionIds, reason: u.reason })}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const cancel = screen.getByRole('region', { name: '取消控制' })
  await user.click(within(cancel).getByRole('radio', { name: '当前轮次' }))
  await user.click(within(cancel).getByRole('button', { name: /取消控制/ }))
  expect(await within(cancel).findByText('当前状态不允许此范围的取消。')).toBeTruthy()
  expect(posts).toBe(1)
  expect(gets).toBe(2)
  expect(updates.every((u) => (u.invalidateChildSessionIds ?? []).length === 0)).toBe(true)

  // 2) 401 -> calls onSessionExpired once, 0 extra tree GETs, 0 snapshot tombstone updates after initial load.
  cleanup()
  let gets401 = 0
  const updates401: Array<{ invalidateChildSessionIds?: string[]; reason?: string }> = []
  const onSessionExpired = vi.fn()
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/cancel') && init?.method === 'POST') {
      return json(401, { error: 'session_expired' })
    }
    gets401 += 1
    return json(200, page([node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 7 })]))
  }))
  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_child_0123456789abcdef: { childSessionId: 'ses_child_0123456789abcdef', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 7 } }}
      onSnapshotUpdate={(u) => updates401.push({ invalidateChildSessionIds: u.invalidateChildSessionIds, reason: u.reason })}
      onSessionExpired={onSessionExpired}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  expect(updates401).toHaveLength(1)
  await user.click(within(screen.getByRole('region', { name: '取消控制' })).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
  expect(gets401).toBe(1)
  expect(updates401).toHaveLength(1)
})

test('树级分页刷新：取消第 2 页选中节点后刷新重置回第 1 页安全处理，不假设节点仍在首页', async () => {
  const user = userEvent.setup()
  const ROOT_PAGE2 = 'dlg_page2_0123456789abcdef'
  let page1Gets = 0
  let cancelPosts = 0

  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === `/api/delegations/${ROOT_PAGE2}/cancel` && init?.method === 'POST') {
      cancelPosts += 1
      return json(200, { cancel_id: 'can_p2', status: 'confirmed', targets: [{ delegation_id: ROOT_PAGE2, outcome: 'cancelled' }] })
    }
    if (url.includes('cursor=c2')) {
      return json(200, page([
        node(ROOT_PAGE2, 1, { root_delegation_id: ROOT_PAGE2, controller_id: 'account:1', controller_epoch: 6, child_session_id: 'ses_p2' }),
      ], { has_more: false, next_cursor: null }))
    }
    page1Gets += 1
    return json(200, page([
      node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 6, child_session_id: 'ses_p1' }),
    ], { has_more: true, next_cursor: 'c2' }))
  }))

  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{
        ses_p1: { childSessionId: 'ses_p1', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 6 },
        ses_p2: { childSessionId: 'ses_p2', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 6 },
      }}
      onSessionExpired={vi.fn()}
    />,
  )

  await screen.findByRole('tree', { name: '调用树' })
  await user.click(screen.getByRole('button', { name: '加载更多' }))
  const page2Item = await screen.findByRole('treeitem', { name: new RegExp(ROOT_PAGE2) })
  await user.click(page2Item)
  await user.click(within(screen.getByRole('region', { name: '取消控制' })).getByRole('button', { name: /取消控制/ }))

  await waitFor(() => expect(cancelPosts).toBe(1))
  await waitFor(() => expect(page1Gets).toBe(2))
  // Page 1 refresh does not contain page-2 node -> falls back safely to unselected prompt without crash.
  expect(screen.getByText('从调用树选择一个节点查看只读详情。')).toBeTruthy()
})

test('树级 focus、visibility、reconnect、初始挂载、重开树与 BroadcastChannel 共用一次 refresh generation 防双 GET', async () => {
  const listeners: Array<(event: MessageEvent<unknown>) => void> = []
  class SharedFakeBroadcastChannel {
    postMessage = vi.fn()
    close = vi.fn()
    addEventListener(_type: string, cb: (event: MessageEvent<unknown>) => void) {
      listeners.push(cb)
    }
    removeEventListener() {}
  }
  vi.stubGlobal('BroadcastChannel', SharedFakeBroadcastChannel)

  let treeGets = 0
  vi.stubGlobal('fetch', vi.fn(async () => {
    treeGets += 1
    return json(200, page([node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 7 })]))
  }))

  const view = render(
    <DelegationTree
      {...baseProps}
      connection="reconnecting"
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      onSessionExpired={vi.fn()}
    />,
  )
  await screen.findByRole('tree', { name: '调用树' })
  expect(treeGets).toBe(1)

  // Fire reconnect + focus + visibilitychange + remote BroadcastChannel in the same burst -> coalesces to EXACTLY 1 shared GET!
  act(() => {
    view.rerender(
      <DelegationTree
        {...baseProps}
        connection="connected"
        csrfToken="csrf"
        environmentStatuses={{ env_laptop_alice: 'online' }}
        onSessionExpired={vi.fn()}
      />,
    )
    fireEvent.focus(window)
    fireEvent(document, new Event('visibilitychange'))
    for (const listener of listeners) {
      listener(new MessageEvent('message', { data: { delegation_id: ROOT_ID, scope: 'tree', source: 'remote-tab', refresh: true } }))
    }
  })

  await waitFor(() => expect(treeGets).toBe(2))
  await act(async () => { await Promise.resolve() })
  expect(treeGets).toBe(2)

  // Reopen tree (unmount & mount) starts a clean single GET.
  view.unmount()
  render(
    <DelegationTree
      {...baseProps}
      connection="connected"
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      onSessionExpired={vi.fn()}
    />,
  )
  await screen.findByRole('tree', { name: '调用树' })
  expect(treeGets).toBe(3)
})

test('树级队列补充集成：root/child 隔离 FIFO、seq ASC、七态与白名单 error_code 安全展示，以及 Tree GET 9 字段严格拒收', async () => {
  const user = userEvent.setup()

  // 1) Tree GET rejects queued_supplements rows with extra POST-only fields or missing fields.
  const badVariants = [
    [
      {
        queue_id: 'qsup_extra',
        seq: 1,
        state: 'queued',
        text: 'bad-extra',
        controller_epoch: 4,
        error_code: null,
        materialized_request_id: null,
        created_at: 10,
        updated_at: 10,
        delegation_id: ROOT_ID,
      },
    ],
    [
      {
        queue_id: 'qsup_missing',
        seq: 1,
        state: 'queued',
        text: 'missing-updated-at',
        controller_epoch: 4,
        error_code: null,
        materialized_request_id: null,
        created_at: 10,
      },
    ],
  ]
  for (const badQueue of badVariants) {
    vi.stubGlobal('fetch', vi.fn(async () => json(200, page([node(ROOT_ID, 1, { queued_supplements: badQueue })]))))
    const view = render(<DelegationTree {...baseProps} onSessionExpired={vi.fn()} />)
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('调用树响应格式无效')
    expect(screen.queryByRole('tree')).toBeNull()
    view.unmount()
  }

  // 2) Valid 9-field rows on root and child render isolated FIFO sorted by seq ASC with safe error_code copy.
  const rootWithQueue = node(ROOT_ID, 1, {
    controller_id: 'account:1',
    controller_epoch: 4,
    queued_supplements: [
      {
        queue_id: 'qsup_r2',
        seq: 2,
        state: 'failed',
        text: 'root second',
        controller_epoch: 4,
        error_code: 'RAW_SQL_INTERNAL_DETAIL',
        materialized_request_id: null,
        created_at: 121,
        updated_at: 122,
      },
      {
        queue_id: 'qsup_r1',
        seq: 1,
        state: 'uncertain',
        text: 'root first',
        controller_epoch: 4,
        error_code: 'delegation_uncertain',
        materialized_request_id: null,
        created_at: 120,
        updated_at: 120,
      },
    ],
    children: [
      node(CHILD_ID, 2, {
        parent_delegation_id: ROOT_ID,
        controller_id: 'account:1',
        controller_epoch: 4,
        child_session_id: 'ses_child_2',
        queued_supplements: [
          {
            queue_id: 'qsup_c1',
            seq: 1,
            state: 'materialized',
            text: 'child only item',
            controller_epoch: 4,
            error_code: null,
            materialized_request_id: 'req_child_mat_1',
            created_at: 130,
            updated_at: 131,
          },
        ],
      }),
    ],
  })
  vi.stubGlobal('fetch', vi.fn(async () => json(200, page([rootWithQueue]))))
  render(<DelegationTree {...baseProps} csrfToken="csrf" environmentStatuses={{ env_laptop_alice: 'online' }} onSessionExpired={vi.fn()} />)
  const tree = await screen.findByRole('tree', { name: '调用树' })

  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const supplementRegion = screen.getByRole('region', { name: '下一轮补充' })
  const rootItems = within(within(supplementRegion).getByRole('list', { name: 'queued_supplements 列表' })).getAllByRole('listitem')
  expect(rootItems.map((el) => el.textContent?.match(/seq (\d+)/)?.[1])).toEqual(['1', '2'])
  expect(rootItems[0]?.textContent).toContain('结果未确认（uncertain）')
  expect(rootItems[0]?.textContent).toContain('结果未确认，委派状态不确定')
  expect(rootItems[1]?.textContent).toContain('失败（failed）')
  expect(rootItems[1]?.textContent).toContain('队列项失败，错误详情不可用')
  expect(rootItems[1]?.textContent).not.toContain('RAW_SQL_INTERNAL_DETAIL')

  await user.click(within(tree).getByRole('treeitem', { name: new RegExp(CHILD_ID) }))
  const childSupplement = screen.getByRole('region', { name: '下一轮补充' })
  expect(within(childSupplement).getByText('child only item')).toBeTruthy()
  expect(within(childSupplement).queryByText('root first')).toBeNull()
  expect(within(childSupplement).getByText('materialized_request_id：req_child_mat_1')).toBeTruthy()
})

test('树级队列补充：真实 POST 到共享 GET 权威刷新、满 16 阻断、历史项不占额度与 POST 后 GET 失败固定文案', async () => {
  const user = userEvent.setup()
  let treeGets = 0
  let failNextGet = false
  let queue: Array<Record<string, unknown>> = [
    {
      queue_id: 'qsup_hist_mat',
      seq: 1,
      state: 'materialized',
      text: '已物化历史项',
      controller_epoch: 5,
      error_code: null,
      materialized_request_id: 'req_hist_1',
      created_at: 100,
      updated_at: 101,
    },
  ]
  const postCalls: Array<{ url: string; body: Record<string, unknown>; epochHeader: string | null }> = []

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.endsWith('/supplements') && init?.method === 'POST') {
        const body = JSON.parse(String(init.body)) as { text: string; expected_controller_epoch: number }
        postCalls.push({
          url,
          body,
          epochHeader: new Headers(init.headers).get('X-Controller-Epoch'),
        })
        const nextSeq = queue.length + 1
        const newRow = {
          queue_id: `qsup_new_${nextSeq}`,
          seq: nextSeq,
          state: 'queued',
          text: body.text,
          controller_epoch: 5,
          error_code: null,
          materialized_request_id: null,
          created_at: 200 + nextSeq,
          updated_at: 200 + nextSeq,
        }
        queue = [...queue, newRow]
        return json(202, {
          delegation_id: ROOT_ID,
          child_session_id: 'ses_child_0123456789abcdef',
          ...newRow,
          idempotent_replay: false,
        })
      }
      treeGets += 1
      if (failNextGet) {
        return json(500, { error: 'internal_error' })
      }
      return json(200, page([
        node(ROOT_ID, 1, {
          state: 'waiting',
          controller_id: 'account:1',
          controller_epoch: 5,
          queued_supplements: queue,
        }),
      ]))
    }),
  )

  const snapshots = {
    ses_child_0123456789abcdef: {
      childSessionId: 'ses_child_0123456789abcdef',
      controllerKind: 'http_browser',
      controllerId: 'account:1',
      controllerEpoch: 5,
    },
  }

  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )

  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const region = screen.getByRole('region', { name: '下一轮补充' })
  expect(within(region).getByText('活跃队列 0 / 16')).toBeTruthy()

  await user.type(within(region).getByLabelText('补充到下一轮'), '树级真实下一轮补充')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(postCalls).toHaveLength(1))
  expect(postCalls[0]).toEqual({
    url: `/api/delegations/${ROOT_ID}/supplements`,
    body: { text: '树级真实下一轮补充', expected_controller_epoch: 5 },
    epochHeader: '5',
  })
  await waitFor(() => expect(treeGets).toBe(2))
  expect(await within(region).findByText('树级真实下一轮补充')).toBeTruthy()
  expect(within(region).getByText('活跃队列 1 / 16')).toBeTruthy()

  // Post-202 shared GET fails -> fixed message and returns to ready without auto-GET loop.
  failNextGet = true
  await user.type(within(region).getByLabelText('补充到下一轮'), '刷新失败场景')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() =>
    expect(within(region).getByText(/已接受，但权威队列刷新失败，请手动刷新核对/)).toBeTruthy(),
  )
  expect(region.getAttribute('data-phase')).toBe('ready')
  expect(treeGets).toBe(3)

  // Authoritative projection reaches 16 active items -> composer hidden, '队列已满' shown, FIFO preserved.
  failNextGet = false
  queue = Array.from({ length: 16 }, (_, i) => ({
    queue_id: `qsup_full_${i + 1}`,
    seq: i + 1,
    state: 'queued',
    text: `active #${i + 1}`,
    controller_epoch: 5,
    error_code: null,
    materialized_request_id: null,
    created_at: 300 + i,
    updated_at: 300 + i,
  }))
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      refreshNonce={1}
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  await waitFor(() => expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('队列已满')).toBeTruthy())
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).queryByLabelText('补充到下一轮')).toBeNull()
})

test('树级队列补充环境与连接门控：父在线/目标离线禁用，父离线/目标在线可提交，目标缺失/撤销与 connecting/reconnecting 禁发 POST', async () => {
  const user = userEvent.setup()
  let supplementPosts = 0
  const root = node(ROOT_ID, 1, {
    state: 'running',
    controller_id: 'account:1',
    controller_epoch: 6,
    target_snapshot: targetSnapshot({ environment_id: 'env_target' }),
  })
  const snapshots = {
    ses_child_0123456789abcdef: {
      childSessionId: 'ses_child_0123456789abcdef',
      controllerKind: 'http_browser',
      controllerId: 'account:1',
      controllerEpoch: 6,
    },
  }
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.endsWith('/supplements') && init?.method === 'POST') {
        supplementPosts += 1
        const body = JSON.parse(String(init.body)) as { text: string }
        return json(202, {
          delegation_id: ROOT_ID,
          child_session_id: 'ses_child_0123456789abcdef',
          queue_id: 'qsup_env_ok',
          seq: 1,
          state: 'queued',
          text: body.text,
          controller_epoch: 6,
          error_code: null,
          materialized_request_id: null,
          idempotent_replay: false,
          created_at: 100,
          updated_at: 100,
        })
      }
      return json(200, page([root]))
    }),
  )

  // 1) Parent online, target offline -> disabled, POST=0
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      connection="connected"
      environmentStatus="online"
      environmentStatuses={{ env_parent: 'online', env_target: 'offline' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  let region = screen.getByRole('region', { name: '下一轮补充' })
  expect(within(region).getByText('目标运行环境未在线或未在当前环境目录中确认')).toBeTruthy()
  expect(within(region).queryByLabelText('补充到下一轮')).toBeNull()

  // 2) Target missing from directory -> disabled, POST=0
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      connection="connected"
      environmentStatus="online"
      environmentStatuses={{ env_parent: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(region).getByText('目标运行环境未在线或未在当前环境目录中确认')).toBeTruthy()
  expect(within(region).queryByLabelText('补充到下一轮')).toBeNull()

  // 3) Target revoked -> disabled, POST=0
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      connection="connected"
      environmentStatus="online"
      environmentStatuses={{ env_target: 'revoked' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(region).getByText('目标运行环境未在线或未在当前环境目录中确认')).toBeTruthy()
  expect(within(region).queryByLabelText('补充到下一轮')).toBeNull()

  // 4) connection connecting / reconnecting -> fixed notice, POST=0
  for (const conn of ['connecting', 'reconnecting'] as const) {
    view.rerender(
      <DelegationTree
        {...baseProps}
        csrfToken="csrf"
        connection={conn}
        environmentStatus="online"
        environmentStatuses={{ env_target: 'online' }}
        controllerSnapshots={snapshots}
        onSessionExpired={vi.fn()}
      />,
    )
    expect(within(region).getByText('连接尚未就绪，请连接后重试')).toBeTruthy()
    expect(within(region).queryByLabelText('补充到下一轮')).toBeNull()
  }
  expect(supplementPosts).toBe(0)

  // 5) Parent offline, target online & connected -> enabled and POST succeeds!
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      connection="connected"
      environmentStatus="offline"
      environmentStatuses={{ env_parent: 'offline', env_target: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  region = screen.getByRole('region', { name: '下一轮补充' })
  await user.type(within(region).getByLabelText('补充到下一轮'), '父离线但目标在线')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(supplementPosts).toBe(1))
})

test('树级队列补充身份与快照门控：takeover 变为 http_browser/account:1 解锁，缺快照/tombstone/mismatch 禁用且 POST=0', async () => {
  const user = userEvent.setup()
  let takenOver = false
  let supplementPosts = 0

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.endsWith('/takeover') && init?.method === 'POST') {
        takenOver = true
        return json(200, {
          delegation_id: ROOT_ID,
          controller_kind: 'http_browser',
          controller_id: 'account:1',
          controller_epoch: 4,
          previous_controller_kind: 'parent_session',
          previous_controller_id: 'clw_ses_a',
          previous_epoch: 1,
          changed: true,
          event_seq: 9,
          updated_at: 120,
        })
      }
      if (url.endsWith('/supplements') && init?.method === 'POST') {
        supplementPosts += 1
        return json(202, {
          delegation_id: ROOT_ID,
          child_session_id: 'ses_root_snap',
          queue_id: 'qsup_after_takeover',
          seq: 1,
          state: 'queued',
          text: '接管后补充',
          controller_epoch: 4,
          error_code: null,
          materialized_request_id: null,
          idempotent_replay: false,
          created_at: 130,
          updated_at: 130,
        })
      }
      return json(200, page([
        node(ROOT_ID, 1, {
          controller_kind: takenOver ? 'http_browser' : 'parent_session',
          controller_id: takenOver ? 'account:1' : 'clw_ses_a',
          controller_epoch: takenOver ? 4 : 1,
          child_session_id: 'ses_root_snap',
        }),
      ]))
    }),
  )

  const snapshots: Record<string, { childSessionId: string; controllerKind: string; controllerId: string; controllerEpoch: number }> = {}
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSnapshotUpdate={(u) => {
        for (const s of u.snapshots) snapshots[s.childSessionId] = s
      }}
      onSessionExpired={vi.fn()}
    />,
  )

  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('请先接管控制权')).toBeTruthy()
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).queryByLabelText('补充到下一轮')).toBeNull()

  // Perform takeover -> refreshes tree to http_browser/account:1 epoch 4.
  await user.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(snapshots.ses_root_snap?.controllerEpoch).toBe(4))

  // Missing snapshot -> disabled with fixed reason, POST=0
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{}}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('子会话控制权快照缺失或已变化，请刷新调用树')).toBeTruthy()

  // Mismatch snapshot -> disabled, POST=0
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ses_root_snap: { ...snapshots.ses_root_snap!, controllerEpoch: 3 } }}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('子会话控制权快照缺失或已变化，请刷新调用树')).toBeTruthy()

  // Tombstoned snapshot -> disabled, POST=0
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ...snapshots }}
      tombstonedChildSessionIds={['ses_root_snap']}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByText('子会话控制权快照缺失或已变化，请刷新调用树')).toBeTruthy()
  expect(supplementPosts).toBe(0)

  // Valid non-tombstoned snapshot -> unlocked & POST succeeds!
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ...snapshots }}
      tombstonedChildSessionIds={[]}
      onSessionExpired={vi.fn()}
    />,
  )
  const region = screen.getByRole('region', { name: '下一轮补充' })
  await user.type(within(region).getByLabelText('补充到下一轮'), '接管后补充')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(supplementPosts).toBe(1))
})

test('树级双 Tab 与 stale_controller_epoch：同 epoch E 两次提交各自 202+新 key+递增 seq；旧 epoch 409 仅 1 次共享 GET、同 epoch 保持阻断、新 epoch 解除不循环', async () => {
  const user = userEvent.setup()
  let serverEpoch = 4
  let returnStale = false
  let treeGets = 0
  const postKeys: string[] = []
  let queue: Array<Record<string, unknown>> = []

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.endsWith('/supplements') && init?.method === 'POST') {
        const key = new Headers(init.headers).get('Idempotency-Key')!
        postKeys.push(key)
        const body = JSON.parse(String(init.body)) as { text: string; expected_controller_epoch: number }
        if (returnStale || body.expected_controller_epoch !== serverEpoch) {
          return json(409, { error: 'stale_controller_epoch' })
        }
        const seq = queue.length + 1
        const row = {
          queue_id: `qsup_dual_${seq}`,
          seq,
          state: 'queued',
          text: body.text,
          controller_epoch: serverEpoch,
          error_code: null,
          materialized_request_id: null,
          created_at: 400 + seq,
          updated_at: 400 + seq,
        }
        queue = [...queue, row]
        return json(202, {
          delegation_id: ROOT_ID,
          child_session_id: 'ses_dual',
          ...row,
          idempotent_replay: false,
        })
      }
      treeGets += 1
      return json(200, page([
        node(ROOT_ID, 1, {
          controller_id: 'account:1',
          controller_epoch: serverEpoch,
          child_session_id: 'ses_dual',
          queued_supplements: queue,
        }),
      ]))
    }),
  )

  const snapshots: Record<string, { childSessionId: string; controllerKind: string; controllerId: string; controllerEpoch: number }> = {
    ses_dual: { childSessionId: 'ses_dual', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 4 },
  }
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSnapshotUpdate={(u) => {
        for (const s of u.snapshots) snapshots[s.childSessionId] = s
      }}
      onSessionExpired={vi.fn()}
    />,
  )

  await user.click(within(await screen.findByRole('tree', { name: '调用树' })).getByRole('treeitem', { name: new RegExp(ROOT_ID) }))
  const region = screen.getByRole('region', { name: '下一轮补充' })

  // Two submissions at same epoch E=4 -> both 202 with distinct keys and seq 1, 2 FIFO.
  await user.type(within(region).getByLabelText('补充到下一轮'), 'Tab A 首条')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(within(region).getByText('Tab A 首条')).toBeTruthy())

  await user.type(within(region).getByLabelText('补充到下一轮'), 'Tab B 第二条')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(within(region).getByText('Tab B 第二条')).toBeTruthy())
  expect(postKeys).toHaveLength(2)
  expect(postKeys[0]).not.toBe(postKeys[1])
  expect(treeGets).toBe(3)

  // Stale 409 while server still returns same epoch 4 -> EXACTLY 1 shared GET, stays blocked, NO loop.
  returnStale = true
  await user.type(within(region).getByLabelText('补充到下一轮'), '旧页草稿')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(treeGets).toBe(4))
  await act(async () => { await Promise.resolve() })
  expect(treeGets).toBe(4)
  expect(postKeys).toHaveLength(3)
  expect(within(region).queryByLabelText('补充到下一轮')).toBeNull()

  // Server advances to epoch 5 -> manual refresh fetches fresh epoch 5 + snapshot -> unlocks!
  serverEpoch = 5
  returnStale = false
  await user.click(within(region).getByRole('button', { name: '手动刷新核对' }))
  await waitFor(() => expect(treeGets).toBe(5))
  view.rerender(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={{ ...snapshots }}
      onSessionExpired={vi.fn()}
    />,
  )
  expect(within(screen.getByRole('region', { name: '下一轮补充' })).getByLabelText('补充到下一轮')).toBeTruthy()
  expect(postKeys).toHaveLength(3)
})

test('树级队列补充：分页第 2 页提交后重置回第 1 页安全回退，BroadcastChannel 仅发非秘密刷新且重开树重新 GET', async () => {
  const user = userEvent.setup()
  const postedMessages: unknown[] = []
  class SpyBc {
    postMessage(data: unknown) {
      postedMessages.push(data)
    }
    addEventListener() {}
    removeEventListener() {}
    close() {}
  }
  vi.stubGlobal('BroadcastChannel', SpyBc)

  const ROOT_PAGE2 = 'dlg_sup_p2_0123456789abcd'
  let page1Gets = 0
  let posts = 0

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === `/api/delegations/${ROOT_PAGE2}/supplements` && init?.method === 'POST') {
        posts += 1
        return json(202, {
          delegation_id: ROOT_PAGE2,
          child_session_id: 'ses_p2_sup',
          queue_id: 'qsup_p2_1',
          seq: 1,
          state: 'queued',
          text: '第二页补充',
          controller_epoch: 6,
          error_code: null,
          materialized_request_id: null,
          idempotent_replay: false,
          created_at: 100,
          updated_at: 100,
        })
      }
      if (url.includes('cursor=c2')) {
        return json(200, page([
          node(ROOT_PAGE2, 1, {
            root_delegation_id: ROOT_PAGE2,
            controller_id: 'account:1',
            controller_epoch: 6,
            child_session_id: 'ses_p2_sup',
          }),
        ]))
      }
      page1Gets += 1
      return json(200, page([
        node(ROOT_ID, 1, { controller_id: 'account:1', controller_epoch: 6, child_session_id: 'ses_p1_sup' }),
      ], { has_more: true, next_cursor: 'c2' }))
    }),
  )

  const snapshots = {
    ses_p1_sup: { childSessionId: 'ses_p1_sup', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 6 },
    ses_p2_sup: { childSessionId: 'ses_p2_sup', controllerKind: 'http_browser', controllerId: 'account:1', controllerEpoch: 6 },
  }
  const view = render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )

  await screen.findByRole('tree', { name: '调用树' })
  await user.click(screen.getByRole('button', { name: '加载更多' }))
  await user.click(await screen.findByRole('treeitem', { name: new RegExp(ROOT_PAGE2) }))
  const region = screen.getByRole('region', { name: '下一轮补充' })
  await user.type(within(region).getByLabelText('补充到下一轮'), '第二页补充')
  await user.click(within(region).getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(posts).toBe(1))
  await waitFor(() => expect(page1Gets).toBe(2))
  expect(screen.getByText('从调用树选择一个节点查看只读详情。')).toBeTruthy()
  expect(postedMessages.some((m) => (m as Record<string, unknown>).scope === 'supplement' && (m as Record<string, unknown>).delegation_id === ROOT_PAGE2)).toBe(true)
  expect(JSON.stringify(postedMessages)).not.toContain('第二页补充')

  // Reopen tree triggers a clean GET.
  view.unmount()
  render(
    <DelegationTree
      {...baseProps}
      csrfToken="csrf"
      environmentStatuses={{ env_laptop_alice: 'online' }}
      controllerSnapshots={snapshots}
      onSessionExpired={vi.fn()}
    />,
  )
  await screen.findByRole('tree', { name: '调用树' })
  expect(page1Gets).toBe(3)
})

test('定位的委派不在首页时只读核对该根节点，保留按需翻页', async () => {
  const id = 'dlg_later'
  const expected = node(id, 1, { root_delegation_id: id })
  const fetchMock = vi.fn(async (url: string) => url === '/api/delegations/dlg_later/tree'
    ? json(200, { root_delegation_id: id, tree: expected })
    : json(200, page([completeRoot()], { has_more: true, next_cursor: 'next' })))
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationTree {...baseProps} locate={{ id }} onSessionExpired={vi.fn()} />)
  const selected = await screen.findByRole('treeitem', { selected: true })
  expect(selected.getAttribute('data-delegation-id')).toBe(id)
  expect(screen.getByRole('button', { name: '加载更多' })).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(2)
})

test('定位时补查返回 403，清空旧节点并使已知控制权快照失效', async () => {
  const root = node(ROOT_ID, 1, { child_session_id: 'previous-child' })
  vi.stubGlobal('fetch', vi.fn(async (url: string) => url.endsWith('/tree')
    ? json(403, { error: 'forbidden' })
    : json(200, page([root], { has_more: true, next_cursor: 'next' }))))
  const onSnapshotUpdate = vi.fn()
  const onSessionExpired = vi.fn()
  const props = { ...baseProps, onSnapshotUpdate, onSessionExpired }
  const view = render(<DelegationTree {...props} />)
  await screen.findByRole('treeitem')
  expect(onSnapshotUpdate).toHaveBeenCalledTimes(1)
  view.rerender(<DelegationTree {...props} locate={{ id: 'dlg_later' }} />)
  expect((await screen.findByRole('alert')).textContent).toContain('无权查看调用树')
  expect(screen.queryByRole('treeitem')).toBeNull()
  expect(onSnapshotUpdate).toHaveBeenCalledTimes(2)
  expect(onSnapshotUpdate).toHaveBeenLastCalledWith(expect.objectContaining({
    snapshots: [], invalidateChildSessionIds: ['previous-child'], reason: 'forbidden',
  }))
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('刷新后已有其他委派时不猜测关联，提示本次派发结果仍未知', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => json(200, page([node(ROOT_ID, 1)]))))
  render(<DelegationTree {...baseProps} onSessionExpired={vi.fn()} />)
  await screen.findByRole('treeitem')
  expect(screen.queryByRole('treeitem', { selected: true })).toBeNull()
  expect(screen.getByText(/未找到本次委派.*结果仍未知.*重复派发/)).toBeTruthy()
})
