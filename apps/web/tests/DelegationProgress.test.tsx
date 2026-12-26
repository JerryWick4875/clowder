import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { Chat, type ChatEventMessage } from '../src/Chat'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const parent = {
  id: 'parent-a', first_message: '检查构建结果', environment_id: 'env_demo',
  device_name: 'laptop', system_account: 'demo', instance_id: 'opencode',
  directory: '/demo', canonical_directory: '/demo', provider_id: 'sample',
  model_id: 'example', variant: 'default', created_at: 1, updated_at: 1,
}
const other = { ...parent, id: 'parent-b', first_message: '整理文档' }
const summary = { text: '构建通过 <img src=x>', truncated: true, error_code: null }
const result = {
  request_id: 'child-request', seq: 2,
  event: {
    kind: 'delegation_result', delegation_id: 'dlg_build', state: 'succeeded',
    summary, error_code: null, child_session_id: 'child-build',
  },
}
const props = {
  environments: [{
    id: parent.environment_id, device_name: 'laptop', system_account: 'demo',
    status: 'online' as const, connection_generation: 1,
  }],
  csrfToken: '', connection: 'connected' as const, target: null,
  chatEvents: [] as ChatEventMessage[], chatResync: 0, onSessionExpired: vi.fn(),
}

const root = {
  delegation_id: 'dlg_build', parent_session_id: parent.id, parent_delegation_id: null,
  root_delegation_id: 'dlg_build', depth: 1, caller_kind: 'http_browser',
  state: 'succeeded', uncertain_reason: null, needs_verification: false, error_code: null,
  result_delivery_state: 'delivered', result_summary: summary, target_snapshot: parent,
  child_session_id: 'child-build', child_request_id: 'child-request',
  controller_kind: 'http_browser', controller_id: 'account:1', controller_epoch: 1,
  next_action: null, created_at: 1, updated_at: 2, terminal_at: 2, result_delivered_at: 2,
  queued_supplements: [], cancel_operations: [], children: [],
}

function page(roots: unknown[], cursor: string | null = null) {
  return Response.json({ session_id: parent.id, roots, has_more: !!cursor, next_cursor: cursor })
}

async function openParent(
  events: unknown[] = [result],
  tree: (url: string) => Promise<Response> = async () => page([]),
  followUp = false,
) {
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.startsWith('/api/sessions/parent-a/delegations?')) return tree(url)
    if (url === '/api/sessions') return Response.json({ sessions: [parent, other] })
    if (url === '/api/sessions/parent-b') {
      return Response.json({ session: other, requests: [], events: [] })
    }
    if (url === '/api/sessions/parent-a') return Response.json({
      session: parent,
      requests: [{
        request_id: 'parent-request', session_id: parent.id, text: parent.first_message,
        state: 'accepted', error: null, created_at: 2, updated_at: 2,
      }, ...(followUp ? [{
        request_id: 'later', session_id: parent.id, text: '继续检查', state: 'accepted',
        error: null, created_at: 2, updated_at: 2,
      }] : [])],
      events,
    })
    throw new Error(url)
  })
  const view = render(<Chat {...props} />)
  fireEvent.click(await screen.findByRole('button', { name: /检查构建结果/ }))
  return view
}

test('parent_result_without_local_submit：子请求结果按父会话回放，不写入草稿', async () => {
  await openParent()
  const history = within(screen.getByRole('region', { name: '消息历史' }))
  expect(await history.findByText(summary.text)).toBeTruthy()
  expect(history.getByText('已完成')).toBeTruthy()
  expect(history.getByText('已回传到父会话')).toBeTruthy()
  expect(history.getByText('摘要已截断')).toBeTruthy()
  expect(history.queryByRole('img')).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
})

function toggleTree() {
  fireEvent.click(screen.getByRole('button', { name: '调用树' }))
}

test('replay_result_once：实时、重放和重叠分页按委派合并，详情和重开不重复摘要', async () => {
  const tree = vi.fn(async (url: string) => url.endsWith('&cursor=more')
    ? page([root])
    : page([root], 'more'))
  const { rerender } = await openParent([result], tree)
  await screen.findByText(summary.text)
  const data = { type: 'chat_event', session_id: parent.id, ...result }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data }, { nonce: 2, data: { ...data, seq: 3 } }]} />)
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  expect(tree).not.toHaveBeenCalled()
  toggleTree()
  const item = await screen.findByRole('treeitem', { name: /dlg_build/ })
  expect(within(item).getByText(summary.text)).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: '加载更多' }))
  await waitFor(() => expect(screen.queryByRole('button', { name: '加载更多' })).toBeNull())
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  fireEvent.click(item)
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  toggleTree()
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  toggleTree()
  await screen.findByRole('treeitem', { name: /dlg_build/ })
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  expect(tree).toHaveBeenCalledTimes(3)
})

test('delivery_uncertain_visible：没有父事件时按需补读，回传未知与执行状态独立', async () => {
  const tree = vi.fn()
    .mockResolvedValueOnce(page([{
      ...root, state: 'running', terminal_at: null, result_summary: null,
      result_delivery_state: 'none', result_delivered_at: null,
    }]))
    .mockResolvedValueOnce(page([{
      ...root, needs_verification: true, uncertain_reason: 'result_delivery_unconfirmed',
      result_delivery_state: 'uncertain', result_delivered_at: null,
    }]))
  await openParent([], tree)
  toggleTree()
  const item = await screen.findByRole('treeitem', { name: /dlg_build/ })
  expect(within(item).getByText('运行中')).toBeTruthy()
  expect(within(item).getByText('暂无结果摘要。')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: '刷新委派进度' }))
  expect(await within(item).findByText('已完成')).toBeTruthy()
  expect(within(item).getByText(/投递不确定/)).toBeTruthy()
  expect(within(item).getByText(summary.text)).toBeTruthy()
  expect(tree).toHaveBeenCalledTimes(2)
})

test('父事件刷新已打开的调用树，重放不重复读取，投递和摘要以树为准', async () => {
  const tree = vi.fn()
    .mockResolvedValueOnce(page([{
      ...root, state: 'running', terminal_at: null, result_summary: null,
      result_delivery_state: 'none', result_delivered_at: null,
    }]))
    .mockResolvedValueOnce(page([{
      ...root, result_summary: { ...summary, text: '最新摘要' },
      result_delivery_state: 'uncertain', result_delivered_at: null,
    }]))
  const { rerender } = await openParent([], tree)
  toggleTree()
  await screen.findByText('运行中')
  const data = { type: 'chat_event', session_id: parent.id, ...result }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data }]} />)
  await screen.findByText('最新摘要')
  rerender(<Chat {...props} chatEvents={[{ nonce: 2, data }]} />)
  expect(screen.queryByText(summary.text)).toBeNull()
  expect(screen.queryByText('已回传到父会话')).toBeNull()
  expect(screen.getByText(/投递不确定/)).toBeTruthy()
  expect(tree).toHaveBeenCalledTimes(2)
})

test('切换父会话后丢弃旧树读取和旧父会话的迟到事件', async () => {
  let finish!: (page: Response) => void
  const pending = new Promise<Response>((resolve) => { finish = resolve })
  const { rerender } = await openParent([result], async () => pending)
  await screen.findByText(summary.text)
  toggleTree()
  await screen.findByText('正在加载调用树…')
  fireEvent.click(screen.getByRole('button', { name: /整理文档/ }))
  await screen.findByText('该会话还没有消息。')
  await act(async () => { finish(page([root])) })
  const data = { type: 'chat_event', session_id: parent.id, ...result }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data }]} />)
  expect(screen.queryByText(summary.text)).toBeNull()
  expect(screen.queryByRole('tree')).toBeNull()
})

test('父会话分别展示失败、取消和未确认完成，缺少摘要时给出提示', async () => {
  await openParent(['failed', 'cancelled', 'incomplete'].map((state, i) => ({
    request_id: 'child-' + i, seq: i + 1,
    event: { ...result.event, delegation_id: 'dlg_' + i, state, summary: null },
  })))
  const results = within(await screen.findByRole('region', { name: '委派结果' }))
  expect(results.getByText('失败')).toBeTruthy()
  expect(results.getByText('已取消')).toBeTruthy()
  expect(results.getByText('未确认完成')).toBeTruthy()
  expect(results.getAllByText('暂无结果摘要。')).toHaveLength(3)
})

test('列表响应的根委派属于其他父会话时，不展示其摘要', async () => {
  await openParent([], async () => page([{ ...root, parent_session_id: other.id }]))
  toggleTree()
  expect(await screen.findByText(/调用树响应格式无效/)).toBeTruthy()
  expect(screen.queryByText(summary.text)).toBeNull()
})

test('回传后刷新失败时，旧快照不遮住终态摘要，重试成功后以新快照为准', async () => {
  const tree = vi.fn()
    .mockResolvedValueOnce(page([{
      ...root, state: 'running', terminal_at: null, result_summary: null,
      result_delivery_state: 'none', result_delivered_at: null,
    }]))
    .mockResolvedValueOnce(new Response(null, { status: 503 }))
    .mockResolvedValueOnce(page([{ ...root, result_summary: { ...summary, text: '已核对的摘要' } }]))
  const { rerender } = await openParent([], tree)
  toggleTree()
  const row = await screen.findByRole('treeitem', { name: /运行中/ })
  const data = { type: 'chat_event', session_id: parent.id, ...result }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data }]} />)
  await screen.findByText('无法加载调用树，请稍后重试。')
  expect(within(row).getByText('快照待核对')).toBeTruthy()
  expect(within(row).getByText('已完成')).toBeTruthy()
  expect(within(row).getByText('已回传到父会话')).toBeTruthy()
  expect(within(row).getByText(summary.text)).toBeTruthy()
  fireEvent.click(row)
  expect(screen.getAllByText(summary.text)).toHaveLength(1)
  expect(screen.queryByText(/运行中|结果尚未回传|暂无结果摘要/)).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: '重试加载调用树' }))
  await screen.findByText('已核对的摘要')
  expect(screen.queryByText(summary.text)).toBeNull()
  expect(screen.queryByText('快照待核对')).toBeNull()
  expect(tree).toHaveBeenCalledTimes(3)
})

test('旧摘要按事件顺序留在两轮父对话之间，后续流式回复仍在末尾', async () => {
  const { rerender } = await openParent([
    { request_id: 'parent-request', seq: 1, event: { kind: 'terminal', status: 'succeeded' } },
    result,
    { request_id: 'later', seq: 3, event: { kind: 'status', status: 'running' } },
  ], undefined, true)
  const history = screen.getByRole('region', { name: '消息历史' })
  await within(history).findByText('继续检查')
  const data = {
    type: 'chat_event', session_id: parent.id, request_id: 'later', seq: 4,
    event: { kind: 'delta', message_id: 'reply', delta: '最新回复' },
  }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data }]} />)
  await within(history).findByText('最新回复')
  expect(history.textContent).toMatch(/检查构建结果.*构建通过.*继续检查.*最新回复/)
  expect(within(history).getAllByText(summary.text)).toHaveLength(1)
})

test('新请求等待首个事件时，服务端时间更早的摘要留在请求之前', async () => {
  await openParent([
    { request_id: 'parent-request', seq: 1, event: { kind: 'terminal', status: 'succeeded' } },
    { ...result, created_at: 1 },
  ], undefined, true)
  const history = screen.getByRole('region', { name: '消息历史' })
  await within(history).findByText('继续检查')
  expect(history.textContent).toMatch(/检查构建结果.*构建通过.*继续检查/)
})

test.each([undefined, 0, -1, 1.5, 2, 3])('无事件且回传时间为 %s 时不推断早于新请求', async (created_at) => {
  await openParent([{ ...result, created_at }], undefined, true)
  const history = screen.getByRole('region', { name: '消息历史' })
  await within(history).findByText('继续检查')
  expect(history.textContent).toMatch(/继续检查.*构建通过/)
})

test('缺事件的父轮次不能让回传越过后续已有更早序号的输出', async () => {
  await openParent([
    { request_id: 'later', seq: 1, event: { kind: 'terminal', status: 'succeeded' } },
    { ...result, created_at: 1 },
  ], undefined, true)
  const history = screen.getByRole('region', { name: '消息历史' })
  await within(history).findByText('继续检查')
  expect(history.textContent).toMatch(/继续检查.*构建通过/)
})
