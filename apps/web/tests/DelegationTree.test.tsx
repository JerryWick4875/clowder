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
  expect(within(detail).getByText('请先接管控制权')).toBeTruthy()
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
        page([node('dlg_root_b_0123456789abcd', 1)], { session_id: 'clw_ses_b' }),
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
