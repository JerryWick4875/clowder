import { act, cleanup, waitFor, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { Chat } from '../src/Chat'

beforeEach(() => {
  // jsdom does not implement the browser's dialog top layer.
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  HTMLDialogElement.prototype.close = function () { this.open = false }
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal')
  Reflect.deleteProperty(HTMLDialogElement.prototype, 'close')
})

const target = {
  environment_id: 'linux', instance_id: 'codex', system_account: 'demo',
  directory: '/demo', canonical_directory: '/demo', provider_id: 'local', model_id: 'dev', variant: '',
}
const parent = { ...target, environment_id: 'desktop', device_name: 'PC', id: 'parent', first_message: '父任务' }
const child = { ...target, device_name: 'Laptop', id: 'child_0000000001', first_message: null }
const root = {
  delegation_id: 'delegation-a', root_delegation_id: 'delegation-a', depth: 1, parent_delegation_id: null,
  parent_session_id: parent.id, child_session_id: child.id, child_request_id: 'initial_request',
  caller_kind: 'http_browser', controller_kind: 'parent_session', controller_id: parent.id, controller_epoch: 3,
  state: 'running', uncertain_reason: null, needs_verification: false, error_code: null,
  result_delivery_state: 'none', result_summary: null, target_snapshot: target, next_action: null,
  created_at: 1, updated_at: 2, terminal_at: null, result_delivered_at: null,
  queued_supplements: [], cancel_operations: [], children: [],
}
const history = {
  session: child,
  requests: [{ request_id: 'turn', session_id: child.id, text: '检查构建', state: 'accepted' }],
  events: [{ request_id: 'turn', seq: 1, event: { kind: 'text', message_id: 'm1', text: '构建完成' } }],
}

async function select(node: unknown = root, read = async () => Response.json(history)) {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    switch (String(input)) {
      case '/api/sessions': return Response.json({ sessions: [parent] })
      case '/api/sessions/parent': return Response.json({ session: parent, requests: [], events: [] })
      case '/api/sessions/parent/delegations?limit=20':
        return Response.json({ session_id: 'parent', roots: [node], has_more: false, next_cursor: null })
      case '/api/sessions/' + child.id: return read()
      default: throw new Error('Unexpected URL')
    }
  })
  vi.stubGlobal('fetch', fetchMock)
  const environments = [parent, child].map((s) => ({
    id: s.environment_id, status: 'online' as const, connection_generation: 5,
    system_account: s.system_account, device_name: s.device_name,
  }))
  render(<Chat environments={environments} connection="connected" target={null} csrfToken="test"
    onSessionExpired={vi.fn()} chatResync={0} chatEvents={[]} />)
  fireEvent.click(await screen.findByRole('button', { name: /父任务/ }))
  await screen.findByText('该会话还没有消息。')
  fireEvent.click(screen.getByRole('button', { name: '调用树' }))
  fireEvent.click((await screen.findAllByRole('treeitem')).at(-1)!)
  return fetchMock
}

const open = () => fireEvent.click(screen.getByRole('button', { name: '查看子会话' }))

test('open_confirmed_child 从调用树打开列表外的子会话，只读展示状态、消息和回复', async () => {
  const requests = await select()
  open()
  const dialog = within(screen.getByRole('dialog', { name: '子会话（只读）' }))
  expect(await dialog.findByText('构建完成')).toBeTruthy()
  expect(dialog.getByText('检查构建')).toBeTruthy()
  expect(dialog.getByText('运行中')).toBeTruthy()
  expect(dialog.queryByRole('textbox')).toBeNull()
  expect(dialog.getAllByRole('button').map(button => button.textContent)).toEqual(['返回父会话'])
  expect(requests.mock.calls.every(([, init]) => (init?.method ?? 'GET') === 'GET')).toBe(true)
})

test.each([
  { child_session_id: null },
  { child_session_id: '   ' },
  { parent_session_id: 'other' },
  { parent_delegation_id: 'other' },
])('missing_child_not_openable 缺少确认的父子关系时不提供入口 %j', async change => {
  const nested = { ...root, ...change, delegation_id: 'delegation-b', depth: 2,
    parent_delegation_id: root.delegation_id }
  const requests = await select('parent_session_id' in change
    ? { ...root, child_session_id: 'intermediate', children: [nested] }
    : { ...root, ...change })
  expect(screen.queryByRole('button', { name: '查看子会话' })).toBeNull()
  expect(screen.getByText('尚未确认子会话。')).toBeTruthy()
  expect(requests.mock.calls.some(([url]) => String(url).includes(child.id))).toBe(false)
})

test('return_keeps_parent_draft 返回后保留父草稿、历史滚动位置和入口焦点', async () => {
  await select()
  const message = screen.getByRole('textbox', { name: '消息' })
  fireEvent.change(message, { target: { value: '父草稿' } })
  screen.getByRole('region', { name: '消息历史' }).scrollTop = 322
  open()
  await screen.findByText('构建完成')
  fireEvent.click(screen.getByRole('button', { name: '返回父会话' }))
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '父草稿')
  expect(screen.getByRole('region', { name: '消息历史' }).scrollTop).toBe(322)
  expect(document.activeElement).toBe(screen.getByRole('button', { name: '查看子会话' }))
})

test.each([403, 404])('revoked_child_cleared 重新核对详情返回 %i 时立即关闭并清除历史', async status => {
  const read = vi.fn(async () => Response.json(history))
  await select(root, read)
  open()
  await screen.findByText('构建完成')
  read.mockResolvedValueOnce(Response.json({ error: 'untrusted' }, { status }))
  fireEvent.focus(window)
  expect(await screen.findByText('子会话不存在或无权查看。')).toBeTruthy()
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(screen.queryByText('构建完成')).toBeNull()
  expect(screen.queryByText('untrusted')).toBeNull()
})

test.each([
  { child_session_id: 'child_0000000002' },
  { controller_epoch: 4, controller_kind: 'http_browser', controller_id: 'account:1' },
  { target_snapshot: { ...target, environment_id: 'other' } },
])('关系或接管代次变化时关闭原视图，丢弃在途响应 %j', async change => {
  const node = { ...root }
  let resolve!: (response: Response) => void
  const pending = new Promise<Response>(done => { resolve = done })
  const read = vi.fn(() => pending)
  await select(node, read)
  open()
  expect(screen.getByText('正在加载子会话…')).toBeTruthy()
  Object.assign(node, change)
  fireEvent.focus(window)
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  await act(async () => resolve(Response.json(history)))
  expect(screen.queryByText('构建完成')).toBeNull()
  expect(read).toHaveBeenCalledTimes(1)
})

test.each([
  { session: parent },
  { requests: [...history.requests, { request_id: 'other' }] },
  { events: [...history.events, { seq: 2 }] },
  { latest_seq: 2 },
  { session: { ...child, canonical_directory: '/other' } },
  { requests: [{ ...history.requests[0], session_id: parent.id }] },
])('详情与当前子会话绑定不符时不显示内容 %j', async change => {
  await select(root, async () => Response.json({ ...history, ...change }))
  open()
  expect(await screen.findByText('无法核对子会话详情，请重试。')).toBeTruthy()
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(screen.queryByText('构建完成')).toBeNull()
})

test('首轮尚无聊天记录时给出说明，并保留调用树状态和结果摘要', async () => {
  await select({
    ...root, state: 'succeeded', terminal_at: 3,
    result_summary: { text: '验证通过', truncated: true, error_code: null },
  }, async () => Response.json({ session: child, requests: [], events: [] }))
  open()
  const dialog = within(screen.getByRole('dialog'))
  expect(await dialog.findByText('暂无聊天记录。首轮委派可能只在调用树中有记录。')).toBeTruthy()
  expect(dialog.getByText('已完成')).toBeTruthy()
  expect(dialog.getByText('验证通过')).toBeTruthy()
  expect(dialog.getByText('摘要已截断')).toBeTruthy()
})

test('快速返回后重开，首次读取的迟到 403 不会关闭新的子会话', async () => {
  let resolve!: (response: Response) => void
  const pending = new Promise<Response>(done => { resolve = done })
  await select(root, vi.fn(async () => Response.json(history)).mockReturnValueOnce(pending))
  open()
  fireEvent.click(screen.getByRole('button', { name: '返回父会话' }))
  open()
  await screen.findByText('构建完成')
  await act(async () => resolve(new Response(null, { status: 403 })))
  expect(within(screen.getByRole('dialog')).getByText('构建完成')).toBeTruthy()
})
