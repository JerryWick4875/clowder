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
const parent = { ...target, environment_id: 'desktop', directory: '/parent', canonical_directory: '/parent', device_name: 'PC', id: 'parent', first_message: '父任务' }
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

const childBase = '/api/sessions/' + child.id
const tree = childBase + '/files/tree?expected_generation=7'
const readFile = childBase + '/files/read?expected_generation=7&path=note.txt'
const binding = {
  session_id: child.id, environment_id: 'linux', instance_id: 'codex', account: 'owner',
  system_account: 'demo', connection_generation: 7, root: '/demo',
}
const envelope = {
  request_id: 'read', ok: true, binding, path: '', complete: true, truncated: false, nodes: [],
}
const file = {
  ...envelope, action: 'read', path: 'note.txt', content_kind: 'text', digest: 'a'.repeat(64),
  content: '子文件\r\n不带回\n',
}

const childTree = {
  ...envelope, action: 'tree', content_kind: 'tree', nodes: [{
    kind: 'file', name: file.path, path: file.path, parent_path: '', readable: true, depth: 1, truncated: false,
  }],
}
const parentBinding = { ...binding, session_id: parent.id, environment_id: 'desktop', connection_generation: 5, root: '/parent' }

const git = {
  ...envelope, repo: { is_worktree: false, branch: 'main', head_oid: 'a'.repeat(40), unborn: false, clean: false },
  status_entries: [], binary: false, submodule: false, renamed: false,
}
const gitStatus = { ...git, action: 'git_status', content_kind: 'git_status' }
const gitDiff = {
  ...git, action: 'git_diff', content_kind: 'diff', diff_scope: 'unstaged', baseline: 'index_to_worktree',
  content: '+子差异\n', digest: 'b'.repeat(64),
}

async function select(node: unknown = root, read = async () => Response.json(history), parentOnline = true, revalidate?: () => Promise<boolean>) {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    if (String(input).startsWith('/api/sessions/parent/events?')) {
      return Response.json({ events: [], latest_seq: 0, last_seq: 0 })
    }
    switch (String(input)) {
      case '/api/sessions': return Response.json({ sessions: [parent] })
      case '/api/sessions/parent': return Response.json({ session: parent, requests: [], events: [] })
      case '/api/sessions/parent/delegations?limit=20':
        return Response.json({ session_id: 'parent', roots: [node], has_more: false, next_cursor: null })
      case '/api/sessions/' + child.id: return read()
      case tree: return Response.json(childTree)
      case readFile: return Response.json(file)
      case '/api/sessions/parent/files/tree?expected_generation=5':
        return Response.json({ ...childTree, binding: parentBinding })
      case '/api/sessions/parent/files/read?expected_generation=5&path=note.txt':
        return Response.json({ ...file, binding: parentBinding, digest: 'c'.repeat(64), content: '父文件' })
      default: throw new Error('Unexpected URL')
    }
  })
  vi.stubGlobal('fetch', fetchMock)
  const environments = [parent, child].map((s) => ({
    id: s.environment_id,
    status: s === child || parentOnline ? 'online' as const : 'offline' as const,
    connection_generation: s === child ? 7 : parentOnline ? 5 : null,
    system_account: s.system_account, device_name: s.device_name,
  }))
  render(<Chat revalidate={revalidate} environments={environments} connection="connected" target={null} csrfToken="test"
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

async function workspace() {
  open()
  fireEvent.click(await screen.findByText('子工作区'))
  return screen.findByRole('treeitem', { name: file.path })
}

test('same_path_distinct_child 按子会话和子连接代次读取同名文件，不混入父工作区', async () => {
  const requests = await select()
  fireEvent.click(await workspace())
  const content = await screen.findByRole('region', { name: '文件内容：note.txt' })
  expect(content.textContent).toBe(file.content)
  const dialog = within(screen.getByRole('dialog'))
  expect(dialog.getByText('/demo')).toBeTruthy()
  expect(dialog.queryByText('/parent')).toBeNull()
  expect(dialog.queryByRole('button', { name: '加入草稿引用' })).toBeNull()
  expect(requests.mock.calls.map(([url]) => url).filter(url => String(url).includes('/files/'))).toEqual([tree, readFile])
  fireEvent.click(dialog.getByRole('button', { name: '返回父会话' }))
  fireEvent.click(screen.getByRole('button', { name: '文件' }))
  fireEvent.click(await screen.findByRole('treeitem', { name: file.path }))
  const original = await screen.findByRole('region', { name: '文件内容：note.txt' })
  expect(original.textContent).toBe('父文件')
})

test('late_child_read_ignored 切到实时差异后迟到的文件响应不会复活', async () => {
  const requests = await select()
  const item = await workspace()
  let resolve!: (value: Response) => void
  requests.mockReturnValueOnce(new Promise(done => { resolve = done }))
  fireEvent.click(item)
  requests.mockResolvedValueOnce(Response.json(gitStatus)).mockResolvedValueOnce(Response.json(gitDiff))
  fireEvent.click(screen.getByRole('button', { name: 'Git 差异' }))
  expect(screen.getByText(/工作区实时差异/)).toBeTruthy()
  expect(await screen.findByText('+子差异')).toBeTruthy()
  await act(async () => resolve(Response.json(file)))
  expect(screen.queryByText(/子文件/)).toBeNull()
  expect(requests.mock.calls.slice(-2).map(([url]) => url)).toEqual([
    childBase + '/git/status?expected_generation=7', childBase + '/git/diff?expected_generation=7&scope=unstaged',
  ])
  requests.mockResolvedValueOnce(Response.json({ error: 'forbidden' }, { status: 403 }))
  fireEvent.click(screen.getByRole('button', { name: '刷新 Git 差异' }))
  await screen.findByText(/没有.*权限/)
  expect(screen.queryByText('+子差异')).toBeNull()
  expect(screen.queryByText('带回副本并预览')).toBeNull()
  expect(requests.mock.calls.filter(([url]) => String(url).includes('/git/diff'))).toHaveLength(1)
})

test.each([
  [() => Response.json({ error: 'forbidden' }, { status: 403 }), /没有读取工作区文件的权限/],
  [() => Response.json({ ...file, binding: { ...binding, instance_id: 'other' } }), /文件响应与当前会话/],
  [() => Response.json({ ...file, binding: { ...binding, system_account: 'other' } }), /文件响应与当前会话/],
])('forbidden_child_no_parent_fallback 拒绝读取后清除目录，禁止改查父目录 %s', async (response, error) => {
  const requests = await select()
  const item = await workspace()
  requests.mockResolvedValueOnce(response())
  fireEvent.click(item)
  await screen.findByText(error)
  expect(screen.queryByRole('treeitem', { name: file.path })).toBeNull()
  expect(screen.queryByText(/子文件/)).toBeNull()
  expect(requests.mock.calls.map(([url]) => url).filter(url => String(url).includes('/files/'))).toEqual([tree, readFile])
})

test('缺失子工作区绑定时不请求文件', async () => {
  const requests = await select({ ...root, target_snapshot: { ...target, canonical_directory: '' } },
    async () => Response.json({ ...history, session: { ...child, canonical_directory: '' } }))
  open()
  await screen.findByText(/无法核对子工作区绑定/)
  expect(screen.queryByText('子工作区')).toBeNull()
  expect(requests.mock.calls.some(([url]) => String(url).includes('/files/'))).toBe(false)
})

test('cross_device_copy_is_explicit 关闭子面板后核对副本及接收方，保留父草稿，确认一次且不带子引用', async () => {
  const requests = await select()
  const message = screen.getByRole('textbox', { name: '消息' })
  fireEvent.change(message, { target: { value: '父草稿' } })
  const posts = () => requests.mock.calls.filter(([, init]) => init?.method === 'POST')
  const preview = async () => {
    fireEvent.click(await workspace())
    fireEvent.click(await screen.findByRole('button', { name: '带回副本并预览' }))
    expect(screen.queryByRole('dialog', { name: '子会话（只读）' })).toBeNull()
    expect(posts()).toHaveLength(0)
    expect(message).toHaveProperty('value', '父草稿')
    return within(screen.getByRole('dialog', { name: '确认片段消息' }))
  }
  const first = await preview()
  fireEvent.click(first.getByRole('button', { name: '取消发送' }))
  const dialog = await preview()
  expect(dialog.getByText(/Laptop.*note.txt.*第 1–1 行/)).toBeTruthy()
  expect(dialog.getByText(/接收方.*PC.*demo.*parent/)).toBeTruthy()
  expect(dialog.getByText(/无法重新核对来源版本/)).toBeTruthy()
  const text = '父草稿\n\n{"device":"Laptop","path":"note.txt","start_line":1,"end_line":1,"kind":"file","copy":true}\n子文件\r\n'
  expect(dialog.getByLabelText('完整消息').textContent).toBe(text)
  requests.mockResolvedValueOnce(Response.json({ error: 'request_conflict', state: 'failed' }, { status: 409 }))
  fireEvent.click(dialog.getByRole('button', { name: '确认发送' }))
  await waitFor(() => expect(posts()).toHaveLength(1))
  const request = JSON.parse(String(posts()[0]![1]?.body))
  expect(request).toMatchObject({ session_id: parent.id, text })
  expect(request.references ?? []).toEqual([])
  expect(JSON.stringify(request)).not.toContain(child.id)
})

test('重新核对子会话关系时清除待确认的副本，刷新成功也不恢复旧确认', async () => {
  const requests = await select()
  fireEvent.click(await workspace())
  fireEvent.click(await screen.findByRole('button', { name: '带回副本并预览' }))
  expect(screen.getByRole('button', { name: '确认发送' })).toBeTruthy()
  fireEvent.focus(window)
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(screen.queryByText(/子文件/)).toBeNull()
  expect(requests.mock.calls.every(([, init]) => (init?.method ?? 'GET') === 'GET')).toBe(true)
})

test('父设备离线可审阅在线子工作区，但不能带回待发送副本', async () => {
  await select(root, undefined, false)
  fireEvent.click(await workspace())
  await screen.findByText(/子文件/)
  expect(screen.queryByText('带回副本并预览')).toBeNull()
  expect(screen.getByText(/父会话当前不可用/)).toBeTruthy()
})

test.each(['file', 'diff'])('浏览器离线后忽略迟到的子工作区 %s 响应', async kind => {
  const requests = await select(root, undefined, true, async () => true)
  const item = await workspace()
  let release!: (response: Response) => void
  if (kind === 'diff') requests.mockResolvedValueOnce(Response.json(gitStatus))
  requests.mockReturnValueOnce(new Promise(done => { release = done }))
  fireEvent.click(kind === 'diff' ? screen.getByRole('button', { name: 'Git 差异' }) : item)
  await screen.findByText(/正在读取/)
  act(() => window.dispatchEvent(new Event('offline')))
  await act(async () => release(Response.json(kind === 'diff' ? gitDiff : file)))
  expect(screen.queryByText(/子文件|子差异/)).toBeNull()
  expect(screen.queryByText('带回副本并预览')).toBeNull()
})

test.each(['preview', 'copy'])('浏览器断网清除已打开的 %s，重连后等待新的调用树和子详情', async mode => {
  const read = vi.fn(async () => Response.json(history))
  const requests = await select(root, read, true, async () => true)
  fireEvent.click(await workspace())
  const copy = await screen.findByText('带回副本并预览')
  if (mode === 'copy') {
    fireEvent.click(copy)
    expect(screen.getByText('确认发送')).toBeTruthy()
  }
  act(() => window.dispatchEvent(new Event('offline')))
  expect(screen.queryAllByText(/子文件|带回副本并预览|确认片段消息/)).toHaveLength(0)
  let release!: (response: Response) => void
  const treePage = new Promise<Response>(done => { release = done })
  const other = requests.getMockImplementation()!
  requests.mockImplementation((url, init) => String(url).includes('/delegations?') ? treePage : other(url, init))
  if (mode === 'copy') open()
  await act(async () => window.dispatchEvent(new Event('online')))
  expect(read).toHaveBeenCalledTimes(1)
  expect(screen.queryByText('子工作区')).toBeNull()
  await act(async () => release(Response.json({
    session_id: 'parent', roots: [root], has_more: false, next_cursor: null,
  })))
  await screen.findByText('子工作区')
  expect(read).toHaveBeenCalledTimes(2)
  expect(screen.queryAllByText(/子文件|带回副本并预览|确认片段消息/)).toHaveLength(0)
  expect(requests.mock.calls.every(([, init]) => (init?.method ?? 'GET') === 'GET')).toBe(true)
})

const returned = [root, {
  ...root, delegation_id: 'delegation-b', root_delegation_id: 'delegation-b',
  child_session_id: 'child_0000000002', child_request_id: 'second_request',
  target_snapshot: { ...target, directory: '/second', canonical_directory: '/second' },
}].map(node => ({
  ...node, state: 'succeeded', result_delivery_state: 'delivered', terminal_at: 3, result_delivered_at: 4,
  result_summary: { text: node.target_snapshot.directory + ' 已完成', truncated: false, error_code: null },
}))

async function showResults() {
  const events = returned.map((node, index) => ({
    seq: index + 1, request_id: node.child_request_id, event: {
      kind: 'delegation_result', delegation_id: node.delegation_id, state: node.state,
      child_session_id: node.child_session_id, summary: node.result_summary,
    },
  }))
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return Response.json({ sessions: [parent] })
    if (url === '/api/sessions/parent') return Response.json({ session: parent, requests: [], events })
    for (const node of returned) {
      if (url === '/api/delegations/' + node.delegation_id + '/tree') {
        return Response.json({ root_delegation_id: node.delegation_id, tree: node })
      }
      const base = '/api/sessions/' + node.child_session_id
      const session = { ...child, ...node.target_snapshot, id: node.child_session_id }
      if (url === base) return Response.json({ session, requests: [], events: [] })
      const source = { ...binding, session_id: session.id, root: session.canonical_directory }
      if (url === base + '/git/status?expected_generation=7') return Response.json({ ...gitStatus, binding: source })
      if (url === base + '/git/diff?expected_generation=7&scope=unstaged') {
        return Response.json({ ...gitDiff, binding: source, content: '+' + source.root + '\n' })
      }
    }
    throw new Error(url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const environments = [parent, child].map(s => ({
    id: s.environment_id, status: 'online' as const, connection_generation: s === child ? 7 : 5,
    system_account: s.system_account, device_name: s.device_name,
  }))
  const props = { environments, connection: 'connected' as const, target: null, csrfToken: 'test',
    onSessionExpired: vi.fn(), chatResync: 0, chatEvents: [] }
  const { rerender } = render(<Chat {...props} />)
  fireEvent.click(await screen.findByRole('button', { name: /父任务/ }))
  const entries = await screen.findAllByRole('button', { name: '查看实时差异' })
  function update(childGeneration: number, parentGeneration: number | null = 5) {
    rerender(<Chat {...props} environments={[
      { ...environments[0]!, status: parentGeneration ? 'online' : 'offline', connection_generation: parentGeneration },
      { ...environments[1]!, connection_generation: childGeneration },
    ]} />)
  }
  return { entries, fetchMock, update }
}

test('同一设备的两次回传分别按委派核对树和子目录，返回原位且副本须确认', async () => {
  const { entries, fetchMock } = await showResults()
  const draft = screen.getByRole('textbox', { name: '消息' })
  fireEvent.change(draft, { target: { value: '父草稿 ' } })
  const history = screen.getByRole('region', { name: '消息历史' })
  history.scrollTop = 320
  for (const [index, directory] of ['/demo', '/second'].entries()) {
    const entry = entries[index]!
    fireEvent.click(entry)
    const dialog = within(screen.getByRole('dialog'))
    await dialog.findByText('+' + directory)
    expect(dialog.getByText(directory)).toBeTruthy()
    expect(dialog.getByText(/Laptop.*demo.*codex/)).toBeTruthy()
    expect(dialog.getByText(/工作区实时差异/)).toBeTruthy()
    if (!index) fireEvent.click(dialog.getByText('返回父会话'))
    else {
      fireEvent.click(dialog.getByText('带回副本并预览'))
      expect(screen.getByLabelText('完整消息').textContent).toContain('+/second')
      fireEvent.click(screen.getByText('取消发送'))
    }
    expect(history.scrollTop).toBe(320)
    expect(draft).toHaveProperty('value', '父草稿 ')
  }
  expect(fetchMock.mock.calls.every(([, init]) => (init?.method ?? 'GET') === 'GET')).toBe(true)
  expect(fetchMock.mock.calls.filter(([url]) => String(url).includes('/git/'))).toHaveLength(4)
})

test('委派节点消失、子目标不符或连接代次改变时停止读取，仍可返回父会话', async () => {
  const { entries, fetchMock, update } = await showResults()
  const openResult = () => fireEvent.click(entries[0]!)
  const back = () => fireEvent.click(screen.getByText('返回父会话'))
  const read = fetchMock.getMockImplementation()!
  fetchMock.mockImplementation((url, init) => String(url).endsWith('/tree')
    ? Promise.resolve(new Response(null, { status: 404 })) : read(url, init))
  openResult()
  await screen.findByText(/委派节点不存在/)
  back()
  fetchMock.mockImplementation((url, init) => url === childBase
    ? Promise.resolve(Response.json({ ...history, session: parent })) : read(url, init))
  openResult()
  await screen.findByText(/无法核对子会话详情/)
  back()
  fetchMock.mockImplementation(read)
  openResult()
  await screen.findByText('+/demo')
  update(8)
  await screen.findByText(/连接代次已变化/)
  expect(screen.queryByText('+/demo')).toBeNull()
  back()
  expect(fetchMock.mock.calls.map(([url]) => url).filter(url => String(url).includes('/git/'))).toEqual([
    childBase + '/git/status?expected_generation=7', childBase + '/git/diff?expected_generation=7&scope=unstaged',
  ])
})

test.each([
  [8, 5, /子环境连接代次已变化/],
  [7, null, /父会话.*不可用/],
  [7, 6, /父会话.*代次已变化/],
] as const)('确认摘录期间连接变化时清空副本并保留原因和返回入口（子 %s，父 %s）', async (childGeneration, parentGeneration, reason) => {
  const { entries, fetchMock, update } = await showResults()
  fireEvent.click(entries[0]!)
  fireEvent.click(await screen.findByText('带回副本并预览'))
  expect(screen.getByLabelText('完整消息').textContent).toContain('+/demo')
  const start = fetchMock.mock.calls.length
  update(childGeneration, parentGeneration)
  expect(screen.getByRole('dialog').textContent).toMatch(reason)
  update(7)
  expect(screen.getByRole('dialog').textContent).toMatch(reason)
  expect(screen.queryByText('确认发送')).toBeNull()
  expect(screen.queryByText(/\+\/demo/)).toBeNull()
  fireEvent.click(screen.getByText('返回父会话'))
  expect(document.activeElement).toBe(entries[0])
  expect(fetchMock.mock.calls.slice(start).some(([url, init]) =>
    (init?.method ?? 'GET') !== 'GET' || /delegations|child_|\/git\//.test(String(url)))).toBe(false)
})
