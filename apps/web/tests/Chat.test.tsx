import { ExcerptConfirmation } from '../src/Excerpt'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, onTestFinished, test, vi } from 'vitest'
import {
  Chat,
  MAX_REFERENCE_OBSERVATIONS,
  MAX_REFERENCE_REJECTIONS_PER_TARGET,
  applyReferenceObservation,
  applyReferenceRejection,
  clearReferenceRejections,
  evictedReferenceRejections,
  overtakeReferenceObservations,
  overtakenReferenceReads,
  overtakenReferenceTargets,
  referenceProtection,
  type ChatEventMessage,
  type ReferenceObservation,
  type ReferenceRejections,
} from '../src/Chat'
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

const targetTwo: ChatTarget = {
  ...target,
  directory: '/work/other',
  canonicalDirectory: '/work/other',
}

function session(id: string, first: string) {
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
    updated_at: 1,
    first_message: first,
  }
}

const sessionA = session('clw_ses_a', '会话甲的问题')
const sessionB = session('clw_ses_b', '会话乙的问题')

const detailA = {
  session: sessionA,
  requests: [
    {
      request_id: 'req_a_detail_0000001',
      session_id: 'clw_ses_a',
      text: '甲的完整问题',
      state: 'accepted',
      error: null,
      created_at: 1,
      updated_at: 1,
    },
  ],
  events: [
    {
      request_id: 'req_a_detail_0000001',
      seq: 1,
      event: { kind: 'delta', message_id: 'msg_1', delta: '甲的' },
    },
    {
      request_id: 'req_a_detail_0000001',
      seq: 2,
      event: { kind: 'text', message_id: 'msg_1', text: '甲的中文回答' },
    },
    {
      request_id: 'req_a_detail_0000001',
      seq: 3,
      event: {
        kind: 'tool',
        message_id: 'msg_1',
        tool_call_id: 'tool_1',
        name: 'read',
        state: 'succeeded',
      },
    },
    {
      request_id: 'req_a_detail_0000001',
      seq: 4,
      event: { kind: 'terminal', status: 'succeeded', error: null },
    },
  ],
}

const detailB = {
  session: sessionB,
  requests: [
    {
      request_id: 'req_b_detail_0000002',
      session_id: 'clw_ses_b',
      text: '乙的完整问题',
      state: 'accepted',
      error: null,
      created_at: 2,
      updated_at: 2,
    },
  ],
  events: [
    {
      request_id: 'req_b_detail_0000002',
      seq: 1,
      event: { kind: 'text', message_id: 'msg_2', text: '乙的中文回答' },
    },
    {
      request_id: 'req_b_detail_0000002',
      seq: 2,
      event: { kind: 'terminal', status: 'incomplete', error: 'stream_closed' },
    },
  ],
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

test('search_first_message：按标题、首条消息或会话 ID 做字面子串匹配', async () => {
  const sessions = [
    { ...session('build_a', '今晚检查 API[2] 延时'), organization: { title: '服务 Alpha', revision: 1 } },
    session('build_b', '今晚检查 API2 延时'),
    { ...session('build_c', ''), first_message: null },
  ]
  const fetchMock = vi.fn(async (url: string) => json(200, url === '/api/sessions' ? { sessions } : { items: [] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const search = await screen.findByRole('searchbox', { name: '搜索会话' })
  fireEvent.change(search, { target: { value: '  检查 api[2]  ' } })
  expect(screen.getByText('build_a')).toBeTruthy()
  expect(screen.queryByText('build_b')).toBeNull()
  expect(screen.queryByText('build_c')).toBeNull()
  fireEvent.change(search, { target: { value: ' alpha ' } })
  expect(screen.getByText('服务 Alpha')).toBeTruthy()
  expect(screen.getAllByRole('listitem')).toHaveLength(1)
  fireEvent.change(search, { target: { value: 'ILD_C' } })
  expect(screen.getByText('build_c')).toBeTruthy()
  expect(screen.queryByText('build_a')).toBeNull()
  fireEvent.change(search, { target: { value: 'laptop' } })
  expect(screen.queryByRole('listitem')).toBeNull()
  expect(fetchMock.mock.calls.map(([url]) => url)).toEqual(['/api/sessions', '/api/session-activity'])
})

test('session_title：冲突时刷新服务端标题，保留输入并等待确认新修订', async () => {
  mockDialog()
  const user = userEvent.setup()
  const writes: unknown[] = []
  let organization = { title: '原标题', pinned: false, revision: 1 }
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    if (url === '/api/sessions') return json(200, { sessions: [{ ...sessionA, organization }, sessionB] })
    if (url === '/api/sessions/clw_ses_a/title') {
      writes.push(JSON.parse(String(init?.body)))
      return writes.length === 1 ? json(409, { error: 'revision_conflict' }) : json(200, { title: '新标题', revision: 3 })
    }
    return json(200, { items: [] })
  })
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /修改会话标题/ }))
  const field = screen.getByRole('textbox', { name: '会话标题' }) as HTMLInputElement
  expect(field.value).toBe('原标题')
  await user.clear(field)
  await user.type(field, '新标题')
  organization = { title: '另一端', pinned: true, revision: 2 }
  await user.click(screen.getByRole('button', { name: '保存标题' }))
  await user.click(await screen.findByRole('button', { name: '刷新标题' }))
  expect(field.value).toBe('新标题')
  expect(within(screen.getByRole('dialog')).getByText(/另一端/)).toBeTruthy()
  expect(writes).toEqual([{ title: '新标题', expected_revision: 1 }])
  await user.click(screen.getByRole('button', { name: '保存标题' }))
  expect(await screen.findByText('新标题')).toBeTruthy()
  expect(writes[1]).toEqual({ title: '新标题', expected_revision: 2 })
  expect(screen.getByRole('button', { name: '取消置顶 · 新标题' })).toBeTruthy()
})

test('session_pin：旧修订冲突后核对新标题，置顶和取消只提交目标值并恢复原序', async () => {
  const user = userEvent.setup()
  const writes: unknown[] = []
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    if (url === '/api/sessions') {
      const organization = { title: writes.length ? '另一端' : '原标题', pinned: false, revision: writes.length }
      return json(200, { sessions: [sessionA, { ...sessionB, organization }] })
    }
    if (url === '/api/sessions/clw_ses_b/pinned') {
      writes.push(JSON.parse(String(init?.body)))
      return writes.length === 1 ? json(409, { error: 'revision_conflict' })
        : json(200, { pinned: writes.length === 2, revision: writes.length })
    }
    return json(200, { items: [activity(sessionA.id, 'waiting'), activity(sessionB.id, 'waiting')] })
  })
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  const order = () => nav.getAllByRole('listitem').map((row) => within(row).getByText(/^clw_ses_/).textContent)
  const inbox = () => within(nav.getByRole('region', { name: '集中待办' })).getAllByText(/^clw_ses_/).map((el) => el.textContent)
  await user.click(await nav.findByRole('button', { name: '置顶会话 · 原标题' }))
  expect(await nav.findByText(/会话已在别处更新.*核对/)).toBeTruthy()
  expect(writes).toEqual([{ pinned: true, expected_revision: 0 }])
  expect(order()).toEqual([sessionA.id, sessionB.id])
  await user.click(nav.getByRole('button', { name: '置顶会话 · 另一端' }))
  expect(order()).toEqual([sessionB.id, sessionA.id])
  expect(inbox()).toEqual([sessionA.id, sessionA.id, sessionB.id, sessionB.id])
  await user.click(nav.getByRole('button', { name: '取消置顶 · 另一端' }))
  expect(order()).toEqual([sessionA.id, sessionB.id])
  expect(inbox()).toEqual([sessionA.id, sessionA.id, sessionB.id, sessionB.id])
  expect(writes.slice(1)).toEqual([{ pinned: true, expected_revision: 1 }, { pinned: false, expected_revision: 2 }])
})

test('session_archive：归档隐藏置顶会话，在归档区查看历史并移回，保留置顶', async () => {
  const user = userEvent.setup()
  const writes: unknown[] = []
  const refreshed = deferred<Response>()
  const items = [activity(sessionA.id, 'completed')]
  let reads = 0
  const organization = { title: '巡检', pinned: true, archived: false, revision: 2 }
  vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
    if (url === '/api/sessions') return json(200, { sessions: [sessionB, { ...sessionA, organization }] })
    if (url === '/api/session-activity') return ++reads === 1 ? json(200, { items }) : refreshed.promise
    if (url === '/api/sessions/clw_ses_a/archived') {
      writes.push(JSON.parse(String(init?.body)))
      return json(200, { archived: writes.length === 1, revision: writes.length + 2 })
    }
    return json(200, detailA)
  })
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  const archive = await nav.findByRole('button', { name: '归档会话 · 巡检' })
  view.rerender(<Chat {...props} chatResync={1} />)
  expect(nav.getByRole('button', { name: '归档会话 · 巡检' })).toHaveProperty('disabled', true)
  await act(async () => refreshed.resolve(json(200, { items })))
  await user.click(archive)
  expect(nav.queryByText('巡检')).toBeNull()
  expect(nav.getByRole('option', { name: '全部状态 · 1' })).toBeTruthy()
  await user.click(nav.getByRole('button', { name: /归档区/ }))
  expect(nav.queryByText(sessionB.first_message)).toBeNull()
  await user.click(nav.getByRole('button', { name: /巡检.*已结束/ }))
  expect(await screen.findByText('甲的中文回答')).toBeTruthy()
  await user.click(nav.getByRole('button', { name: '移回常规列表 · 巡检' }))
  expect(nav.getByText('没有匹配的会话')).toBeTruthy()
  await user.click(nav.getByRole('button', { name: '清空筛选' }))
  expect(nav.getByRole('button', { name: '取消置顶 · 巡检' })).toBeTruthy()
  expect(writes).toEqual([{ archived: true, expected_revision: 2 }, { archived: false, expected_revision: 3 }])
})

test('session_archive：提交前出现新活动，拒绝归档并刷新待办，不自动重试', async () => {
  const organization = { title: '巡检', pinned: false, archived: false, revision: 0 }
  let writes = 0
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return json(200, { sessions: [{ ...sessionA, organization }] })
    if (url === '/api/session-activity') return json(200, { items: [activity(sessionA.id, writes ? 'waiting' : 'completed')] })
    writes++
    return json(409, { error: 'session_not_ended' })
  })
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  await userEvent.click(await nav.findByRole('button', { name: '归档会话 · 巡检' }))
  expect(await nav.findByRole('alert')).toHaveProperty('textContent', '会话状态已变化，仅已结束的会话可以归档。')
  expect(await nav.findByText('待办 2')).toBeTruthy()
  expect(nav.queryByRole('button', { name: /归档会话/ })).toBeNull()
  expect(writes).toBe(1)
})

test('intersect_device_bot：按稳定 ID 区分同名设备与 Bot，和搜索取交集，可单选普通会话', async () => {
  const user = userEvent.setup()
  const sessions = [
    { ...session('a', '修复甲'), bot_id: 'bot1' },
    { ...session('b', '修复乙'), bot_id: 'bot2' },
    { ...session('c', '修复丙'), bot_id: 'bot1', environment_id: 'env_two' },
    { ...session('d', '查看丁'), bot_id: 'bot1' },
    session('e', '修复戊'),
  ]
  const bots = ['bot1', 'bot2'].map((id) => ({ id, name: '助手', status: 'enabled' }))
  const fetchMock = vi.fn(async (url: string) => json(200, url === '/api/sessions' ? { sessions } : { bots }))
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  await user.type(await nav.findByRole('searchbox'), '修复')
  await user.click(nav.getByRole('button', { name: '筛选设备和 Bot' }))
  await user.selectOptions(
    nav.getByRole('combobox', { name: '设备' }),
    await screen.findByRole('option', { name: /laptop.*env_laptop_alice/ }),
  )
  await user.selectOptions(
    nav.getByRole('combobox', { name: 'Bot' }),
    await screen.findByRole('option', { name: /助手.*bot1/ }),
  )
  expect(nav.getAllByRole('listitem')).toHaveLength(1)
  expect(nav.getByText('修复甲')).toBeTruthy()
  await user.selectOptions(
    nav.getByRole('combobox', { name: 'Bot' }),
    await screen.findByRole('option', { name: '普通会话' }),
  )
  expect(nav.getAllByRole('listitem')).toHaveLength(1)
  expect(nav.getByText('修复戊')).toBeTruthy()
  expect(fetchMock.mock.calls.map(([url]) => url)).toEqual(['/api/sessions', '/api/session-activity', '/api/bots'])
})

test.each(['设备', 'Bot'])('重连后只清除已无会话的%s筛选，保留搜索和另一筛选条件', async (removed) => {
  const user = userEvent.setup()
  const sessions = [
    { ...session('a', '检查甲'), bot_id: 'b1' },
    { ...session('b', '检查乙'), bot_id: 'b1', environment_id: 'env_two' },
    { ...session('c', '检查丙'), bot_id: 'b2' },
    { ...session('d', '普通任务'), bot_id: 'b1' },
  ]
  const bots = ['b1', 'b2'].map((id) => ({ id, name: id, status: 'enabled' }))
  vi.stubGlobal('fetch', async (url: string) => json(200, url === '/api/sessions' ? { sessions } : { bots }))
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  const search = await nav.findByRole('searchbox')
  await user.type(search, '检查')
  await user.click(nav.getByRole('button', { name: '筛选设备和 Bot' }))
  const device = nav.getByRole('combobox', { name: '设备' })
  const bot = nav.getByRole('combobox', { name: 'Bot' })
  const dropDevice = removed === '设备'
  await user.selectOptions(device, dropDevice ? 'env_two' : 'env_laptop_alice')
  await user.selectOptions(bot, dropDevice ? 'bot:b1' : 'bot:b2')
  expect(nav.getByText(dropDevice ? '检查乙' : '检查丙')).toBeTruthy()

  view.rerender(<Chat {...props} connection="reconnecting" />)
  sessions.splice(dropDevice ? 1 : 2, 1)
  view.rerender(<Chat {...props} connection="connected" />)
  expect(await nav.findByText('检查甲')).toBeTruthy()
  expect(nav.getAllByRole('listitem')).toHaveLength(1)
  expect(search).toHaveProperty('value', '检查')
  expect(device).toHaveProperty('value', dropDevice ? '' : 'env_laptop_alice')
  expect(bot).toHaveProperty('value', dropDevice ? 'bot:b1' : 'all')
})

test('deleted_bot_history：已删除和已禁用的 Bot 历史可筛选，缺项不推断删除，不读提示词', async () => {
  const user = userEvent.setup()
  const sessions = ['old', 'idle', 'unknown'].map((bot_id) => ({
    ...session('session_' + bot_id, '任务 ' + bot_id),
    bot_id,
    bot_snapshot: { ...sessionA, bot_id, version: 1, connection_generation: 1, prompt: '隐藏的词' },
  }))
  const bots = [
    { id: 'old', name: '旧助手', status: 'deleted' },
    { id: 'idle', name: '暂停助手', status: 'disabled' },
    { id: 'other', name: '目录外助手', status: 'enabled' },
  ]
  vi.stubGlobal('fetch', async (url: string) => json(200, url === '/api/sessions' ? { sessions } : { bots }))
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  expect(await nav.findByRole('button', { name: /任务 old.*已删除.*旧助手/ })).toBeTruthy()
  expect(nav.getByRole('button', { name: /任务 idle.*已禁用.*暂停助手/ })).toBeTruthy()
  expect(nav.getByRole('button', { name: /任务 unknown.*身份不可用/ })).toBeTruthy()
  await user.click(nav.getByRole('button', { name: '筛选设备和 Bot' }))
  expect(screen.queryByRole('option', { name: /目录外助手/ })).toBeNull()
  await user.selectOptions(
    nav.getByRole('combobox', { name: 'Bot' }),
    await screen.findByRole('option', { name: /已删除.*旧助手.*old/ }),
  )
  expect(nav.getAllByRole('listitem')).toHaveLength(1)
  expect(nav.getByText('任务 old')).toBeTruthy()
  await user.type(nav.getByRole('searchbox'), '隐藏的词')
  expect(nav.queryByRole('listitem')).toBeNull()
})

test('clearing_keeps_selection：清空组合筛选按原序恢复，不改变当前目标或草稿', async () => {
  const user = userEvent.setup()
  const sessions = [sessionB, sessionA]
  const fetchMock = vi.fn(async (url: string) => json(200, url === '/api/sessions' ? { sessions } : detailA))
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  await user.click(await nav.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('甲的中文回答')
  const draft = screen.getByRole('textbox', { name: '消息' })
  await user.type(draft, '保留草稿')
  await user.click(nav.getByRole('button', { name: '筛选设备和 Bot' }))
  await user.selectOptions(
    nav.getByRole('combobox', { name: '设备' }),
    await screen.findByRole('option', { name: /laptop/ }),
  )
  await user.type(nav.getByRole('searchbox'), '无匹配')
  expect(nav.getByText('没有匹配的会话')).toBeTruthy()
  expect(screen.getByText('甲的中文回答')).toBeTruthy()
  expect(draft).toHaveProperty('value', '保留草稿')
  await user.click(nav.getByRole('button', { name: '清空筛选' }))
  expect(nav.getByRole('searchbox')).toHaveProperty('value', '')
  expect(nav.getByText('全部设备')).toBeTruthy()
  expect(nav.getAllByRole('listitem').map((item) => within(item).getByText(/会话.的问题/).textContent))
    .toEqual(['会话乙的问题', '会话甲的问题'])
  expect(nav.getByRole('button', { current: 'page' }).textContent).toContain('会话甲的问题')
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '保留草稿')
  expect(fetchMock.mock.calls.map(([url]) => url)).toEqual(['/api/sessions', '/api/session-activity', '/api/sessions/clw_ses_a'])
})

test('Bot 目录无权限时仅显示身份不可用，不查询详情或显示响应中的配置', async () => {
  const sessions = [{ ...sessionA, bot_id: 'bot_a' }]
  const fetchMock = vi.fn(async (url: string) => url === '/api/sessions'
    ? json(200, { sessions })
    : json(403, { bots: [{ id: 'bot_a', status: 'deleted', name: '不应显示' }] }))
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  expect(await screen.findByRole('button', { name: /会话甲.*身份不可用/ })).toBeTruthy()
  expect(screen.queryByText(/已删除|不应显示/)).toBeNull()
  expect(fetchMock.mock.calls.map(([url]) => url)).toEqual(['/api/sessions', '/api/session-activity', '/api/bots'])
})

test('换账号后不沿用筛选，忽略上次登录的迟到结果，只响应当前登录的 401', async () => {
  const sessions = [{ ...sessionA, bot_id: 'bot_a', organization: { title: null, pinned: false, revision: 0 } }]
  const pin = deferred<Response>()
  const old = deferred<Response>()
  const current = deferred<Response>()
  const expire = vi.fn()
  let reads = 0
  vi.stubGlobal('fetch', async (url: string) => url === '/api/sessions'
    ? json(200, { sessions })
    : url.endsWith('/pinned') ? pin.promise
    : url === '/api/session-activity' ? json(200, { items: [] }) : ++reads === 1 ? old.promise : current.promise)
  const first = render(<Chat {...props} onSessionExpired={expire} />)
  await userEvent.click(await screen.findByRole('button', { name: /置顶会话/ }))
  await userEvent.type(await screen.findByRole('searchbox'), '前一账号')
  first.unmount()
  render(<Chat {...props} onSessionExpired={expire} />)
  expect(await screen.findByRole('searchbox')).toHaveProperty('value', '')
  await act(async () => pin.resolve(json(401, {})))
  await act(async () => old.resolve(json(401, {})))
  expect(expire).not.toHaveBeenCalled()
  await act(async () => current.resolve(json(401, {})))
  expect(expire).toHaveBeenCalledTimes(1)
})

test('会话列表可重新打开历史、显示工具终态但不在界面展示原生标识，切换会话保留各自草稿且不串消息', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const { unmount } = render(<Chat {...props} />)

  const buttonA = await screen.findByRole('button', { name: /会话甲的问题/ })
  expect(await screen.findByText('clw_ses_a')).toBeTruthy()
  expect(screen.queryByText(/原生会话/)).toBeNull()
  await user.click(buttonA)
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(screen.getByText('甲的中文回答')).toBeTruthy()
  expect(screen.getByText('工具调用：read')).toBeTruthy()
  expect(screen.getAllByText('已完成').length).toBeGreaterThan(0)
  expect(screen.queryByText(/原生会话/)).toBeNull()

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '甲的草稿')
  expect(textbox).toHaveProperty('value', '甲的草稿')

  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByText('甲的中文回答')).toBeNull()
  expect(screen.getByText('流已中断，未确认完成')).toBeTruthy()
  expect(screen.queryByText('已完成')).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')

  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的中文回答')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '甲的草稿')

  unmount()
  expect(fetchMock.mock.calls.every(([url]) => !String(url).includes('cancel'))).toBe(true)
  expect(fetchMock.mock.calls.every(([url]) => !String(url).includes('interrupt'))).toBe(true)
})

async function openAgentReply(initial: string) {
  const request = detailA.requests[0]!
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url !== '/api/sessions/' + sessionA.id) throw new Error('Unexpected request')
    return json(200, {
      ...detailA,
      requests: [{ ...request, text: '[原文](https://example.org)' }],
      events: [
        { ...detailA.events[2], seq: 1, event: { ...detailA.events[2]!.event, name: '**工具**' } },
        { request_id: request.request_id, seq: 2, event: { kind: 'delta', message_id: 'a', delta: initial } },
      ],
    })
  })
  const { rerender } = render(<Chat {...props} />)
  fireEvent.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('正在输出…')
  let seq = 2
  return (event: object) => {
    const data = {
      type: 'chat_event', session_id: sessionA.id, request_id: request.request_id,
      seq: ++seq, event: { message_id: 'a', ...event },
    }
    rerender(<Chat {...props} chatEvents={[{ nonce: seq, data }]} />)
  }
}

test('markdown_stream_fence 分段围栏闭合前显示原文，完整回复替换增量且不重复代码', async () => {
  const first = '```ts\n  const x = 1\n``'
  const send = await openAgentReply(first)
  const turn = within(screen.getByRole('article', { name: '一轮对话' }))
  expect(turn.getByText(/const x/).textContent).toContain(first)
  expect(turn.queryByRole('code')).toBeNull()
  send({ kind: 'delta', delta: '`' })
  expect(await turn.findByRole('code')).toHaveProperty('textContent', '  const x = 1\n')
  send({ kind: 'text', text: first + '`\n\n执行完毕' })
  expect(await turn.findByText('执行完毕')).toBeTruthy()
  expect(turn.getAllByRole('code')).toHaveLength(1)
  expect(turn.queryByText('正在输出…')).toBeNull()
})

test('scroll_anchor_fence 长代码围栏闭合后横向阅读位置保留，后续输出不重置', async () => {
  const code = Array.from({ length: 120 }, (_, i) => 'line ' + i + ' : ' + 'x'.repeat(180) + '\n').join('')
  const source = '~~~txt\n' + code
  const send = await openAgentReply(source)
  const turn = within(screen.getByRole('article', { name: '一轮对话' }))
  const raw = turn.getByText(/line 40 :/).closest('pre')
  expect(raw).toHaveProperty('textContent', source)
  expect(turn.queryByRole('button', { name: '复制代码' })).toBeNull()
  raw!.scrollLeft = 40
  send({ kind: 'delta', delta: '~~~' })
  const rendered = await turn.findByRole('code')
  expect(rendered.textContent).toBe(code)
  expect(rendered.closest('pre')).toHaveProperty('scrollLeft', 40)
  send({ kind: 'delta', delta: '\n\n继续输出' })
  expect(await turn.findByText('继续输出')).toBeTruthy()
  expect(turn.getByRole('code').closest('pre')).toHaveProperty('scrollLeft', 40)
})

test('copy_preserves_code 点击才复制，保留缩进、换行和空行，复制期间继续输出', async () => {
  const pending = deferred<void>()
  const writeText = vi.fn().mockReturnValueOnce(pending.promise).mockRejectedValueOnce(new Error())
  vi.stubGlobal('navigator', { clipboard: { writeText } })
  const code = '  first\r\n\tsecond  \r\n\r\n'
  const send = await openAgentReply('~~~~sh\r\n' + code + '~~~~')
  const copy = screen.getByRole('button', { name: '复制代码' })
  expect(writeText).not.toHaveBeenCalled()
  copy.focus()
  fireEvent.click(copy)
  expect(writeText).toHaveBeenCalledWith(code)
  send({ kind: 'delta', delta: '\n\n更多内容' })
  expect(await screen.findByText('更多内容')).toBeTruthy()
  expect(document.activeElement).toBe(copy)
  pending.resolve()
  expect(await screen.findByText('已复制')).toBeTruthy()
  fireEvent.click(copy)
  expect(await screen.findByText(/请手动选择代码复制/)).toBeTruthy()
  expect(screen.getByText(/first/)).toHaveProperty('textContent', code)
  expect(writeText).toHaveBeenCalledTimes(2)
})

test('unsafe_markup_inert 只让 Agent 正文中的 HTTP(S) 链接可操作，原始标记与图片不加载', async () => {
  await openAgentReply([
    '<img src="https://example.org/photo"><script>noop()</script>',
    '![图片](https://example.org/pic) [无效](//example.org) [本地](/api)',
    '[未知](javascript:void) [数据](data:text/html,example) [坏地址](https://)',
    '[帮助](https://example.org/docs) [状态](http://example.org/health)',
  ].join('\n'))
  const article = screen.getByRole('article', { name: '一轮对话' })
  const turn = within(article)
  expect(turn.getByText('[原文](https://example.org)')).toBeTruthy()
  expect(turn.getByText('工具调用：**工具**')).toBeTruthy()
  expect(article.querySelector('img, script, iframe')).toBeNull()
  expect(turn.getAllByRole('link').map((link) => link.getAttribute('href'))).toEqual([
    'https://example.org/docs', 'http://example.org/health',
  ])
  expect(turn.getByRole('link', { name: '帮助' }).getAttribute('rel')).toContain('noreferrer')
})

test('scroll_anchor_stable 向上阅读时流式列表和表格更新不跳底，主动返回才继续跟随', async () => {
  let resize!: () => void
  vi.stubGlobal('ResizeObserver', class {
    constructor(callback: () => void) { resize = callback }
    observe() {}
    disconnect() {}
  })
  const send = await openAgentReply('**操作建议**\n\n- 查看日志\n- 运行 `pwd`')
  const history = screen.getByRole('region', { name: '消息历史' })
  Object.defineProperties(history, { scrollHeight: { value: 800 }, clientHeight: { value: 200 } })
  history.scrollTop = 55
  fireEvent.scroll(history)
  send({ kind: 'delta', delta: '\n\n服务 | 状态\n--- | ---\nWeb | 正常' })
  expect(await within(history).findByRole('cell', { name: '正常' })).toBeTruthy()
  expect(within(history).getByText('操作建议').tagName).toBe('STRONG')
  expect(within(history).getByText('pwd').tagName).toBe('CODE')
  expect(within(history).getByText('查看日志').tagName).toBe('LI')
  resize()
  expect(history.scrollTop).toBe(55)
  fireEvent.click(screen.getByRole('button', { name: '回到底部' }))
  expect(history.scrollTop).toBe(history.scrollHeight)
})

test('Chat 真实接线调用树与取消控制：只发 body epoch 与完整 snapshot header，仅触发一次共享树 GET 不重拉详情', async () => {
  const user = userEvent.setup()
  const cancelCalls: Array<{ url: string; init?: RequestInit }> = []
  let treeGets = 0
  let detailGets = 0
  let rootState = 'running'

  const delegationRoot = () => ({
    delegation_id: 'dlg_chat_cancel',
    parent_session_id: 'clw_ses_a',
    parent_delegation_id: null,
    root_delegation_id: 'dlg_chat_cancel',
    depth: 1,
    caller_kind: 'http_browser',
    state: rootState,
    uncertain_reason: null,
    needs_verification: false,
    error_code: null,
    result_delivery_state: 'none',
    result_summary: null,
    target_snapshot: {
      environment_id: 'env_laptop_alice',
      instance_id: 'opencode-work',
      system_account: 'alice',
      directory: '/work/project',
      canonical_directory: '/work/project',
      provider_id: 'litellm',
      model_id: 'glm--glm-5.4',
      variant: 'default',
    },
    child_session_id: 'child_chat',
    child_request_id: 'request_chat',
    controller_kind: 'http_browser',
    controller_id: 'account:1',
    controller_epoch: 9,
    next_action: null,
    created_at: 100,
    updated_at: 110,
    terminal_at: rootState === 'cancelled' ? 120 : null,
    result_delivered_at: null,
    queued_supplements: [],
    cancel_operations: [],
    children: [],
  })

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      detailGets += 1
      return json(200, detailA)
    }
    if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
      treeGets += 1
      return json(200, {
        session_id: 'clw_ses_a',
        roots: [delegationRoot()],
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === '/api/delegations/dlg_chat_cancel/cancel' && init?.method === 'POST') {
      cancelCalls.push({ url, init })
      return json(202, {
        cancel_id: 'cancel_chat',
        status: 'accepted',
        targets: [{ delegation_id: 'dlg_chat_cancel', outcome: 'pending' }],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<Chat {...props} csrfToken="csrf-chat" />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  const detailGetsBeforeCancel = detailGets

  await user.click(screen.getByRole('button', { name: '调用树' }))
  const panel = await screen.findByRole('complementary', { name: '调用树面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: /dlg_chat_cancel/ }))
  expect(treeGets).toBe(1)

  const cancelRegion = within(panel).getByRole('region', { name: '取消控制' })
  await user.click(within(cancelRegion).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(cancelCalls).toHaveLength(1))
  await waitFor(() => expect(treeGets).toBe(2))

  const req = cancelCalls[0]!
  expect(req.url).toBe('/api/delegations/dlg_chat_cancel/cancel')
  expect(new URL(req.url, 'https://clowder.test').search).toBe('')
  expect(req.init?.credentials).toBe('same-origin')
  expect(JSON.parse(String(req.init?.body))).toEqual({ scope: 'tree', expected_controller_epoch: 9 })
  const headers = new Headers(req.init?.headers)
  expect(headers.get('X-CSRF-Token')).toBe('csrf-chat')
  expect(headers.get('Idempotency-Key')).toBeTruthy()
  expect(headers.get('X-Controller-Epoch')).toBe('9')

  // Cancel must trigger shared tree GET only and NEVER reload session detail.
  expect(detailGets).toBe(detailGetsBeforeCancel)
  // Operation result stays visible while projection is still running.
  expect(within(cancelRegion).getByText('cancel_chat')).toBeTruthy()
  expect(within(cancelRegion).getByText('等待权威树确认')).toBeTruthy()
})

test('Chat 真实接线取消返回 401 只清理 snapshot 并回调会话失效，不写 tombstone 也不刷新树', async () => {
  const user = userEvent.setup()
  let treeGets = 0
  const onSessionExpired = vi.fn()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
      treeGets += 1
      return json(200, {
        session_id: 'clw_ses_a',
        roots: [
          {
            delegation_id: 'dlg_chat_401',
            parent_session_id: 'clw_ses_a',
            parent_delegation_id: null,
            root_delegation_id: 'dlg_chat_401',
            depth: 1,
            caller_kind: 'http_browser',
            state: 'running',
            uncertain_reason: null,
            needs_verification: false,
            error_code: null,
            result_delivery_state: 'none',
            result_summary: null,
            target_snapshot: {
              environment_id: 'env_laptop_alice',
              instance_id: 'opencode-work',
              system_account: 'alice',
              directory: '/work/project',
              canonical_directory: '/work/project',
              provider_id: 'litellm',
              model_id: 'glm--glm-5.4',
              variant: 'default',
            },
            child_session_id: 'child_chat_401',
            child_request_id: 'request_chat_401',
            controller_kind: 'http_browser',
            controller_id: 'account:1',
            controller_epoch: 3,
            next_action: null,
            created_at: 100,
            updated_at: 110,
            terminal_at: null,
            result_delivered_at: null,
            queued_supplements: [],
            cancel_operations: [],
            children: [],
          },
        ],
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === '/api/delegations/dlg_chat_401/cancel' && init?.method === 'POST') {
      return json(401, { error: 'session_expired' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<Chat {...props} csrfToken="csrf-chat" onSessionExpired={onSessionExpired} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await user.click(screen.getByRole('button', { name: '调用树' }))
  const panel = await screen.findByRole('complementary', { name: '调用树面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: /dlg_chat_401/ }))
  expect(treeGets).toBe(1)

  const cancelRegion = within(panel).getByRole('region', { name: '取消控制' })
  await user.click(within(cancelRegion).getByRole('button', { name: /取消控制/ }))
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
  expect(treeGets).toBe(1)
  // After 401 cleared snapshots (without tombstone), child/tree reports missing snapshot rather than tombstone invalidated.
  expect(within(cancelRegion).queryByText(/快照已失效/)).toBeNull()
})

test('中文输入法组词与 Shift+Enter 不发送，Enter 发送保留换行中文与目标绑定并清空草稿', async () => {
  let firstPost = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      firstPost += 1
      return json(202, {
        session: { ...sessionA, first_message: '第一行\n第二行 中文' },
        request: { request_id: 'req_test', session_id: 'clw_ses_a', text: '', state: 'accepted' },
      })
    }
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: { ...sessionA, first_message: '第一行\n第二行 中文' },
        requests: [
          {
            request_id: 'req_placeholder',
            session_id: 'clw_ses_a',
            text: '第一行\n第二行 中文',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await waitFor(() => expect((textbox as HTMLTextAreaElement).disabled).toBe(false))

  fireEvent.compositionStart(textbox)
  fireEvent.change(textbox, { target: { value: '中文组词' } })
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter' })
  expect(firstPost).toBe(0)
  fireEvent.compositionEnd(textbox)
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter', shiftKey: true })
  expect(firstPost).toBe(0)

  fireEvent.change(textbox, { target: { value: '第一行\n第二行 中文' } })
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter' })
  await waitFor(() => expect(firstPost).toBe(1))
  const postCall = fetchMock.mock.calls.find(([, init]) => init?.method === 'POST')
  const body = JSON.parse(String(postCall?.[1]?.body)) as Record<string, unknown>
  expect(body.text).toBe('第一行\n第二行 中文')
  expect(body.environment_id).toBe('env_laptop_alice')
  expect(body.instance_id).toBe('opencode-work')
  expect(body.directory).toBe('/work/project')
  expect(body.canonical_directory).toBe('/work/project')
  expect(body.connection_generation).toBe(7)
  expect(body.model).toEqual({
    provider_id: 'litellm',
    id: 'glm--glm-5.4',
    variant: 'default',
  })
  expect(String(body.request_id).length).toBeGreaterThanOrEqual(16)
  expect(await screen.findByText('消息已提交，页面关闭后任务仍会继续。')).toBeTruthy()
  expect(screen.queryByText(/原生会话/)).toBeNull()
  await waitFor(() =>
    expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', ''),
  )
})

test.each([
  {
    name: '409/failed 明确失败',
    status: 409,
    body: { error: 'request_conflict', state: 'failed' },
    alert: '消息未提交',
    button: '发送',
    sameId: false,
  },
  {
    name: '409/stale_controller_epoch 确定拒绝',
    status: 409,
    body: { error: 'stale_controller_epoch' },
    alert: '控制权已被其他客户端更新',
    button: '发送',
    sameId: false,
  },
  {
    name: '409/uncertain 结果不确定',
    status: 409,
    body: { error: 'target_generation_mismatch', state: 'uncertain' },
    alert: '提交结果不确定',
    button: '重试提交',
    sameId: true,
  },
  {
    name: '409/submitting 仍在提交',
    status: 409,
    body: { error: 'request_in_flight', state: 'submitting' },
    alert: '请求仍在提交中',
    button: '继续提交',
    sameId: true,
  },
  {
    name: '502/failed 明确失败',
    status: 502,
    body: { error: 'query_failed', state: 'failed' },
    alert: '消息未提交',
    button: '发送',
    sameId: false,
  },
  {
    name: '422/failed 明确失败',
    status: 422,
    body: { error: 'invalid_directory', state: 'failed' },
    alert: '工作目录无效',
    button: '发送',
    sameId: false,
  },
])(
  '提交错误状态解析：$name 保留草稿并明确按钮/提示/请求 ID 规则',
  async ({ status, body, alert, button, sameId }) => {
    const posts: Record<string, unknown>[] = []
    let attempt = 0
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
        return json(200, { sessions: [] })
      }
      if (url === '/api/sessions' && init?.method === 'POST') {
        posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
        attempt += 1
        if (attempt === 1) return json(status, body)
        return json(202, { session: sessionA, request: {} })
      }
      if (url === '/api/sessions/clw_ses_a') {
        return json(200, { session: sessionA, requests: [], events: [] })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await screen.findByText('暂无会话')
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.type(textbox, '错误状态中文消息')
    await user.click(screen.getByRole('button', { name: '发送' }))
    expect(await screen.findByRole('alert')).toHaveProperty(
      'textContent',
      expect.stringContaining(alert),
    )
    expect(textbox).toHaveProperty('value', '错误状态中文消息')
    expect(screen.getByRole('button', { name: button })).toBeTruthy()
    expect(screen.getByRole('alert').textContent).toContain(alert)
    const retryNotice = screen.queryByText(/复用请求 ID/)
    if (sameId) {
      expect(retryNotice).toBeTruthy()
    } else {
      expect(retryNotice).toBeNull()
      expect(screen.getByRole('alert').textContent).toContain('消息未提交')
    }
    await user.click(screen.getByRole('button', { name: button }))
    await waitFor(() => expect(posts.length).toBe(2))
    expect(posts[0]?.request_id === posts[1]?.request_id).toBe(sameId)
  },
)

test.each(['execution_account_mismatch', 'environment_revoked'] as const)('普通会话收到 %s 后仍可再次发送，且不伪造 X-Controller-Epoch', async (code) => {
  const user = userEvent.setup()
  let posts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) return json(200, { sessions: [] })
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts += 1
      if (posts === 1) return json(409, { error: code, state: 'failed' })
      return json(202, { session: sessionA, request: { request_id: 'req_retry', session_id: sessionA.id, text: 'retry', state: 'accepted' } })
    }
    if (url === `/api/sessions/${sessionA.id}`) return json(200, { ...detailA, session: sessionA, requests: [], events: [] })
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '普通会话重试')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/账号核对未通过|运行环境已撤销/))
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toBe(2))
  const second = fetchMock.mock.calls.filter(([, request]) => request?.method === 'POST')[1]?.[1]
  const secondHeaders = second?.headers as Record<string, string> | undefined
  expect(secondHeaders?.['X-Controller-Epoch']).toBeUndefined()
})

test('新会话提交结果不确定后更换目标不复用旧请求 ID；切换会话保留各自不确定请求', async () => {
  const posts: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      posts.push(body)
      if (posts.length <= 3)
        return json(503, { error: 'request_timeout', state: 'uncertain' })
      return json(202, {
        session: body.session_id === 'clw_ses_b' ? sessionB : sessionA,
        request: {},
      })
    }
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByRole('button', { name: /会话甲的问题/ })
  await user.click(screen.getByRole('button', { name: '新会话' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '换目标测试')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  const firstId = posts[0]?.request_id

  rerender(<Chat {...props} target={targetTwo} />)
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toBeTruthy())
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts.length).toBe(2))
  expect(posts[1]?.request_id).not.toBe(firstId)
  expect(posts[1]?.canonical_directory).toBe('/work/other')

  // Session A has its own uncertain retry record, preserved across switching.
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '会话内不确定')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts.length).toBe(3))
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  const sessionRequestId = posts[2]?.request_id
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '会话内不确定')
  await user.click(screen.getByRole('button', { name: '重试提交' }))
  await waitFor(() => expect(posts.length).toBe(4))
  expect(posts[3]?.request_id).toBe(sessionRequestId)
})

test('晚到的成功或失败 POST 响应不会切回旧会话或覆盖当前会话历史、草稿与提示', async () => {
  const pendingResponses = new Map<string, ReturnType<typeof deferred<Response>>>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      const gate = deferred<Response>()
      pendingResponses.set(String(body.request_id), gate)
      return gate.promise
    }
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '甲的慢消息')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(pendingResponses.size).toBe(1))
  const successId = [...pendingResponses.keys()][0]!
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  pendingResponses.get(successId)!.resolve(
    json(202, { session: { ...sessionA, first_message: '甲的慢消息' }, request: {} }),
  )
  await waitFor(() => expect(pendingResponses.size).toBe(1))
  // Still on B; A's late success did not switch the view or touch B's draft.
  expect(screen.getByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByText('甲的完整问题')).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '乙的草稿')
  expect(screen.getByRole('button', { name: /会话乙的问题/ }).getAttribute('aria-current')).toBe(
    'page',
  )
  expect(screen.queryByText('消息已提交，页面关闭后任务仍会继续。')).toBeNull()

  expect(screen.getByRole('button', { name: /甲的慢消息/ })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /甲的慢消息/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.clear(screen.getByRole('textbox', { name: '消息' }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '甲的失败消息')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(pendingResponses.size).toBe(2))
  const failureId = [...pendingResponses.keys()].find((key) => key !== successId)!
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  pendingResponses.get(failureId)!.resolve(
    json(409, { error: 'target_generation_mismatch', state: 'uncertain' }),
  )
  await waitFor(() => expect(screen.queryByRole('button', { name: '发送' })).toBeTruthy())
  expect(screen.getByText('乙的中文回答')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '乙的草稿')
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.queryByText(/复用请求 ID/)).toBeNull()
})

test('会话详情未返回时先到的实时事件会缓存，同批多事件与交错会话不丢不串，旧快照不覆盖已合并事件', async () => {
  let detailResolve = deferred<Response>()
  let detailCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      detailCalls += 1
      if (detailCalls === 1) return detailResolve.promise
      return json(200, {
        session: sessionA,
        requests: [
          {
            request_id: 'req_a_detail_0000001',
            session_id: 'clw_ses_a',
            text: '等待授权与工具',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  const batch: ChatEventMessage[] = [
    {
      nonce: 1,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: 'req_a_detail_0000001',
        seq: 1,
        event: { kind: 'permission', permission_id: 'per_1', action: 'write' },
      },
    },
    {
      nonce: 2,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_b',
        request_id: 'req_b_detail_0000002',
        seq: 99,
        event: { kind: 'text', message_id: 'msg_b', text: '不应出现在甲' },
      },
    },
    {
      nonce: 3,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: 'req_a_detail_0000001',
        seq: 2,
        event: {
          kind: 'tool',
          message_id: 'msg_1',
          tool_call_id: 'call_live',
          name: 'write',
          state: 'called',
        },
      },
    },
  ]
  rerender(<Chat {...props} chatEvents={batch} />)
  detailResolve.resolve(
    json(200, {
      session: sessionA,
      requests: [
        {
          request_id: 'req_a_detail_0000001',
          session_id: 'clw_ses_a',
          text: '等待授权与工具',
          state: 'accepted',
          error: null,
          created_at: 1,
          updated_at: 1,
        },
      ],
      events: [],
    }),
  )
  expect(await screen.findByText('等待授权')).toBeTruthy()
  expect(screen.getByText('操作：写入文件')).toBeTruthy()
  expect(await screen.findByText('工具调用：write')).toBeTruthy()
  expect(screen.getByText('执行中')).toBeTruthy()
  expect(screen.queryByText('不应出现在甲')).toBeNull()

  // A stale snapshot reload triggered by chat_resync must merge by seq and
  // preserve the live events already rendered.
  const allEvents: ChatEventMessage[] = [
    ...batch,
    {
      nonce: 4,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: 'req_a_detail_0000001',
        seq: 3,
        event: { kind: 'terminal', status: 'incomplete', error: 'stream_closed' },
      },
    },
  ]
  rerender(<Chat {...props} chatEvents={allEvents} chatResync={1} />)
  await waitFor(() => expect(detailCalls).toBe(2))
  expect(await screen.findByText('流已中断，未确认完成')).toBeTruthy()
  expect(screen.getByText('工具调用：write')).toBeTruthy()
  expect(screen.getByText('操作：写入文件')).toBeTruthy()
  expect(await screen.findByText(/实时事件存在缺口/)).toBeTruthy()
  expect(screen.queryByText('乙的中文回答')).toBeNull()
  expect(screen.queryByText('不应出现在甲')).toBeNull()
})

test('真实事件显示等待授权并保留状态，断流终态不显示为完成', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: sessionA,
        requests: [
          {
            request_id: 'req_live_00000000001',
            session_id: 'clw_ses_a',
            text: '等待授权与断流',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const { rerender } = render(<Chat {...props} />)
  const user = userEvent.setup()
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('等待授权与断流')).toBeTruthy()
  expect(screen.getByText(/已提交，等待上游输出/)).toBeTruthy()

  const permissionEvent: ChatEventMessage = {
    nonce: 1,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_a',
      request_id: 'req_live_00000000001',
      seq: 1,
      event: { kind: 'permission', permission_id: 'per_1', action: 'write' },
    },
  }
  rerender(<Chat {...props} chatEvents={[permissionEvent]} />)
  expect(await screen.findByText('等待授权')).toBeTruthy()
  expect(screen.getByText('操作：写入文件')).toBeTruthy()
  expect(screen.getByText(/本轮不会自动批准/)).toBeTruthy()
  expect(screen.queryByRole('button', { name: /批准/ })).toBeNull()

  const terminalEvent: ChatEventMessage = {
    nonce: 2,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_a',
      request_id: 'req_live_00000000001',
      seq: 2,
      event: { kind: 'terminal', status: 'incomplete', error: 'stream_closed' },
    },
  }
  rerender(<Chat {...props} chatEvents={[permissionEvent, terminalEvent]} />)
  expect(await screen.findByText('流已中断，未确认完成')).toBeTruthy()
  expect(screen.queryByText('已完成')).toBeNull()
})

test.each([
  { name: '修改顶部目标', nextTarget: targetTwo },
  { name: '清空顶部目标', nextTarget: null },
])(
  '已有会话收到 uncertain 后$name仍复用同一 session_id 绑定的请求 ID',
  async ({ nextTarget }) => {
    const posts: Record<string, unknown>[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
        return json(200, { sessions: [sessionA] })
      }
      if (url === '/api/sessions' && init?.method === 'POST') {
        const body = JSON.parse(String(init.body)) as Record<string, unknown>
        posts.push(body)
        if (posts.length === 1) {
          return json(409, { error: 'request_timeout', state: 'uncertain' })
        }
        return json(202, { session: sessionA, request: {} })
      }
      if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    const { rerender } = render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findByText('甲的完整问题')).toBeTruthy()
    await user.type(screen.getByRole('textbox', { name: '消息' }), '已有会话重试')
    await user.click(screen.getByRole('button', { name: '发送' }))
    expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
    rerender(<Chat {...props} target={nextTarget} />)
    await waitFor(() => expect(screen.getByRole('button', { name: '重试提交' })).toBeTruthy())
    expect(screen.getByText(/复用请求 ID/)).toBeTruthy()
    await user.click(screen.getByRole('button', { name: '重试提交' }))
    await waitFor(() => expect(posts.length).toBe(2))
    expect(posts[0]?.request_id).toBe(posts[1]?.request_id)
    expect(posts[0]?.session_id).toBe('clw_ses_a')
  },
)

test('已有会话延迟 POST 成功期间修改顶部目标仍刷新当前会话并展示新问题与实时回复', async () => {
  const gate = deferred<Response>()
  let accepted = false
  let detailCalls = 0
  const newRequest = {
    request_id: 'req_delayed_00000001',
    session_id: 'clw_ses_a',
    text: '延迟问题',
    state: 'accepted',
    error: null,
    created_at: 3,
    updated_at: 3,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return gate.promise
    if (url === '/api/sessions/clw_ses_a') {
      detailCalls += 1
      return json(200, {
        session: sessionA,
        requests: accepted ? [newRequest] : [],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '延迟问题')
  await user.click(screen.getByRole('button', { name: '发送' }))
  // Change the top target picker while the existing-session POST is pending.
  rerender(<Chat {...props} target={targetTwo} />)
  accepted = true
  gate.resolve(json(202, { session: sessionA, request: newRequest }))
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(await screen.findByText('延迟问题')).toBeTruthy()
  const events: ChatEventMessage[] = [
    {
      nonce: 1,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequest.request_id,
        seq: 1,
        event: { kind: 'delta', message_id: 'msg_d', delta: '延迟' },
      },
    },
    {
      nonce: 2,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequest.request_id,
        seq: 2,
        event: { kind: 'text', message_id: 'msg_d', text: '延迟回答' },
      },
    },
    {
      nonce: 3,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequest.request_id,
        seq: 3,
        event: { kind: 'terminal', status: 'succeeded', error: null },
      },
    },
  ]
  rerender(<Chat {...props} target={targetTwo} chatEvents={events} />)
  expect(await screen.findByText('延迟回答')).toBeTruthy()
  expect(screen.getAllByText('已完成').length).toBeGreaterThan(0)
  expect(screen.getByRole('button', { name: /会话甲的问题/ }).getAttribute('aria-current')).toBe(
    'page',
  )
})

test('大量连续 delta 同一批次完整合并，消费回调释放队列游标', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: sessionA,
        requests: [
          {
            request_id: 'req_many_delta_000001',
            session_id: 'clw_ses_a',
            text: '大量增量',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const consumed = vi.fn()
  const events: ChatEventMessage[] = Array.from({ length: 1000 }, (_, index) => ({
    nonce: index + 1,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_a',
      request_id: 'req_many_delta_000001',
      seq: index + 1,
      event: { kind: 'delta', message_id: 'msg_many', delta: '中' },
    },
  }))
  const user = userEvent.setup()
  const { rerender } = render(
    <Chat {...props} chatEvents={[]} onChatEventsConsumed={consumed} />,
  )
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('大量增量')
  rerender(<Chat {...props} chatEvents={events} onChatEventsConsumed={consumed} />)
  await waitFor(() => expect(consumed).toHaveBeenCalledWith(1000))
  expect(await screen.findByText('中'.repeat(1000))).toBeTruthy()
})

test('首次会话列表 GET 慢返回不会覆盖期间 POST 已创建的会话', async () => {
  const listGate = deferred<Response>()
  let listCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      listCalls += 1
      if (listCalls === 1) return listGate.promise
      return json(200, { sessions: [sessionA] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      return json(202, {
        session: { ...sessionA, first_message: '新建会话问题' },
        request: {
          request_id: 'req_new_race_0000001',
          session_id: 'clw_ses_a',
          text: '新建会话问题',
          state: 'accepted',
          error: null,
          created_at: 1,
          updated_at: 1,
        },
      })
    }
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: { ...sessionA, first_message: '新建会话问题' },
        requests: [
          {
            request_id: 'req_new_race_0000001',
            session_id: 'clw_ses_a',
            text: '新建会话问题',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  expect(await screen.findByText('正在加载会话列表…')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '新建会话问题')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect((await screen.findAllByText('新建会话问题')).length).toBeGreaterThan(0)
  expect(screen.getByRole('button', { name: /新建会话问题/ })).toBeTruthy()
  // Old empty snapshot arrives late; the created session must stay listed.
  listGate.resolve(json(200, { sessions: [] }))
  await waitFor(() => expect(listCalls).toBe(1))
  await waitFor(() =>
    expect(screen.getByRole('button', { name: /新建会话问题/ })).toBeTruthy(),
  )
  expect(screen.getByRole('button', { name: /新建会话问题/ }).getAttribute('aria-current')).toBe(
    'page',
  )
})

test('已有会话延迟 POST 后甲→乙→甲仍合并成功请求、旧快照不覆盖 accepted 并展示实时回复', async () => {
  const postGate = deferred<Response>()
  const staleGate = deferred<Response>()
  let detailACalls = 0
  const oldRequest = {
    request_id: 'req_a_detail_0000001',
    session_id: 'clw_ses_a',
    text: '甲的完整问题',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const newRequestSubmitting = {
    request_id: 'req_switch_back_0001',
    session_id: 'clw_ses_a',
    text: '甲新问题',
    state: 'submitting',
    error: null,
    created_at: 2,
    updated_at: 2,
  }
  const newRequestAccepted = {
    ...newRequestSubmitting,
    state: 'accepted',
    error: null,
    updated_at: 3,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_a') {
      detailACalls += 1
      if (detailACalls === 1) return json(200, detailA)
      if (detailACalls === 2) return staleGate.promise
      return json(200, {
        session: sessionA,
        requests: [oldRequest, newRequestSubmitting],
        events: [],
      })
    }
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '甲新问题')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  await waitFor(() => expect(detailACalls).toBe(2))
  // The detail reload for the same session returned a snapshot still saying
  // submitting for the new request.
  staleGate.resolve(
    json(200, {
      session: sessionA,
      requests: [oldRequest, newRequestSubmitting],
      events: [],
    }),
  )
  expect(await screen.findByText('正在提交')).toBeTruthy()
  // Success response arrives while current selection is back on A even though
  // selectionEpoch changed through A -> B -> A.
  postGate.resolve(json(202, { session: sessionA, request: newRequestAccepted }))
  await waitFor(() => expect(detailACalls).toBeGreaterThanOrEqual(3))
  await waitFor(() => expect(screen.queryByText('正在提交')).toBeNull())
  expect(screen.getAllByText('已提交').length).toBeGreaterThan(0)
  const events: ChatEventMessage[] = [
    {
      nonce: 1,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequestAccepted.request_id,
        seq: 5,
        event: { kind: 'delta', message_id: 'msg_sb', delta: '甲' },
      },
    },
    {
      nonce: 2,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequestAccepted.request_id,
        seq: 6,
        event: { kind: 'text', message_id: 'msg_sb', text: '甲新回复' },
      },
    },
    {
      nonce: 3,
      data: {
        type: 'chat_event',
        session_id: 'clw_ses_a',
        request_id: newRequestAccepted.request_id,
        seq: 7,
        event: { kind: 'terminal', status: 'succeeded', error: null },
      },
    },
  ]
  rerender(<Chat {...props} chatEvents={events} />)
  expect(await screen.findByText('甲新回复')).toBeTruthy()
  expect(screen.getAllByText('已完成').length).toBeGreaterThan(0)
})

test.each([
  { name: 'uncertain', state: 'uncertain', error: 'request_timeout' },
  { name: 'submitting', state: 'submitting', error: 'request_in_flight' },
])(
  '延迟 POST 期间改草稿后收到 $name：提示区分上一次结果，复用提示只在草稿匹配时出现',
  async ({ state, error }) => {
    const gate = deferred<Response>()
    const posts: Record<string, unknown>[] = []
    let attempt = 0
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
        return json(200, { sessions: [sessionA] })
      }
      if (url === '/api/sessions' && init?.method === 'POST') {
        attempt += 1
        posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
        if (attempt === 1) return gate.promise
        return json(202, { session: sessionA, request: {} })
      }
      if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.type(textbox, '原始发送文本')
    await user.click(screen.getByRole('button', { name: '发送' }))
    await user.clear(textbox)
    await user.type(textbox, '修改后的新草稿')
    gate.resolve(json(409, { error, state }))
    expect(await screen.findByRole('alert')).toHaveProperty(
      'textContent',
      expect.stringContaining('上一次提交'),
    )
    const alert = screen.getByRole('alert')
    expect(alert.id).toBeTruthy()
    expect(textbox.getAttribute('aria-describedby')?.split(' ')).toContain(alert.id)
    expect(screen.getByRole('alert').textContent).not.toContain('复用')
    expect(await screen.findByText(/当前草稿已修改/)).toBeTruthy()
    expect(screen.getByText(new RegExp(String(posts[0]?.request_id)))).toBeTruthy()
    expect(screen.queryByText(/复用请求 ID/)).toBeNull()
    expect(screen.getByRole('button', { name: '发送' })).toBeTruthy()
    expect(textbox).toHaveProperty('value', '修改后的新草稿')
    await user.click(screen.getByRole('button', { name: '发送' }))
    await waitFor(() => expect(posts.length).toBe(2))
    expect(posts[1]?.request_id).not.toBe(posts[0]?.request_id)
    expect(posts[1]?.text).toBe('修改后的新草稿')
  },
)

test('改草稿后可通过恢复上次提交文本核对并复用原请求 ID', async () => {
  const gate = deferred<Response>()
  const posts: Record<string, unknown>[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      posts.push(JSON.parse(String(init.body)) as Record<string, unknown>)
      if (posts.length === 1) return gate.promise
      return json(202, { session: sessionA, request: {} })
    }
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '需要核对的原文')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await user.clear(textbox)
  await user.type(textbox, '临时新草稿')
  gate.resolve(json(409, { error: 'request_timeout', state: 'uncertain' }))
  expect(await screen.findByRole('button', { name: '恢复上次提交文本' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '需要核对的原文')
  expect(screen.getByText(/复用请求 ID/)).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试提交' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '重试提交' }))
  await waitFor(() => expect(posts.length).toBe(2))
  expect(posts[1]?.request_id).toBe(posts[0]?.request_id)
  expect(posts[1]?.text).toBe('需要核对的原文')
})

test('未打开会话只记录刷新标记与最新 seq，打开时从持久化历史恢复且不保留未持久化事件', async () => {
  let detailBCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') {
      detailBCalls += 1
      return json(200, {
        session: sessionB,
        requests: [
          {
            request_id: 'req_b_detail_0000002',
            session_id: 'clw_ses_b',
            text: '乙持久化问题',
            state: 'accepted',
            error: null,
            created_at: 2,
            updated_at: 2,
          },
        ],
        events: [
          {
            request_id: 'req_b_detail_0000002',
            seq: 5,
            event: { kind: 'text', message_id: 'msg_b_hist', text: '乙持久化历史' },
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('甲的中文回答')
  // Many events for unopened B are received while A stays active; they must
  // not accumulate payload buffers for B.
  const unopenedEvents: ChatEventMessage[] = Array.from({ length: 500 }, (_, index) => ({
    nonce: index + 1,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_b',
      request_id: 'req_b_detail_0000002',
      seq: 100 + index,
      event: { kind: 'delta', message_id: 'msg_unopened', delta: '未持久化' },
    },
  }))
  rerender(<Chat {...props} chatEvents={unopenedEvents} />)
  expect(screen.queryByText(/未持久化/)).toBeNull()
  expect(detailBCalls).toBe(0)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙持久化历史')).toBeTruthy()
  expect(detailBCalls).toBe(1)
  expect(screen.queryByText(/未持久化/)).toBeNull()
})

test.each([
  { status: 'succeeded', label: '已完成', waiting: false },
  { status: 'failed', label: '执行失败', waiting: false },
  { status: 'interrupted', label: '已中断', waiting: false },
  { status: 'incomplete', label: '流已中断，未确认完成', waiting: true },
])(
  'permission 后收到 $status 终态：$waiting 保留等待授权，否则保留授权历史并取消等待提示',
  async ({ status, label, waiting }) => {
    const request = {
      request_id: 'req_perm_term_000001',
      session_id: 'clw_ses_a',
      text: '授权与终态',
      state: 'accepted',
      error: null,
      created_at: 1,
      updated_at: 1,
    }
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
      if (url === '/api/sessions/clw_ses_a') {
        return json(200, {
          session: sessionA,
          requests: [request],
          events: [
            {
              request_id: request.request_id,
              seq: 1,
              event: { kind: 'permission', permission_id: 'per_1', action: 'write' },
            },
            {
              request_id: request.request_id,
              seq: 2,
              event: {
                kind: 'terminal',
                status,
                error: status === 'succeeded' ? null : 'safe_error',
              },
            },
          ],
        })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findByText('授权与终态')).toBeTruthy()
    expect(await screen.findByText(new RegExp(label))).toBeTruthy()
    if (waiting) {
      expect(screen.getByText('等待授权')).toBeTruthy()
      expect(screen.queryByText('授权历史')).toBeNull()
    } else {
      expect(screen.queryByText('等待授权')).toBeNull()
      expect(screen.getByText('授权历史')).toBeTruthy()
      expect(screen.getByText('操作：写入文件')).toBeTruthy()
    }
  },
)

test.each([
  { name: 'failed', status: 422, body: { error: 'invalid_directory', state: 'failed' }, state: 'failed', error: 'invalid_directory', badge: '未提交（失败）', button: '发送', retrySame: false },
  { name: 'uncertain', status: 409, body: { error: 'request_timeout', state: 'uncertain' }, state: 'uncertain', error: 'request_timeout', badge: '提交结果不确定', button: '重试提交', retrySame: true },
])(
  'A→B→A 后收到晚到 $name 响应会同步历史状态并与提示/按钮/ID 一致',
  async ({ status, body, state, error, badge, button, retrySame }) => {
    const postGate = deferred<Response>()
    const staleGate = deferred<Response>()
    const finalGate = deferred<Response>()
    let detailCalls = 0
    let persistedState = 'submitting'
    let capturedReqId = ''
    const oldRequest = {
      request_id: 'req_a_detail_0000001',
      session_id: 'clw_ses_a',
      text: '甲的完整问题',
      state: 'accepted',
      error: null,
      created_at: 1,
      updated_at: 1,
    }
    const newRequest = (requestState: string, requestError: string | null) => ({
      request_id: capturedReqId,
      session_id: 'clw_ses_a',
      text: '甲晚到失败问题',
      state: requestState,
      error: requestError,
      created_at: 2,
      updated_at: 2,
    })
    const posts: Record<string, unknown>[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
        return json(200, { sessions: [sessionA, sessionB] })
      }
      if (url === '/api/sessions' && init?.method === 'POST') {
        const postBody = JSON.parse(String(init.body)) as Record<string, unknown>
        posts.push(postBody)
        if (!capturedReqId) capturedReqId = String(postBody.request_id)
        if (posts.length === 1) return postGate.promise
        return json(202, { session: sessionA, request: newRequest('accepted', null) })
      }
      if (url === '/api/sessions/clw_ses_a') {
        detailCalls += 1
        if (detailCalls === 1) return json(200, detailA)
        if (detailCalls === 2) return staleGate.promise
        if (detailCalls === 3) return finalGate.promise
        return json(200, {
          session: sessionA,
          requests: [oldRequest, newRequest(persistedState, persistedState === 'submitting' ? null : error)],
          events: [],
        })
      }
      if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    await screen.findByText('甲的完整问题')
    await user.type(screen.getByRole('textbox', { name: '消息' }), '甲晚到失败问题')
    await user.click(screen.getByRole('button', { name: '发送' }))
    await waitFor(() => expect(capturedReqId).not.toBe(''))
    await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
    await screen.findByText('乙的中文回答')
    await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
    await waitFor(() => expect(detailCalls).toBe(2))
    staleGate.resolve(
      json(200, {
        session: sessionA,
        requests: [oldRequest, newRequest('submitting', null)],
        events: [],
      }),
    )
    expect(await screen.findByText('正在提交')).toBeTruthy()
    persistedState = state
    postGate.resolve(json(status, body))
    await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(3))
    // The final GET is still pending; the local matching request must update
    // using the actual POST request id captured above.
    expect(await screen.findByText(badge)).toBeTruthy()
    await waitFor(() => expect(screen.queryByText('正在提交')).toBeNull())
    // Single-request late updates must preserve history order; only a full
    // detail snapshot decides ordering.
    const turns = screen.getAllByRole('article', { name: '一轮对话' })
    expect(turns.length).toBe(2)
    expect(turns[0]?.textContent).toContain('甲的完整问题')
    expect(turns[1]?.textContent).toContain('甲晚到失败问题')
    finalGate.resolve(
      json(200, {
        session: sessionA,
        requests: [
          oldRequest,
          newRequest(persistedState, persistedState === 'submitting' ? null : error),
        ],
        events: [],
      }),
    )
    expect(await screen.findByText(badge)).toBeTruthy()
    expect(screen.queryByText('正在提交')).toBeNull()
    expect(await screen.findByRole('alert')).toHaveProperty(
      'textContent',
      expect.stringContaining('上一次提交'),
    )
    expect(screen.getByRole('button', { name: button })).toBeTruthy()
    if (retrySame) {
      expect(screen.getByText(/复用请求 ID/)).toBeTruthy()
      await user.click(screen.getByRole('button', { name: '重试提交' }))
      await waitFor(() => expect(posts.length).toBe(2))
      expect(posts[1]?.request_id).toBe(posts[0]?.request_id)
    } else {
      expect(screen.getByRole('alert').textContent).toContain('消息未提交')
      expect(screen.queryByText(/复用请求 ID/)).toBeNull()
    }
  },
)

test('request_conflict 不会把历史中已 accepted 的原请求误改为 failed', async () => {
  const acceptedRequest = {
    request_id: 'req_conflict_fixed_01',
    session_id: 'clw_ses_a',
    text: '已经被接受的原消息',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionA] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      return json(409, { error: 'request_conflict', state: 'failed' })
    }
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, { session: sessionA, requests: [acceptedRequest], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const originalRandomUuid = globalThis.crypto.randomUUID
  Object.defineProperty(globalThis.crypto, 'randomUUID', {
    configurable: true,
    value: () => 'req_conflict_fixed_01',
  })
  try {
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    await screen.findByText('已经被接受的原消息')
    await user.type(screen.getByRole('textbox', { name: '消息' }), '冲突的新内容')
    await user.click(screen.getByRole('button', { name: '发送' }))
    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(screen.getAllByText('已提交').length).toBeGreaterThan(0)
    expect(screen.queryByText('未提交（失败）')).toBeNull()
    expect(screen.getByText('已经被接受的原消息')).toBeTruthy()
  } finally {
    Object.defineProperty(globalThis.crypto, 'randomUUID', {
      configurable: true,
      value: originalRandomUuid,
    })
  }
})

test('首次 POST 延迟期间切换到已有会话，成功后清除已发送的新会话草稿且不动当前会话草稿', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_created', first_message: '新会话首条' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_created') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await screen.findByRole('button', { name: /会话乙的问题/ })
  const newTextbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(newTextbox, '新会话首条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await new Promise((resolveWait) => setTimeout(resolveWait, 30))
  // Still viewing B with its draft; new session sent text was cleared.
  expect(screen.getByText('乙的中文回答')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '乙的草稿')
  await user.click(screen.getByRole('button', { name: '新会话' }))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
})

test('首次 POST 延迟期间修改新会话草稿，成功后把后续编辑带入新会话并清空新会话入口草稿', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_created2', first_message: '已发送原文' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_created2') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '已发送原文')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await user.clear(textbox)
  await user.type(textbox, '发送后继续编辑的内容')
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await waitFor(() =>
    expect(screen.getByRole('button', { name: /已发送原文/ }).getAttribute('aria-current')).toBe(
      'page',
    ),
  )
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty(
    'value',
    '发送后继续编辑的内容',
  )
  await user.click(screen.getByRole('button', { name: '新会话' }))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
})

test('首次 POST 延迟期间切换目标，成功后不覆盖新目标草稿也不强行进入旧目标会话', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_created3', first_message: '旧目标原文' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_created3') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '旧目标原文')
  await user.click(screen.getByRole('button', { name: '发送' }))
  rerender(<Chat {...props} target={targetTwo} />)
  await user.clear(textbox)
  await user.type(textbox, '新目标草稿')
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await new Promise((resolveWait) => setTimeout(resolveWait, 40))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '新目标草稿')
  expect(screen.getByRole('button', { name: /旧目标原文/ }).getAttribute('aria-current')).toBeNull()
})

test('当前会话详情未返回时 pending 事件超过上限仅留刷新标记并从历史补齐', async () => {
  const firstDetail = deferred<Response>()
  let detailCalls = 0
  const request = {
    request_id: 'req_overflow_0000001',
    session_id: 'clw_ses_a',
    text: '缓存上限',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      detailCalls += 1
      if (detailCalls === 1) return firstDetail.promise
      return json(200, {
        session: sessionA,
        requests: [request],
        events: [
          {
            request_id: request.request_id,
            seq: 500,
            event: { kind: 'text', message_id: 'msg_hist', text: '历史补齐内容' },
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  const flood: ChatEventMessage[] = Array.from({ length: 300 }, (_, index) => ({
    nonce: index + 1,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_a',
      request_id: request.request_id,
      seq: index + 1,
      event: { kind: 'delta', message_id: 'msg_flood', delta: '超限内容' },
    },
  }))
  rerender(<Chat {...props} chatEvents={flood} />)
  firstDetail.resolve(
    json(200, { session: sessionA, requests: [request], events: [] }),
  )
  expect(await screen.findByText('历史补齐内容')).toBeTruthy()
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(screen.queryByText(/超限内容/)).toBeNull()
})

test('切换目标但不编辑，旧目标首次 POST 成功后已发送草稿不再遗留', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_switch_clear', first_message: '目标A已发送' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_switch_clear') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '目标A已发送')
  await user.click(screen.getByRole('button', { name: '发送' }))
  rerender(<Chat {...props} target={targetTwo} />)
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await new Promise((resolveWait) => setTimeout(resolveWait, 40))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
  rerender(<Chat {...props} target={target} />)
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
})

test('切换目标并重新输入相同文本，旧目标成功响应不清除新目标草稿', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_retype_keep', first_message: '相同文本' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_retype_keep') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '相同文本')
  await user.click(screen.getByRole('button', { name: '发送' }))
  rerender(<Chat {...props} target={targetTwo} />)
  await user.clear(textbox)
  await user.type(textbox, '相同文本')
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await new Promise((resolveWait) => setTimeout(resolveWait, 40))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '相同文本')
})

test('目标切换后编辑草稿再进入已有会话，旧目标成功响应不误清其他目标或会话草稿', async () => {
  const postGate = deferred<Response>()
  const newSession = { ...sessionA, id: 'clw_ses_other_target', first_message: '目标A原文' }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') return postGate.promise
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_other_target') {
      return json(200, { session: newSession, requests: [], events: [] })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByRole('button', { name: /会话乙的问题/ })
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '目标A原文')
  await user.click(screen.getByRole('button', { name: '发送' }))
  rerender(<Chat {...props} target={targetTwo} />)
  await user.clear(textbox)
  await user.type(textbox, '目标B新草稿')
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  await screen.findByText('乙的中文回答')
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙独立草稿')
  postGate.resolve(json(202, { session: newSession, request: {} }))
  await new Promise((resolveWait) => setTimeout(resolveWait, 40))
  expect(screen.getByText('乙的中文回答')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '乙独立草稿')
  await user.click(screen.getByRole('button', { name: '新会话' }))
  rerender(<Chat {...props} target={targetTwo} />)
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '目标B新草稿')
})

test('当前会话 pending 缓冲按 UTF-8 字节上限截断：未超数量但中文超过 32KiB 时从历史补齐', async () => {
  const firstDetail = deferred<Response>()
  let detailCalls = 0
  const request = {
    request_id: 'req_cn_overflow_00001',
    session_id: 'clw_ses_a',
    text: '中文字节上限',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      detailCalls += 1
      if (detailCalls === 1) return firstDetail.promise
      return json(200, {
        session: sessionA,
        requests: [request],
        events: [
          {
            request_id: request.request_id,
            seq: 81,
            event: { kind: 'text', message_id: 'msg_cn_hist', text: '中文历史补齐' },
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  const chinese = '中'.repeat(300)
  const flood: ChatEventMessage[] = Array.from({ length: 80 }, (_, index) => ({
    nonce: index + 1,
    data: {
      type: 'chat_event',
      session_id: 'clw_ses_a',
      request_id: request.request_id,
      seq: index + 1,
      event: { kind: 'delta', message_id: 'msg_cn_flood', delta: chinese },
    },
  }))
  rerender(<Chat {...props} chatEvents={flood} />)
  firstDetail.resolve(json(200, { session: sessionA, requests: [request], events: [] }))
  expect(await screen.findByText('中文历史补齐')).toBeTruthy()
  await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
  expect(screen.queryByText(chinese)).toBeNull()
})

test.each([
  {
    name: 'status(running)',
    event: { kind: 'status', status: 'running' },
  },
  {
    name: 'delta 输出',
    event: { kind: 'delta', message_id: 'msg_running', delta: '开始输出' },
  },
])(
  'accepted 未收到运行事件显示「已提交，等待执行」，收到 $name 后才显示「运行中」',
  async ({ event }) => {
    const request = {
      request_id: 'req_wait_running_001',
      session_id: 'clw_ses_a',
      text: '等待执行',
      state: 'accepted',
      error: null,
      created_at: 1,
      updated_at: 1,
    }
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
      if (url === '/api/sessions/clw_ses_a') {
        return json(200, { session: sessionA, requests: [request], events: [] })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    const { rerender } = render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findByText('已提交，等待执行')).toBeTruthy()
    expect(screen.queryByText('运行中')).toBeNull()
    rerender(
      <Chat
        {...props}
        chatEvents={[
          {
            nonce: 1,
            data: {
              type: 'chat_event',
              session_id: 'clw_ses_a',
              request_id: request.request_id,
              seq: 1,
              event,
            },
          },
        ]}
      />,
    )
    expect(await screen.findByText('运行中')).toBeTruthy()
    expect(screen.queryByText('已提交，等待执行')).toBeNull()
  },
)

test.each([
  {
    name: 'succeeded 带 stream_closed 错误',
    events: [
      {
        request_id: 'req_bad_terminal_001',
        seq: 1,
        event: { kind: 'terminal', status: 'succeeded', error: 'stream_closed' },
      },
    ],
  },
  {
    name: 'succeeded 带 timeout 错误',
    events: [
      {
        request_id: 'req_bad_terminal_001',
        seq: 1,
        event: { kind: 'terminal', status: 'succeeded', error: 'timeout' },
      },
    ],
  },
  {
    name: 'incomplete 后跟随 succeeded',
    events: [
      {
        request_id: 'req_bad_terminal_001',
        seq: 1,
        event: { kind: 'terminal', status: 'incomplete', error: 'stream_closed' },
      },
      {
        request_id: 'req_bad_terminal_001',
        seq: 2,
        event: { kind: 'terminal', status: 'succeeded', error: null },
      },
    ],
  },
])('Web 对矛盾终态保守展示：$name 不显示已完成', async ({ events }) => {
  const request = {
    request_id: 'req_bad_terminal_001',
    session_id: 'clw_ses_a',
    text: '矛盾终态展示',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, { session: sessionA, requests: [request], events })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('流已中断，未确认完成')).toBeTruthy()
  expect(screen.queryByText('已完成')).toBeNull()
})


test('首条提交期间打开列表中的提交中会话，POST 成功后合并请求并展示实时回复', async () => {
  const postGate = deferred<Response>()
  let postedRequestId = ''
  let accepted = false
  const ghostSession = {
    ...sessionA,
    id: 'clw_ses_submitting',
    first_message: '提交中首条',
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [{ ...ghostSession, organization: { title: null, revision: 2 } }] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      postedRequestId = String(body.request_id)
      return postGate.promise
    }
    if (url === '/api/sessions/clw_ses_submitting') {
      return json(200, {
        session: ghostSession,
        requests: [
          {
            request_id: postedRequestId,
            session_id: ghostSession.id,
            text: '提交中首条',
            state: accepted ? 'accepted' : 'submitting',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByRole('button', { name: /^提交中首条/ })
  await user.type(screen.getByRole('textbox', { name: '消息' }), '提交中首条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(postedRequestId).not.toBe(''))
  // The submitting record is already in the list; open it before POST returns.
  await user.click(screen.getByRole('button', { name: /^提交中首条/ }))
  expect(await screen.findByText('正在提交')).toBeTruthy()
  accepted = true
  const acceptedRequest = {
    request_id: postedRequestId,
    session_id: ghostSession.id,
    text: '提交中首条',
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
  postGate.resolve(
    json(202, {
      session: { ...ghostSession, organization: { title: '已清除', revision: 1 } },
      request: acceptedRequest,
    }),
  )
  expect(await screen.findByText('已提交')).toBeTruthy()
  expect(screen.getByRole('button', { name: /^提交中首条/ }).getAttribute('aria-current')).toBe(
    'page',
  )
  rerender(
    <Chat
      {...props}
      chatEvents={[
        {
          nonce: 1,
          data: {
            type: 'chat_event',
            session_id: ghostSession.id,
            request_id: postedRequestId,
            seq: 1,
            event: { kind: 'text', message_id: 'msg_live_ghost', text: '实时回复内容' },
          },
        },
        {
          nonce: 2,
          data: {
            type: 'chat_event',
            session_id: ghostSession.id,
            request_id: postedRequestId,
            seq: 2,
            event: { kind: 'terminal', status: 'succeeded', error: null },
          },
        },
      ]}
    />,
  )
  expect(await screen.findByText('实时回复内容')).toBeTruthy()
  expect(await screen.findByText('已完成')).toBeTruthy()
})

test('首条提交期间打开提交中会话，POST 失败后权威列表移除会话并保留其他会话续聊入口', async () => {
  const postGate = deferred<Response>()
  let listCalls = 0
  let postedRequestId = ''
  let failed = false
  const postedBodies: Record<string, unknown>[] = []
  const corrected = {
    ...sessionA,
    directory: targetTwo.directory,
    canonical_directory: targetTwo.canonicalDirectory,
    first_message: '将失败首条',
  }
  const ghostSession = {
    ...sessionA,
    id: 'clw_ses_ghost',
    first_message: '将失败首条',
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      listCalls += 1
      return json(200, {
        sessions: listCalls === 1 ? [ghostSession, sessionB] : [sessionB],
      })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      postedBodies.push(body)
      if (postedBodies.length === 1) {
        postedRequestId = String(body.request_id)
        return postGate.promise
      }
      if (postedBodies.length === 3) return json(202, { session: corrected })
      return json(202, {
        session: sessionB,
        request: {
          request_id: String(body.request_id),
          session_id: 'clw_ses_b',
          text: String(body.text),
          state: 'accepted',
          error: null,
          created_at: 2,
          updated_at: 2,
        },
      })
    }
    if (url === '/api/sessions/clw_ses_ghost') {
      return json(200, {
        session: ghostSession,
        requests: [
          {
            request_id: postedRequestId,
            session_id: ghostSession.id,
            text: '将失败首条',
            state: failed ? 'failed' : 'submitting',
            error: failed ? 'invalid_directory' : null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      })
    }
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: corrected,
        requests: [
          {
            ...detailA.requests[0],
            text: corrected.first_message,
            request_id: postedBodies[2]?.request_id,
          },
        ],
        events: [],
      })
    }
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByRole('button', { name: /将失败首条/ })
  await user.type(screen.getByRole('textbox', { name: '消息' }), '将失败首条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(postedRequestId).not.toBe(''))
  await user.click(screen.getByRole('button', { name: /将失败首条/ }))
  expect(await screen.findByText('正在提交')).toBeTruthy()
  failed = true
  postGate.resolve(json(422, { error: 'invalid_directory', state: 'failed' }))
  await waitFor(() => expect(listCalls).toBeGreaterThanOrEqual(2))
  await waitFor(() => expect(screen.queryByRole('button', { name: /将失败首条/ })).toBeNull())
  expect(screen.getByRole('textbox')).toHaveProperty('value', '将失败首条')
  expect(screen.queryByText(ghostSession.id)).toBeNull()
  expect(screen.getByRole('alert').textContent).toContain('消息未提交')
  expect(screen.getByRole('button', { name: /会话乙的问题/ })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '继续乙会话')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(postedBodies.length).toBe(2))
  expect(postedBodies[1]?.session_id).toBe('clw_ses_b')
  await user.click(screen.getByRole('button', { name: '新会话' }))
  rerender(<Chat {...props} target={targetTwo} />)
  await user.click(screen.getByRole('button', { name: '发送' }))
  await screen.findByText('已提交')
  expect(postedBodies).toHaveLength(3)
  expect(postedBodies[2]).not.toHaveProperty('session_id')
  expect(postedBodies[2]?.request_id).not.toBe(postedRequestId)
  expect(postedBodies[2]?.canonical_directory).toBe(targetTwo.canonicalDirectory)
  expect(postedBodies[2]?.text).toBe('将失败首条')
})

test.each([
  { name: '未知请求事件', initialRequests: [] as unknown[], initialBadge: null },
  {
    name: '仍处于提交中的请求事件',
    initialRequests: [
      {
        request_id: 'req_event_refresh_01',
        session_id: 'clw_ses_a',
        text: '重取请求记录',
        state: 'submitting',
        error: null,
        created_at: 1,
        updated_at: 1,
      },
    ],
    initialBadge: '正在提交',
  },
])(
  '当前会话收到$name时重新获取对应请求记录',
  async ({ initialRequests, initialBadge }) => {
    const requestId = 'req_event_refresh_01'
    let detailCalls = 0
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
      if (url === '/api/sessions/clw_ses_a') {
        detailCalls += 1
        if (detailCalls === 1) {
          return json(200, {
            session: sessionA,
            requests: initialRequests,
            events: [],
          })
        }
        return json(200, {
          session: sessionA,
          requests: [
            {
              request_id: requestId,
              session_id: 'clw_ses_a',
              text: '重取请求记录',
              state: 'accepted',
              error: null,
              created_at: 1,
              updated_at: 1,
            },
          ],
          events: [
            {
              request_id: requestId,
              seq: 1,
              event: { kind: 'text', message_id: 'msg_refetch', text: '重取后的回复' },
            },
          ],
        })
      }
      throw new Error('unexpected request ' + url)
    })
    vi.stubGlobal('fetch', fetchMock)
    const user = userEvent.setup()
    const { rerender } = render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    if (initialBadge) expect(await screen.findByText(initialBadge)).toBeTruthy()
    rerender(
      <Chat
        {...props}
        chatEvents={[
          {
            nonce: 1,
            data: {
              type: 'chat_event',
              session_id: 'clw_ses_a',
              request_id: requestId,
              seq: 1,
              event: { kind: 'delta', message_id: 'msg_refetch', delta: '增量' },
            },
          },
        ]}
      />,
    )
    await waitFor(() => expect(detailCalls).toBeGreaterThanOrEqual(2))
    expect(await screen.findByText('重取后的回复')).toBeTruthy()
    expect(await screen.findByText('已提交')).toBeTruthy()
  },
)

test.each([
  { name: '目标 A 先返回', first: 'A' as const },
  { name: '目标 B 先返回', first: 'B' as const },
])('两个目标共用未修改草稿的并发提交（$name）：草稿归属与当前视图保持一致', async ({ first }) => {
  const gateA = deferred<Response>()
  const gateB = deferred<Response>()
  const posts: Record<string, unknown>[] = []
  let requestA = ''
  let requestB = ''
  const sessionAConcurrent = {
    ...sessionA,
    id: 'clw_ses_target_a',
    first_message: '并发共用草稿',
  }
  const sessionBConcurrent = {
    ...sessionB,
    id: 'clw_ses_target_b',
    first_message: '并发共用草稿',
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      posts.push(body)
      if (body.canonical_directory === target.canonicalDirectory) {
        requestA = String(body.request_id)
        return gateA.promise
      }
      requestB = String(body.request_id)
      return gateB.promise
    }
    if (url === '/api/sessions/clw_ses_target_a') {
      return json(200, {
        session: sessionAConcurrent,
        requests: [
          {
            request_id: requestA,
            session_id: sessionAConcurrent.id,
            text: '并发共用草稿',
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [
          {
            request_id: requestA,
            seq: 1,
            event: { kind: 'text', message_id: 'msg_target_a', text: '目标A回复' },
          },
        ],
      })
    }
    if (url === '/api/sessions/clw_ses_target_b') {
      return json(200, {
        session: sessionBConcurrent,
        requests: [
          {
            request_id: requestB,
            session_id: sessionBConcurrent.id,
            text: '并发共用草稿',
            state: 'accepted',
            error: null,
            created_at: 2,
            updated_at: 2,
          },
        ],
        events: [
          {
            request_id: requestB,
            seq: 1,
            event: { kind: 'text', message_id: 'msg_target_b', text: '目标B回复' },
          },
        ],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  await user.type(screen.getByRole('textbox', { name: '消息' }), '并发共用草稿')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts.length).toBe(1))
  rerender(<Chat {...props} target={targetTwo} />)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  expect(textbox).toHaveProperty('value', '并发共用草稿')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts.length).toBe(2))
  expect(posts[0]?.canonical_directory).toBe(target.canonicalDirectory)
  expect(posts[1]?.canonical_directory).toBe(targetTwo.canonicalDirectory)
  expect(posts[0]?.request_id).not.toBe(posts[1]?.request_id)
  expect(textbox).toHaveProperty('value', '并发共用草稿')

  const resolveA = () =>
    gateA.resolve(
      json(202, {
        session: sessionAConcurrent,
        request: {
          request_id: requestA,
          session_id: sessionAConcurrent.id,
          text: '并发共用草稿',
          state: 'accepted',
          error: null,
          created_at: 1,
          updated_at: 1,
        },
      }),
    )
  const resolveB = () =>
    gateB.resolve(
      json(202, {
        session: sessionBConcurrent,
        request: {
          request_id: requestB,
          session_id: sessionBConcurrent.id,
          text: '并发共用草稿',
          state: 'accepted',
          error: null,
          created_at: 2,
          updated_at: 2,
        },
      }),
    )

  if (first === 'A') {
    resolveA()
    await waitFor(() => expect(screen.getByText('clw_ses_target_a')).toBeTruthy())
    expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty(
      'value',
      '并发共用草稿',
    )
    expect(screen.queryByText('目标A回复')).toBeNull()
    resolveB()
  } else {
    resolveB()
    expect(await screen.findByText('目标B回复')).toBeTruthy()
    expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
    resolveA()
    await waitFor(() => expect(screen.getByText('clw_ses_target_a')).toBeTruthy())
  }
  expect(await screen.findByText('目标B回复')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
  expect(screen.getByRole('button', { name: /clw_ses_target_b/ }).getAttribute('aria-current')).toBe(
    'page',
  )
  expect(screen.getByText('clw_ses_target_a')).toBeTruthy()
  expect(screen.queryByText('目标A回复')).toBeNull()
  await user.click(screen.getByRole('button', { name: /clw_ses_target_a/ }))
  expect(await screen.findByText('目标A回复')).toBeTruthy()
})

test.each([
  { state: 'uncertain', status: 503, error: 'request_timeout' },
  { state: 'submitting', status: 409, error: 'request_in_flight' },
])(
  '执行和详情先确认后，迟到的 $state 与失败的刷新不撤销确认或清除新草稿',
  async ({ state, status, error }) => {
    const post = deferred<Response>()
    let requestId = ''
    let detailCalls = 0
    const request = () => ({ ...detailA.requests[0], request_id: requestId, text: '新问题' })
    vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
      if (init?.method === 'POST') {
        requestId = JSON.parse(String(init.body)).request_id
        return post.promise
      }
      if (input === '/api/session-activity') return json(200, { items: [] })
      if (input === '/api/sessions') return json(200, { sessions: [sessionA] })
      detailCalls++
      if (detailCalls === 1) return json(200, detailA)
      if (detailCalls === 2)
        return json(200, { ...detailA, requests: [...detailA.requests, request()] })
      return json(500, { error: 'internal_error' })
    })
    const user = userEvent.setup()
    const { rerender } = render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    await screen.findByText('甲的完整问题')
    const box = screen.getByRole('textbox')
    await user.type(box, '新问题')
    await user.click(screen.getByRole('button', { name: '发送' }))
    const chatEvents = [
      {
        nonce: 1,
        data: {
          type: 'chat_event',
          session_id: sessionA.id,
          request_id: requestId,
          seq: 5,
          event: { kind: 'terminal', status: 'succeeded' },
        },
      },
    ]
    rerender(<Chat {...props} chatEvents={chatEvents} />)
    await screen.findByText('新问题')
    expect(screen.getAllByText('已提交')).toHaveLength(2)
    await user.clear(box)
    await user.type(box, '后续草稿')
    post.resolve(json(status, { error, state }))
    await screen.findByRole('button', { name: '发送' })
    expect(screen.getAllByText('已提交')).toHaveLength(2)
    expect(screen.queryByText(/上一次提交|复用请求 ID|正在提交|提交结果不确定/)).toBeNull()
    rerender(<Chat {...props} chatEvents={chatEvents} chatResync={1} />)
    await screen.findByText(/无法加载会话历史/)
    expect(screen.getAllByText('已提交')).toHaveLength(2)
    expect(screen.getAllByRole('article')[1]?.textContent).toContain('已完成')
    expect(screen.queryByText(/上一次提交|复用请求 ID|正在提交|提交结果不确定/)).toBeNull()
    expect(screen.queryByRole('button', { name: /重试提交|继续提交/ })).toBeNull()
    expect(box).toHaveProperty('value', '后续草稿')
  },
)

test('不确定后详情确认只清理对应请求的错误和重试，保留后续编辑', async () => {
  let requestId = ''
  let accepted = false
  vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
    if (init?.method === 'POST') {
      requestId = JSON.parse(String(init.body)).request_id
      return json(503, { error: 'request_timeout', state: 'uncertain' })
    }
    if (input === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (!accepted) return json(200, detailA)
    return json(200, {
      ...detailA,
      requests: [
        ...detailA.requests,
        { ...detailA.requests[0], request_id: requestId, text: '待核对' },
      ],
    })
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  const box = screen.getByRole('textbox')
  await user.type(box, '待核对')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await screen.findByRole('button', { name: '重试提交' })
  await user.type(box, '后续编辑')
  accepted = true
  rerender(<Chat {...props} chatResync={1} />)
  await screen.findByText('待核对')
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.queryByText(/恢复上次提交文本/)).toBeNull()
  expect(box).toHaveProperty('value', '待核对后续编辑')
})

test.each(['uncertain', 'network', 'switch'])(
  '空列表首次发送 %s 后迟到执行事件恢复会话和回复，无需重发且不抢走新选择',
  async (scenario) => {
    let listCalls = 0
    let executed = false
    const ids: string[] = []
    const events = () => [
      {
        request_id: ids[0],
        seq: 1,
        event: { kind: 'text', message_id: 'msg_first', text: '迟到的回复' },
      },
      { request_id: ids[0], seq: 2, event: { kind: 'terminal', status: 'succeeded' } },
    ]
    vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
      if (init?.method === 'POST') {
        ids.push(JSON.parse(String(init.body)).request_id)
        if (scenario === 'network') throw new TypeError('connection lost')
        return json(503, { state: 'uncertain', error: 'request_timeout' })
      }
      if (input === '/api/sessions') {
        listCalls++
        return json(200, {
          sessions: executed ? [sessionA, sessionB] : listCalls === 1 ? [] : [sessionB],
        })
      }
      if (input.endsWith(sessionB.id)) return json(200, detailB)
      return json(200, {
        session: sessionA,
        requests: [
          { ...detailA.requests[0], request_id: ids[0], text: sessionA.first_message },
        ],
        events: events(),
      })
    })
    const user = userEvent.setup()
    const { rerender } = render(<Chat {...props} />)
    await screen.findByText('暂无会话')
    await user.type(screen.getByRole('textbox'), sessionA.first_message)
    await user.click(screen.getByRole('button', { name: '发送' }))
    await screen.findByRole('button', { name: '重试提交' })
    const other = await screen.findByRole('button', { name: /会话乙的问题/ })
    if (scenario === 'switch') {
      await user.click(other)
      await screen.findByText('乙的中文回答')
      await user.type(screen.getByRole('textbox'), '乙的草稿')
    }
    executed = true
    const messages = events().map((event) => ({
      nonce: event.seq,
      data: { type: 'chat_event', session_id: sessionA.id, ...event },
    }))
    rerender(<Chat {...props} chatEvents={messages} />)
    const first = await screen.findByRole('button', { name: /会话甲的问题/ })
    if (scenario === 'switch') {
      expect(screen.getByRole('textbox')).toHaveProperty('value', '乙的草稿')
      expect(screen.getByText('乙的中文回答')).toBeTruthy()
      await user.click(first)
    }
    expect(await screen.findByText('迟到的回复')).toBeTruthy()
    expect(screen.getByText('已完成')).toBeTruthy()
    expect(screen.getByText('已提交')).toBeTruthy()
    await user.click(screen.getByRole('button', { name: '新会话' }))
    expect(screen.getByRole('textbox')).toHaveProperty('value', '')
    expect(screen.queryByRole('alert')).toBeNull()
    expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
    expect(ids).toHaveLength(1)
  },
)

test.each(['双击', 'Enter 后立即点击', '连续 Enter'])(
  '首次同目标同草稿快速%s只提交一次并建立一条会话',
  async (gesture) => {
    const gate = deferred<Response>()
    const ids: string[] = []
    vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
      if (init?.method === 'POST') {
        ids.push(JSON.parse(String(init.body)).request_id)
        return gate.promise
      }
      if (input === '/api/sessions') return json(200, { sessions: [] })
      return json(200, {
        ...detailA,
        requests: [
          { ...detailA.requests[0], request_id: ids[0], text: sessionA.first_message },
        ],
        events: [],
      })
    })
    const user = userEvent.setup()
    render(<Chat {...props} />)
    await screen.findByText('暂无会话')
    const box = screen.getByRole('textbox')
    await user.type(box, sessionA.first_message)
    const send = screen.getByRole('button', { name: '发送' })
    if (gesture === '双击') await user.dblClick(send)
    else {
      fireEvent.keyDown(box, { key: 'Enter' })
      if (gesture === '连续 Enter') fireEvent.keyDown(box, { key: 'Enter', repeat: true })
      else fireEvent.click(send)
    }
    expect(send).toHaveProperty('disabled', true)
    expect(ids).toHaveLength(1)
    expect(ids[0]).toBeTruthy()
    gate.resolve(
      json(202, {
        session: sessionA,
        request: { ...detailA.requests[0], request_id: ids[0], text: sessionA.first_message },
      }),
    )
    await screen.findByText('已提交')
    expect(screen.getAllByRole('listitem')).toHaveLength(1)
    expect(screen.getAllByRole('article')).toHaveLength(1)
    expect(ids).toHaveLength(1)
  },
)

test('详情包含提前收到的同序号事件但请求仍在提交时补查一次并确认', async () => {
  const gate = deferred<Response>()
  const request = detailA.requests[0]!
  const event = detailA.events[0]!
  let loads = 0
  vi.stubGlobal('fetch', async (input: string) => {
    if (input === '/api/session-activity') return json(200, { items: [] })
    if (input === '/api/sessions') return json(200, { sessions: [sessionA] })
    loads++
    if (loads === 1) return gate.promise
    return json(200, detailA)
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('正在加载会话历史…')
  rerender(
    <Chat
      {...props}
      chatEvents={[
        { nonce: 1, data: { type: 'chat_event', session_id: sessionA.id, ...event } },
      ]}
    />,
  )
  gate.resolve(
    json(200, {
      session: sessionA,
      requests: [{ ...request, state: 'submitting' }],
      events: [event],
    }),
  )
  expect(await screen.findByText('甲的中文回答')).toBeTruthy()
  expect(screen.getByText('已提交')).toBeTruthy()
  expect(screen.queryByText('正在提交')).toBeNull()
  expect(loads).toBe(2)
})

test('执行事件先确认尚未列入历史的本次提交，详情失败仍能看到完成且不误清下一条重试', async () => {
  const ids: string[] = []
  const post = deferred<Response>()
  let loads = 0
  vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
    if (init?.method === 'POST') {
      ids.push(JSON.parse(String(init.body)).request_id)
      if (ids.length === 1) return post.promise
      return json(503, { error: 'request_timeout', state: 'uncertain' })
    }
    if (input === '/api/session-activity') return json(200, { items: [] })
    if (input === '/api/sessions') return json(200, { sessions: [sessionA] })
    return ++loads === 1 ? json(200, detailA) : json(500, { error: 'internal_error' })
  })
  const user = userEvent.setup()
  const { rerender } = render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('甲的完整问题')
  const box = screen.getByRole('textbox')
  await user.type(box, '执行已确认')
  await user.click(screen.getByRole('button', { name: '发送' }))
  const event = {
    type: 'chat_event',
    session_id: sessionA.id,
    request_id: ids[0],
    seq: 5,
    event: { kind: 'terminal', status: 'succeeded' },
  }
  rerender(<Chat {...props} chatEvents={[{ nonce: 1, data: event }]} />)
  await screen.findByText(/无法加载会话历史/)
  post.resolve(json(503, { error: 'request_timeout', state: 'uncertain' }))
  await screen.findByRole('button', { name: '发送' })
  expect(screen.getAllByRole('article')[1]?.textContent).toContain('已完成')
  expect(screen.getByText('执行已确认')).toBeTruthy()
  expect(screen.getAllByText('已提交')).toHaveLength(2)
  expect(box).toHaveProperty('value', '')
  expect(screen.queryByText(/重试提交|提交结果不确定/)).toBeNull()
  await user.type(box, '下一条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await screen.findByRole('button', { name: '重试提交' })
  rerender(<Chat {...props} chatEvents={[{ nonce: 2, data: event }]} />)
  expect(screen.getByText(/复用请求 ID/).textContent).toContain(ids[1])
  expect(box).toHaveProperty('value', '下一条')
})

test('会话视图最小挂载文件面板：默认不请求，打开后按当前会话与连接代次加载，切换会话后跟随新目录', async () => {
  const user = userEvent.setup()
  function fileEnvelope(
    action: 'tree' | 'read',
    path: string,
    sessionId: string,
    body: Record<string, unknown>,
  ) {
    return {
      request_id: 'fil_chat_test',
      action,
      ok: true,
      binding: {
        account: 'alice',
        session_id: sessionId,
        environment_id: 'env_laptop_alice',
        instance_id: 'opencode-work',
        system_account: 'alice',
        connection_generation: 7,
        root: '/work/project',
      },
      path,
      complete: true,
      truncated: false,
      truncation_reason: null,
      content_kind: action === 'tree' ? 'tree' : 'text',
      nodes: [],
      content: null,
      size_bytes: null,
      digest: null,
      error: null,
      ...body,
    }
  }
  function treeNode(path: string) {
    return {
      path,
      parent_path: '',
      name: path,
      kind: 'file',
      depth: 1,
      size_bytes: 5,
      readable: true,
      truncated: false,
      error: null,
    }
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/session-activity') return json(200, { items: [], due_reminders: [{
      bot_id: 'bot_ops', name: '巡检助手', environment_id: 'env_laptop_alice',
      status: 'enabled', revision: 2, due_at: 1704067200,
    }] })
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, { ...detailA, is_delegation_child: false })
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, fileEnvelope('tree', '', 'clw_ses_a', { nodes: [treeNode('a.txt')] }))
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(200, fileEnvelope('tree', '', 'clw_ses_b', { nodes: [treeNode('b.txt')] }))
    }
    if (url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=a.txt') {
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', {
          content: 'A_FILE_CONTENT',
          size_bytes: 14,
          digest: 'c'.repeat(64),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const changeBot = vi.fn()
  render(<Chat {...props} botPanel={<div>Bot 选择面板</div>} onBotEntryChange={changeBot} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(fetchMock.mock.calls.every(([input]) => !String(input).includes('/files/'))).toBe(true)

  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  expect(await within(panel).findByRole('treeitem', { name: 'a.txt' })).toBeTruthy()
  expect(
    fetchMock.mock.calls.some(
      ([input]) => String(input) === '/api/sessions/clw_ses_a/files/tree?expected_generation=7',
    ),
  ).toBe(true)

  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('A_FILE_CONTENT')).toBeTruthy()

  const confirm = vi.fn(() => false)
  vi.stubGlobal('confirm', confirm)
  await user.click(within(panel).getByRole('button', { name: '编辑临时副本' }))
  await user.type(within(panel).getByRole('textbox'), '!')
  const beforeSwitch = fetchMock.mock.calls.length
  for (const name of ['文件', '差异', '调用树', '新会话', /巡检助手/, /会话乙的问题/]) {
    await user.click(screen.getByRole('button', { name }))
    expect(within(panel).getByRole('textbox')).toHaveProperty('value', 'A_FILE_CONTENT!')
  }
  expect(fetchMock).toHaveBeenCalledTimes(beforeSwitch)
  expect(changeBot).not.toHaveBeenCalled()
  expect(confirm).toHaveBeenCalledTimes(6)
  confirm.mockReturnValueOnce(true)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  const panelB = await screen.findByRole('complementary', { name: '文件面板' })
  expect(await within(panelB).findByRole('treeitem', { name: 'b.txt' })).toBeTruthy()
  expect(within(panelB).queryByText('A_FILE_CONTENT')).toBeNull()
  expect(within(panelB).queryByRole('textbox')).toBeNull()
  expect(
    fetchMock.mock.calls.some(
      ([input]) => String(input) === '/api/sessions/clw_ses_b/files/tree?expected_generation=7',
    ),
  ).toBe(true)

  await user.click(screen.getByRole('button', { name: '文件' }))
  expect(screen.queryByRole('complementary', { name: '文件面板' })).toBeNull()
  expect(confirm).toHaveBeenCalledTimes(7)
})

test('会话视图挂载 Git 差异面板：默认不请求，打开后按当前会话与连接代次加载，切换会话跟随并与文件面板互斥', async () => {
  const user = userEvent.setup()
  function gitBinding(sessionId: string) {
    return {
      account: 'alice',
      session_id: sessionId,
      environment_id: 'env_laptop_alice',
      instance_id: 'opencode-work',
      system_account: 'alice',
      connection_generation: 7,
      root: '/work/project',
    }
  }
  function gitStatusBody(sessionId: string, path: string) {
    return {
      request_id: 'git_chat_status',
      action: 'git_status',
      ok: true,
      binding: gitBinding(sessionId),
      path: '',
      complete: true,
      truncated: false,
      truncation_reason: null,
      content_kind: 'git_status',
      repo: {
        is_worktree: false,
        branch: 'main',
        head_oid: '1111111111111111111111111111111111111111',
        unborn: false,
        clean: false,
      },
      diff_scope: null,
      baseline: null,
      status_entries: [
        {
          path,
          orig_path: null,
          staged: 'unmodified',
          unstaged: 'modified',
          untracked: false,
          renamed: false,
          binary: false,
          submodule: false,
          invalid_utf8: false,
        },
      ],
      content: null,
      size_bytes: null,
      digest: null,
      binary: false,
      submodule: false,
      renamed: false,
      error: null,
    }
  }
  function gitDiffBody(sessionId: string, content: string) {
    return {
      request_id: 'git_chat_diff',
      action: 'git_diff',
      ok: true,
      binding: gitBinding(sessionId),
      path: '',
      complete: true,
      truncated: false,
      truncation_reason: null,
      content_kind: 'diff',
      repo: {
        is_worktree: false,
        branch: 'main',
        head_oid: '1111111111111111111111111111111111111111',
        unborn: false,
        clean: false,
      },
      diff_scope: 'unstaged',
      baseline: 'index_to_worktree',
      status_entries: [],
      content,
      size_bytes: content.length,
      digest: 'd'.repeat(64),
      binary: false,
      submodule: false,
      renamed: false,
      error: null,
    }
  }
  function fileTreeBody(sessionId: string) {
    return {
      request_id: 'fil_chat_tree',
      action: 'tree',
      ok: true,
      binding: gitBinding(sessionId),
      path: '',
      complete: true,
      truncated: false,
      truncation_reason: null,
      content_kind: 'tree',
      nodes: [],
      content: null,
      size_bytes: null,
      digest: null,
      error: null,
    }
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return json(200, gitStatusBody('clw_ses_a', 'a.txt'))
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return json(200, gitDiffBody('clw_ses_a', 'diff --git a/a.txt b/a.txt\n+A_DIFF\n'))
    }
    if (url === '/api/sessions/clw_ses_b/git/status?expected_generation=7') {
      return json(200, gitStatusBody('clw_ses_b', 'b.txt'))
    }
    if (url === '/api/sessions/clw_ses_b/git/diff?expected_generation=7&scope=unstaged') {
      return json(200, gitDiffBody('clw_ses_b', 'diff --git a/b.txt b/b.txt\n+B_DIFF\n'))
    }
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, fileTreeBody('clw_ses_a'))
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(200, fileTreeBody('clw_ses_b'))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(fetchMock.mock.calls.every(([input]) => !String(input).includes('/git/'))).toBe(true)
  expect(fetchMock.mock.calls.every(([input]) => !String(input).includes('/files/'))).toBe(true)

  await user.click(screen.getByRole('button', { name: '差异' }))
  const panel = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(panel).findByRole('button', { name: /a\.txt/ })).toBeTruthy()
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  expect(
    fetchMock.mock.calls.some(
      ([input]) =>
        String(input) === '/api/sessions/clw_ses_a/git/status?expected_generation=7',
    ),
  ).toBe(true)
  expect(
    fetchMock.mock.calls.some(
      ([input]) =>
        String(input) ===
        '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged',
    ),
  ).toBe(true)

  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  const panelB = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(panelB).findByRole('button', { name: /b\.txt/ })).toBeTruthy()
  expect(await within(panelB).findByText('+B_DIFF')).toBeTruthy()
  expect(within(panelB).queryByText(/A_DIFF/)).toBeNull()
  expect(
    fetchMock.mock.calls.some(
      ([input]) =>
        String(input) === '/api/sessions/clw_ses_b/git/status?expected_generation=7',
    ),
  ).toBe(true)

  await user.click(screen.getByRole('button', { name: '文件' }))
  expect(await screen.findByRole('complementary', { name: '文件面板' })).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: 'Git 差异面板' })).toBeNull()
  expect(await screen.findByText('工作区为空')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '差异' }))
  const reopened = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(reopened).findByRole('button', { name: /b\.txt/ })).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '文件面板' })).toBeNull()

  await user.click(screen.getByRole('button', { name: '差异' }))
  expect(screen.queryByRole('complementary', { name: 'Git 差异面板' })).toBeNull()
})

// --- #98 草稿引用：面板 → 草稿 → 提交体 ---

const DIGEST_A = 'a'.repeat(64)
const DIGEST_B = 'b'.repeat(64)
const DIGEST_C = 'c'.repeat(64)
const DIGEST_D = 'd'.repeat(64)

function refBinding(sessionId: string, generation = 7) {
  return {
    account: 'alice',
    session_id: sessionId,
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    system_account: 'alice',
    connection_generation: generation,
    root: '/work/project',
  }
}

function fileReference(path: string, digest: string, sessionId = 'clw_ses_a') {
  return {
    kind: 'file',
    path,
    digest,
    binding: refBinding(sessionId),
    diff_scope: null,
    baseline: null,
  }
}

function diffReference(path: string, digest: string, scope: 'unstaged' | 'staged' = 'unstaged') {
  return {
    kind: 'diff',
    path,
    digest,
    binding: refBinding('clw_ses_a'),
    diff_scope: scope,
    baseline: scope === 'staged' ? 'head_to_index' : 'index_to_worktree',
  }
}

function fileEnvelope(action: 'tree' | 'read', path: string, sessionId: string, generation: number, body: Record<string, unknown>) {
  return {
    request_id: 'fil_ref_test',
    action,
    ok: true,
    binding: refBinding(sessionId, generation),
    path,
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: action === 'tree' ? 'tree' : 'text',
    nodes: [],
    content: null,
    size_bytes: null,
    digest: null,
    error: null,
    ...body,
  }
}

function refTreeNode(path: string) {
  return {
    path,
    parent_path: '',
    name: path,
    kind: 'file',
    depth: 1,
    size_bytes: 5,
    readable: true,
    truncated: false,
    error: null,
  }
}

function gitStatusRefBody(sessionId: string, generation: number, entries: Array<{ path: string }>) {
  return {
    request_id: 'git_ref_status',
    action: 'git_status',
    ok: true,
    binding: refBinding(sessionId, generation),
    path: '',
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'git_status',
    repo: {
      is_worktree: false,
      branch: 'main',
      head_oid: '1111111111111111111111111111111111111111',
      unborn: false,
      clean: false,
    },
    diff_scope: null,
    baseline: null,
    status_entries: entries.map((entry) => ({
      path: entry.path,
      orig_path: null,
      staged: 'unmodified',
      unstaged: 'modified',
      untracked: false,
      renamed: false,
      binary: false,
      submodule: false,
      invalid_utf8: false,
    })),
    content: null,
    size_bytes: null,
    digest: null,
    binary: false,
    submodule: false,
    renamed: false,
    error: null,
  }
}

function gitDiffRefBody(
  sessionId: string,
  generation: number,
  scope: 'unstaged' | 'staged',
  path: string,
  content: string,
  digest: string | null,
) {
  return {
    request_id: 'git_ref_diff',
    action: 'git_diff',
    ok: true,
    binding: refBinding(sessionId, generation),
    path,
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'diff',
    repo: {
      is_worktree: false,
      branch: 'main',
      head_oid: '1111111111111111111111111111111111111111',
      unborn: false,
      clean: false,
    },
    diff_scope: scope,
    baseline: scope === 'staged' ? 'head_to_index' : 'index_to_worktree',
    status_entries: [],
    content,
    size_bytes: content.length,
    digest,
    binary: false,
    submodule: false,
    renamed: false,
    error: null,
  }
}

interface ReferencePanelScript {
  /** Extra read overrides per path, applied after the default complete response. */
  reads?: Record<string, Record<string, unknown>>
  diffs?: Record<string, Record<string, unknown>>
}

/**
 * Builds a fetch mock for the reference flows: session list/detail plus the
 * file tree (`a.txt`, `b.txt`), file reads (complete text, DIGEST_A / DIGEST_B)
 * and the whole-repository unstaged diff (DIGEST_D), all honouring the
 * `expected_generation` query so generation changes stay testable.
 */
function referenceFetchMock(
  onPost: (init: RequestInit, body: Record<string, unknown>) => Response | Promise<Response> | void,
  script: ReferencePanelScript = {},
  details: Record<string, unknown> = { clw_ses_a: detailA, clw_ses_b: detailB },
) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), 'https://localhost')
    const method = init?.method ?? 'GET'
    if (url.pathname === '/api/sessions' && method === 'GET') {
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url.pathname === '/api/sessions' && method === 'POST') {
      const body = JSON.parse(String(init?.body)) as Record<string, unknown>
      const response = onPost(init!, body)
      if (response) return response
      return json(202, { session: sessionA, request: {} })
    }
    if (url.pathname === '/api/sessions/clw_ses_a' || url.pathname === '/api/sessions/clw_ses_b') {
      return json(200, details[url.pathname.slice('/api/sessions/'.length)])
    }
    const generation = Number(url.searchParams.get('expected_generation'))
    const sessionId = url.pathname.split('/')[3] ?? ''
    if (url.pathname.endsWith('/files/tree')) {
      return json(
        200,
        fileEnvelope('tree', '', sessionId, generation, { nodes: [refTreeNode('a.txt'), refTreeNode('b.txt')] }),
      )
    }
    if (url.pathname.endsWith('/files/read')) {
      const path = url.searchParams.get('path') ?? ''
      const digest = path === 'b.txt' ? DIGEST_B : DIGEST_A
      return json(
        200,
        fileEnvelope('read', path, sessionId, generation, {
          content: `CONTENT_OF_${path}`,
          size_bytes: 12,
          digest,
          ...script.reads?.[path],
        }),
      )
    }
    if (url.pathname.endsWith('/git/status')) {
      return json(200, gitStatusRefBody(sessionId, generation, [{ path: 'a.txt' }]))
    }
    if (url.pathname.endsWith('/git/diff')) {
      const scope = url.searchParams.get('scope') === 'staged' ? 'staged' : 'unstaged'
      const path = url.searchParams.get('path') ?? ''
      return json(
        200,
        gitDiffRefBody(sessionId, generation, scope, path, 'diff --git a/a.txt b/a.txt\n+A_DIFF\n', DIGEST_D),
      )
    }
    throw new Error('unexpected request ' + url.toString())
  })
}

async function openSessionAWithFiles(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  return screen.findByRole('complementary', { name: '文件面板' })
}

/**
 * Session detail whose requests are uncertain ones that each persisted one of
 * `persisted` (IDs `req_a_uncertain_00001`…).
 */
function detailWithUncertainReferences(
  persisted: Array<ReturnType<typeof fileReference> | ReturnType<typeof diffReference>>,
) {
  return {
    ...detailA,
    requests: persisted.map((reference, index) => ({
      request_id: `req_a_uncertain_${String(index + 1).padStart(5, '0')}`,
      session_id: 'clw_ses_a',
      text: '带旧引用的原消息',
      state: 'uncertain',
      error: 'request_timeout',
      created_at: index + 1,
      updated_at: index + 2,
      references: [reference],
    })),
    events: [],
  }
}

/** Session detail whose only request is an uncertain one that persisted `persisted` references. */
function detailWithUncertainReference(persisted: ReturnType<typeof fileReference>) {
  return detailWithUncertainReferences([persisted])
}

/** The manual-retry control of the n-th uncertain request of `detailWithUncertainReferences`. */
function retryControl(index: number): HTMLElement {
  const requestId = `req_a_uncertain_${String(index).padStart(5, '0')}`
  return within(screen.getByRole('group', { name: `请求 ${requestId} 待核对操作` })).getByRole(
    'button',
    { name: '按原请求 ID 重试' },
  )
}

const SERVER_CONFLICT_REASON = '服务端核对未通过：内容、会话绑定或连接代次与引用不一致。'

/** Staleness detail of a reference whose digest came from a read the Server's refusals overtook (W-B1-R3). */
const OVERTAKEN_READ_REASON =
  '这次读取期间服务端拒绝了该项的引用，读取结果不能用于核对，请重新读取后再加入草稿引用。'

/** Nine distinct digests of one target, one per refused history request. */
const REFUSAL_DIGESTS = ['a', 'b', 'c', 'd', 'e', 'f', '1', '2', '3'].map((char) => char.repeat(64))

/** A digest of the same target that none of `REFUSAL_DIGESTS` is about. */
const DIGEST_UNREFUSED = '9'.repeat(64)

/**
 * `referenceFetchMock` whose a.txt reads answer with the given digests in
 * order (the last one repeats) and record every read, so a test can spell out
 * the panel's read sequence and assert that no read happened in between.
 */
function scriptedReferenceFetch(
  onPost: Parameters<typeof referenceFetchMock>[0],
  details: Parameters<typeof referenceFetchMock>[2],
  digests: string[],
) {
  const reads: string[] = []
  const base = referenceFetchMock(onPost, {}, details)
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      const digest = digests[Math.min(reads.length, digests.length - 1)]!
      reads.push(digest)
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: `CONTENT_${reads.length}`, digest }),
      )
    }
    return base(input, init)
  })
  return { fetchMock, reads }
}

function mockDialog() {
  const proto = HTMLDialogElement.prototype
  if (typeof proto.showModal === 'function') return
  proto.showModal = function () { this.open = true }
  proto.close = function () { this.open = false }
  onTestFinished(() => {
    Reflect.deleteProperty(proto, 'showModal')
    Reflect.deleteProperty(proto, 'close')
  })
}

test('explicit_excerpt_sent_once：取消不发送，重新确认只提交选中行原文一次，保留整文件核对', async () => {
  mockDialog()
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  vi.stubGlobal('fetch', referenceFetchMock((_init, body) => { posts.push(body) }, {
    reads: { 'a.txt': { content: 'before\n  选中\r\nafter' } },
  }))
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '请检查 ')
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText(/仅核对版本/)).toBeTruthy()
  for (const label of ['起始行', '结束行']) {
    fireEvent.change(within(panel).getByLabelText(label), { target: { value: '2' } })
  }
  const preview = within(panel).getByRole('button', { name: '预览片段消息' })
  await user.click(preview)
  await user.click(screen.getByRole('button', { name: '取消发送' }))
  expect(posts).toHaveLength(0)
  expect(textbox).toHaveProperty('value', '请检查 ')
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  await user.click(preview)
  const dialog = within(screen.getByRole('dialog', { name: '确认片段消息' }))
  expect(dialog.getByText(/laptop.*alice.*clw_ses_a/)).toBeTruthy()
  expect(dialog.getByText(/对话历史/)).toBeTruthy()
  const text = '请检查 \n\n{"device":"laptop","path":"a.txt","start_line":2,"end_line":2,"kind":"file","copy":false}\n  选中\r\n'
  expect(dialog.getByLabelText('完整消息').textContent).toBe(text)
  expect(posts).toHaveLength(0)
  await user.dblClick(dialog.getByRole('button', { name: '确认发送' }))
  expect(posts).toHaveLength(1)
  expect(posts[0]).toMatchObject({ session_id: 'clw_ses_a', text, references: [fileReference('a.txt', DIGEST_A)] })
  await waitFor(() => expect(textbox).toHaveProperty('value', ''))
})

test('完整文件与完整差异可加入已有会话草稿并发送到续聊提交体（kind/path/digest/七维 binding），重复加入不重复，可移除，切换会话各自保留引用', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const fetchMock = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)

  // No reference control exists before a complete preview is shown.
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_OF_a.txt')).toBeTruthy()
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  const list = screen.getByRole('list', { name: '草稿引用' })
  expect(within(list).getByText('文件 a.txt')).toBeTruthy()
  expect(within(list).getByText('随消息提交')).toBeTruthy()
  expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
  expect(within(panel).getByRole('button', { name: '已加入草稿' })).toHaveProperty('disabled', true)

  // Adding the exact same reference again is a no-op.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '已加入草稿' }))
  expect(within(list).getAllByRole('listitem')).toHaveLength(1)

  // A complete whole-repository diff joins the same draft.
  await user.click(screen.getByRole('button', { name: '差异' }))
  const diffPanel = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(diffPanel).findByText('+A_DIFF')).toBeTruthy()
  await user.click(within(diffPanel).getByRole('button', { name: '加入草稿引用' }))
  expect(within(list).getAllByRole('listitem')).toHaveLength(2)
  expect(within(list).getByText('差异 全部改动（未暂存）')).toBeTruthy()

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '带引用的续聊')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toMatchObject({
    session_id: 'clw_ses_a',
    connection_generation: 7,
    text: '带引用的续聊',
  })
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_A), diffReference('', DIGEST_D)])
  expect(posts[0]).not.toHaveProperty('environment_id')
  await waitFor(() => expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull())
  await waitFor(() => expect(textbox).toHaveProperty('value', ''))

  // Removing the only reference drops `references` from the payload entirely.
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panelAgain = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panelAgain).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panelAgain).findByRole('button', { name: '加入草稿引用' }))
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  expect(screen.getByText('已移除草稿引用。')).toBeTruthy()
  await user.type(textbox, '不带引用')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]).not.toHaveProperty('references')

  // Session drafts keep their own references across A → B → A (the open
  // file panel follows the active session).
  await user.click(await within(panelAgain).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panelAgain).findByRole('button', { name: '加入草稿引用' }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '甲的引用草稿')
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '')
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('文件 a.txt')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '甲的引用草稿')
  expect(posts).toHaveLength(2)
})

// Start before the triggering click or key so a delayed retry is on this
// clock too. Drive user-event and Testing Library's zero-delay timers first.
async function observeSendWindow(interact: () => Promise<void>) {
  vi.useFakeTimers()
  try {
    vi.setTimerTickMode('nextTimerAsync')
    await interact()
    vi.setTimerTickMode('manual')
    await act(async () => vi.advanceTimersByTimeAsync(300))
  } finally {
    vi.useRealTimers()
  }
}

test('刷新后内容截断或失去权限立即把草稿引用标失效并阻止发送（Enter 与按钮都不发送）；移除失效引用后恢复发送且不带引用', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  let readCount = 0
  const base = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      readCount += 1
      if (readCount === 2) {
        return json(
          200,
          fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
            content: 'TRUNCATED_PART',
            truncated: true,
            truncation_reason: 'max_bytes',
            digest: null,
          }),
        )
      }
      if (readCount >= 3) {
        return json(
          200,
          fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: 'FRESH_CONTENT', digest: DIGEST_B }),
        )
      }
    }
    if (url.includes('/files/read?') && url.includes('path=b.txt')) {
      return json(
        200,
        fileEnvelope('read', 'b.txt', 'clw_ses_a', 7, { ok: false, error: 'permission_denied', binding: null }),
      )
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)

  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  await user.click(within(panel).getByRole('treeitem', { name: 'b.txt' }))
  expect((await within(panel).findByRole('alert')).textContent).toContain('没有权限读取该项')
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '引用失效测试')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)

  await observeSendWindow(async () => {
    // Re-reading a.txt now returns a truncated body: the draft reference is stale at once.
    await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('TRUNCATED_PART')).toBeTruthy()
    const list = screen.getByRole('list', { name: '草稿引用' })
    const stale = within(list).getByText('已失效 · 内容已变化')
    expect(stale.closest('li')?.getAttribute('data-stale')).toBe('true')
    // The concrete reason is text inside the list item and linked to the badge,
    // so screen readers announce it instead of only the tooltip.
    const staleDetail = within(list).getByText('文件或差异内容已截断，不再是完整结果。')
    expect(stale.closest('[aria-describedby]')?.getAttribute('aria-describedby')).toBe(staleDetail.id)
    expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
    expect(screen.getByText('有引用已失效（内容、权限或连接代次已变化），请移除或刷新面板后更新引用再发送。')).toBeTruthy()
    // Enter in the composer (not on the focused tree item) must not send.
    await user.click(textbox)
    await user.keyboard('{Enter}')
  })
  expect(posts).toHaveLength(0)

  // A fresh, complete re-read with a different digest is offered as an update.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('FRESH_CONTENT')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText('已失效 · 内容已变化')).toBeNull()
  expect(screen.getByText('已更新草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_B)])
  await waitFor(() => expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull())

  // A reference can be removed outright; the next send then carries none.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  expect(screen.getByText('已移除草稿引用。')).toBeTruthy()
  await user.type(textbox, '不带引用')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]).not.toHaveProperty('references')
})

test('连接代次变化立即把草稿引用标失效（无需刷新面板），环境离线时不发送，A→B→A 不恢复其他会话引用', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const fetchMock = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  vi.stubGlobal('fetch', fetchMock)
  const { rerender } = render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '代次变化测试')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)

  await observeSendWindow(async () => {
    // The directory pushes a new generation: the reference is stale immediately,
    // even though the user has not touched the panel.
    rerender(<Chat {...props} environments={[{ ...environments[0]!, connection_generation: 8 }]} />)
    expect(await screen.findByText('已失效 · 代次已变化')).toBeTruthy()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
    expect(screen.getByText('有引用已失效（内容、权限或连接代次已变化），请移除或刷新面板后更新引用再发送。')).toBeTruthy()
    await user.keyboard('{Enter}')
  })
  expect(posts).toHaveLength(0)
  await waitFor(() =>
    expect(fetchMock.mock.calls.some(([input]) => String(input).includes('/files/tree?expected_generation=8'))).toBe(true),
  )

  // Offline blocks sending with the environment hint and keeps the reference visible.
  rerender(
    <Chat
      {...props}
      environments={[{ ...environments[0]!, connection_generation: 8, status: 'offline' }]}
    />,
  )
  expect(await screen.findByText('已失效 · 环境离线')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(textbox).toHaveProperty('value', '代次变化测试')

  // Session B never shows A's references; returning to A keeps A's (stale) reference.
  rerender(<Chat {...props} environments={[{ ...environments[0]!, connection_generation: 7 }]} />)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('文件 a.txt')).toBeTruthy()
  expect(screen.queryByText('已失效 · 代次已变化')).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(posts).toHaveLength(0)
})

test('引用变化不复用旧请求 ID：结果不确定后引用未变则复用同一请求 ID 并重放相同 references，增删引用后使用新请求 ID，恢复上次提交文本连同原引用一起恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const fetchMock = referenceFetchMock((_init, body) => {
    posts.push(body)
    if (posts.length === 1 || posts.length === 3 || posts.length === 5) {
      return json(409, { error: 'request_timeout', state: 'uncertain' })
    }
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })

  // Unchanged draft (text + references) reuses the request ID and the exact references.
  await user.type(textbox, '第一次')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  expect(screen.getByText(`草稿未变，重试将复用请求 ID ${String(posts[0]?.request_id)}。`)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '重试提交' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.request_id).toBe(posts[0]?.request_id)
  expect(posts[1]?.references).toEqual(posts[0]?.references)
  await waitFor(() => expect(textbox).toHaveProperty('value', ''))

  // Removing the reference is a draft change: the retry promise no longer matches.
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  await user.type(textbox, '第二次')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  const secondId = posts[2]?.request_id
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toBeTruthy()
  expect(screen.getByText(/当前草稿已修改，再次发送会使用新的请求 ID/)).toBeTruthy()

  // Restoring the previous submission brings back text and references together.
  await user.click(screen.getByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '第二次')
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('文件 a.txt')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试提交' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '重试提交' }))
  await waitFor(() => expect(posts).toHaveLength(4))
  expect(posts[3]?.request_id).toBe(secondId)
  expect(posts[3]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  await waitFor(() => expect(textbox).toHaveProperty('value', ''))

  // Adding a reference after an uncertain result also forces a new request ID.
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  await user.type(textbox, '第三次')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  const thirdId = posts[4]?.request_id
  await user.click(await within(panel).findByRole('treeitem', { name: 'b.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(6))
  expect(posts[5]?.request_id).not.toBe(thirdId)
  expect(posts[5]?.references).toEqual([fileReference('a.txt', DIGEST_A), fileReference('b.txt', DIGEST_B)])
  expect(posts[5]?.text).toBe('第三次')
})

test('按原请求 ID 重试使用服务端持久化的原 references，不混入当前草稿的新引用；历史显示每条消息的引用；无引用字段时不发送 references', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const persisted = fileReference('old.txt', 'e'.repeat(64))
  const detailWithUncertain = {
    ...detailA,
    requests: [
      {
        request_id: 'req_a_uncertain_00001',
        session_id: 'clw_ses_a',
        text: '带旧引用的原消息',
        state: 'uncertain',
        error: 'request_timeout',
        created_at: 1,
        updated_at: 2,
        references: [persisted],
      },
      {
        request_id: 'req_a_detail_0000001',
        session_id: 'clw_ses_a',
        text: '甲的完整问题',
        state: 'accepted',
        error: null,
        created_at: 1,
        updated_at: 1,
        references: [fileReference('older.txt', 'f'.repeat(64))],
      },
    ],
    events: [],
  }
  const fetchMock = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
    },
    {},
    { clw_ses_a: detailWithUncertain, clw_ses_b: detailB },
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('带旧引用的原消息')).toBeTruthy()
  expect(screen.getByText('引用：文件 older.txt')).toBeTruthy()
  expect(screen.getAllByText('引用：文件 old.txt').length).toBeGreaterThan(0)

  // The current draft carries a different reference than the persisted request.
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '当前草稿的新内容')

  await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toMatchObject({
    request_id: 'req_a_uncertain_00001',
    session_id: 'clw_ses_a',
    text: '带旧引用的原消息',
  })
  expect(posts[0]?.references).toEqual([persisted])
  // The composer draft (text + new reference) is untouched by the manual retry.
  expect(textbox).toHaveProperty('value', '当前草稿的新内容')
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('文件 a.txt')).toBeTruthy()
})

test('新会话与 Bot new_session 不提供引用入口：没有文件/差异面板，提交体不含 references', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const fetchMock = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await screen.findByRole('button', { name: /会话甲的问题/ })
  expect(screen.queryByRole('button', { name: '文件' })).toBeNull()
  expect(screen.queryByRole('button', { name: '差异' })).toBeNull()
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '新会话第一条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).not.toHaveProperty('references')
  expect(posts[0]).toMatchObject({ environment_id: 'env_laptop_alice', text: '新会话第一条' })
  expect(fetchMock.mock.calls.every(([input]) => !String(input).includes('/files/') && !String(input).includes('/git/'))).toBe(true)
})

test('Bot new_session 首条消息不提供引用入口且提交体不含 references', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const fetchMock = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(
    <Chat
      {...props}
      botEntry={{ mode: 'ready', selection: { botId: 'bot_1', choice: 'new_session' } }}
      botPanel={<div>Bot 选择面板</div>}
    />,
  )
  await screen.findByRole('button', { name: /会话甲的问题/ })
  expect(screen.queryByRole('button', { name: '文件' })).toBeNull()
  expect(screen.queryByRole('button', { name: '差异' })).toBeNull()
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  await user.type(screen.getByRole('textbox', { name: '消息' }), 'Bot 第一条')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]).toMatchObject({
    bot_id: 'bot_1',
    choice: 'new_session',
    text: 'Bot 第一条',
  })
  expect(posts[0]).not.toHaveProperty('references')
  expect(posts[0]).not.toHaveProperty('session_id')
  expect(
    fetchMock.mock.calls.every(
      ([input]) => !String(input).includes('/files/') && !String(input).includes('/git/'),
    ),
  ).toBe(true)
})

test('原请求引用绑定旧连接代次时禁止按原请求 ID 重试并提示使用新请求 ID，不自动发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const persisted = fileReference('old.txt', 'e'.repeat(64))
  const detailWithUncertain = {
    ...detailA,
    requests: [
      {
        request_id: 'req_a_uncertain_00001',
        session_id: 'clw_ses_a',
        text: '旧代次引用消息',
        state: 'uncertain',
        error: 'request_timeout',
        created_at: 1,
        updated_at: 2,
        references: [persisted],
      },
    ],
    events: [],
  }
  const fetchMock = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
    },
    {},
    { clw_ses_a: detailWithUncertain, clw_ses_b: detailB },
  )
  vi.stubGlobal('fetch', fetchMock)
  render(
    <Chat
      {...props}
      environments={[{ ...environments[0]!, connection_generation: 8 }]}
    />,
  )
  await observeSendWindow(async () => {
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findByText('旧代次引用消息')).toBeTruthy()
    const retryButton = screen.getByRole('button', { name: '按原请求 ID 重试' })
    expect(retryButton).toHaveProperty('disabled', true)
    expect(screen.getByText(/该请求的引用绑定旧连接代次/)).toBeTruthy()
    expect(screen.getByText(/会使用新的请求 ID/)).toBeTruthy()
    await user.click(retryButton)
  })
  expect(posts).toHaveLength(0)
})

test.each([
  { code: 'forbidden', status: 403, state: 'failed', message: '当前登录或 Token 没有提交此请求所需的权限', stale: false },
  { code: 'invalid_request', status: 400, state: 'failed', message: '请求内容无效，或引用不完整', stale: true },
  { code: 'generation_mismatch', status: 409, state: 'failed', message: '运行环境连接已变化，旧选择已作废', stale: true },
  { code: 'environment_unavailable', status: 503, state: 'failed', message: '运行环境当前不可用。', stale: false },
  { code: 'git_config_forbidden', status: 409, state: 'failed', message: '仓库 Git 配置包含受限制的选项', stale: false },
  { code: 'concurrency_limit_exceeded', status: 429, state: 'failed', message: '同时处理的请求过多，本次未提交。', stale: false },
  { code: 'query_failed', status: 502, state: 'failed', message: '服务端查询或核对引用失败。', stale: false },
  { code: 'tool_unavailable', status: 409, state: 'failed', message: 'Agent 工具暂时不可用。 当前运行环境的 Daemon 不支持引用文件或差异，请移除引用后再发送。', stale: false },
  { code: 'request_conflict', status: 409, state: 'failed', message: '请求标识与已有内容不一致。 请刷新文件或差异面板核对后，更新或移除已失效的引用。', stale: true },
  { code: 'timeout', status: 504, state: null, message: '核对引用或提交超时', stale: false },
])(
  '错误码 $code：按码映射文案、保留草稿与引用、不自动发送（stale=$stale）',
  async ({ code, status, state, message, stale }) => {
    const user = userEvent.setup()
    const posts: Record<string, unknown>[] = []
    const fetchMock = referenceFetchMock((_init, body) => {
      posts.push(body)
      return json(status, state ? { error: code, state } : { error: code })
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    const panel = await openSessionAWithFiles(user)
    await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
    await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.type(textbox, '错误码测试')
    await observeSendWindow(async () => {
      await user.click(screen.getByRole('button', { name: '发送' }))
      const alert = await screen.findByRole('alert')
      expect(alert.textContent).toContain(message)
      expect(textbox).toHaveProperty('value', '错误码测试')
      expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('文件 a.txt')).toBeTruthy()
      if (stale) {
        // A definitive verdict against the reference marks it stale and blocks
        // the next send until it is updated or removed.
        expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
        expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
        await user.keyboard('{Enter}')
      } else {
        // Permission / capability / query failures say nothing about the
        // content: the reference stays as is and the user decides what to do.
        expect(screen.queryByText(/已失效/)).toBeNull()
      }
    })
    expect(posts).toHaveLength(1)
    expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  },
)

test.each([
  { code: 'forbidden', status: 403, reason: '当前登录或 Token 没有提交此请求所需的权限。' },
  { code: 'invalid_request', status: 400, reason: '请求内容无效。' },
])(
  '无引用提交遇到 $code：文案不提及引用，历史里无引用字段的失败请求同样用通用文案，保留草稿且不自动发送',
  async ({ code, status, reason }) => {
    const user = userEvent.setup()
    const posts: Record<string, unknown>[] = []
    const detailWithFailed = {
      ...detailA,
      // Newest last: `requests[0]` is the session's first message, which must
      // stay accepted for the composer to allow sending.
      requests: [
        ...detailA.requests,
        {
          request_id: 'req_a_failed_norefs',
          session_id: 'clw_ses_a',
          text: '无引用的失败消息',
          state: 'failed',
          error: code,
          created_at: 2,
          updated_at: 2,
          references: null,
        },
      ],
    }
    const fetchMock = referenceFetchMock(
      (_init, body) => {
        posts.push(body)
        return json(status, { error: code, state: 'failed' })
      },
      {},
      { clw_ses_a: detailWithFailed, clw_ses_b: detailB },
    )
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findByText('甲的完整问题')).toBeTruthy()
    // History: the failed request without references gets the plain wording.
    expect(screen.getByText(`消息未提交：${reason}`)).toBeTruthy()

    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.type(textbox, '无引用的错误码测试')
    await observeSendWindow(async () => {
      await user.click(screen.getByRole('button', { name: '发送' }))
      const alert = await screen.findByRole('alert')
      expect(alert.textContent).toBe(`上一次提交：${reason} 消息未提交，请保留输入后重试。`)
      expect(alert.textContent).not.toContain('引用')
      expect(textbox).toHaveProperty('value', '无引用的错误码测试')
      expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
    })
    expect(posts).toHaveLength(1)
    expect(posts[0]).not.toHaveProperty('references')
  },
)

test('历史中带引用的失败请求仍用引用相关文案', async () => {
  const user = userEvent.setup()
  const detailWithFailed = {
    ...detailA,
    requests: [
      ...detailA.requests,
      {
        request_id: 'req_a_failed_refs',
        session_id: 'clw_ses_a',
        text: '带引用的失败消息',
        state: 'failed',
        error: 'invalid_request',
        created_at: 2,
        updated_at: 2,
        references: [fileReference('a.txt', DIGEST_A)],
      },
    ],
  }
  const fetchMock = referenceFetchMock(() => {}, {}, { clw_ses_a: detailWithFailed, clw_ses_b: detailB })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(
    await screen.findByText('消息未提交：请求内容无效，或引用不完整（可能已截断、为二进制、不是常规文件或无读取权限）。'),
  ).toBeTruthy()
})

test('手动重试旧请求的 Server 判定只覆盖摘要一致的引用：摘要未更新的草稿引用标失效，更新摘要后不再被旧请求的 request_conflict 误标失效', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const persisted = fileReference('a.txt', DIGEST_A)
  const detailWithUncertain = {
    ...detailA,
    requests: [
      {
        request_id: 'req_a_uncertain_00001',
        session_id: 'clw_ses_a',
        text: '带旧引用的原消息',
        state: 'uncertain',
        error: 'request_timeout',
        created_at: 1,
        updated_at: 2,
        references: [persisted],
      },
    ],
    events: [],
  }
  let aReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {},
    { clw_ses_a: detailWithUncertain, clw_ses_b: detailB },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      if (aReads >= 2) {
        return json(
          200,
          fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: 'CHANGED', digest: DIGEST_B }),
        )
      }
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('带旧引用的原消息')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  // The draft carries the digest the old request persisted (DIGEST_A).
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '当前草稿')

  // Retrying the old request replays DIGEST_A. The Server verdict covers the
  // draft reference that still carries DIGEST_A: fail-closed, stale at once.
  await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([persisted])
  expect(await screen.findByText(/请求标识与已有内容不一致/)).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)

  // The panel re-reads a changed file and the draft reference is updated to DIGEST_B.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CHANGED')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
  expect(screen.getByText('已更新草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.queryByText(/已失效/)).toBeNull()

  // Retrying the old request again replays DIGEST_A once more; that verdict
  // must not touch the draft reference that now carries DIGEST_B.
  await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([persisted])
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false))
  const list = screen.getByRole('list', { name: '草稿引用' })
  expect(within(list).getByText('文件 a.txt')).toBeTruthy()
  expect(within(list).getByText('随消息提交')).toBeTruthy()
  expect(within(list).queryByText(/已失效/)).toBeNull()
  expect(textbox).toHaveProperty('value', '当前草稿')
})

test('面板把草稿引用判失效后，手动重试旧请求（旧摘要）得到的 request_conflict 不覆盖面板判定、不解除当前草稿的失效；更新为面板最新摘要后恢复发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const persisted = fileReference('a.txt', DIGEST_A)
  const detailWithUncertain = {
    ...detailA,
    requests: [
      {
        request_id: 'req_a_uncertain_00001',
        session_id: 'clw_ses_a',
        text: '带旧引用的原消息',
        state: 'uncertain',
        error: 'request_timeout',
        created_at: 1,
        updated_at: 2,
        references: [persisted],
      },
    ],
    events: [],
  }
  let aReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {},
    { clw_ses_a: detailWithUncertain, clw_ses_b: detailB },
  )
  // a.txt reads: D1 (added to the draft), D2 (draft updated), D3 (panel only).
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      const digest = aReads === 1 ? DIGEST_A : aReads === 2 ? DIGEST_B : DIGEST_C
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: `CONTENT_${aReads}`, digest }),
      )
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('带旧引用的原消息')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '当前草稿')

  await observeSendWindow(async () => {
    // The draft still carries D1, so the retried request's verdict covers it.
    await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
    await waitFor(() => expect(posts).toHaveLength(1))
    expect(posts[0]?.references).toEqual([persisted])
    expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeTruthy()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)

    // The panel re-reads D2 and the draft is updated to it: fresh again.
    await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
    await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
    expect(screen.queryByText(/已失效/)).toBeNull()

    // The panel re-reads D3: the draft's D2 is stale by the panel verdict.
    await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
    expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)

    // Retrying the old request replays D1 once more. That verdict is about D1,
    // which the draft no longer carries: it must not replace the panel's D3
    // verdict, which is what keeps the draft's D2 stale and send blocked.
    await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
    await waitFor(() => expect(posts).toHaveLength(2))
    expect(posts[1]?.references).toEqual([persisted])
    // The retry control is re-enabled only after the verdict was processed.
    await waitFor(() =>
      expect(screen.getByRole('button', { name: '按原请求 ID 重试' })).toHaveProperty('disabled', false),
    )
    expect(screen.getByText(/请求标识与已有内容不一致/)).toBeTruthy()
    expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
    expect(screen.queryByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeNull()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
    // Enter in the composer (not on the focused retry control) must not send.
    await user.click(textbox)
    await user.keyboard('{Enter}')
  })
  expect(posts).toHaveLength(2)
  expect(textbox).toHaveProperty('value', '当前草稿')

  // Updating the draft to the panel's current digest restores sending.
  await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false))
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(3))
  expect(posts[2]?.references).toEqual([fileReference('a.txt', DIGEST_C)])
  expect(posts[2]?.request_id).not.toBe('req_a_uncertain_00001')
})

test('面板读回旧摘要后重试旧请求被 Server 拒绝：不重新读取就「更新草稿引用」放回旧摘要仍失效、禁用发送且 Enter 不发请求；重新读取并更新为有效摘要后恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const persisted = fileReference('a.txt', DIGEST_A)
  // a.txt reads: D1 (added to the draft), D2 (draft updated), D1 again (the
  // file reverted, so the draft's D2 is stale), then D3 for the recovery.
  const { fetchMock, reads } = scriptedReferenceFetch(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    { clw_ses_a: detailWithUncertainReference(persisted), clw_ses_b: detailB },
    [DIGEST_A, DIGEST_B, DIGEST_A, DIGEST_C],
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('带旧引用的原消息')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '当前草稿')

  // D2 replaces D1 in the draft: fresh.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()

  // The file reverts: the panel reads D1 again, which makes the draft's D2 stale.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(await screen.findByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)

  // Retrying the old request replays D1 and the Server refuses it.
  await user.click(screen.getByRole('button', { name: '按原请求 ID 重试' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([persisted])
  await waitFor(() =>
    expect(screen.getByRole('button', { name: '按原请求 ID 重试' })).toHaveProperty('disabled', false),
  )
  expect(await screen.findByText(/请求标识与已有内容不一致/)).toBeTruthy()
  // The draft's D2 is still stale by the panel verdict, not by the Server's.
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(screen.queryByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeNull()

  // Without a new read the panel still shows D1. Putting it back into the
  // draft must stay stale: the Server refused exactly this reference, and the
  // panel's D1 verdict was obtained before that refusal.
  await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.getByText('已更新草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(reads).toEqual([DIGEST_A, DIGEST_B, DIGEST_A])
  // Enter in the composer must not send the refused reference. The send path
  // records the POST before its first await, so the count is final now.
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(1)
  expect(textbox).toHaveProperty('value', '当前草稿')

  // A new panel read (D3) is the re-verification: updating to it restores sending.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_4')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false))
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([fileReference('a.txt', DIGEST_C)])
  expect(posts[1]?.request_id).not.toBe('req_a_uncertain_00001')
})

test('普通提交迟到的 request_conflict：发送期间草稿换成新摘要且面板读回旧摘要后，不重新读取就把旧摘要放回草稿仍失效、Enter 不发请求；重新读取到同一摘要后恢复发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const firstResponse = deferred<Response>()
  // a.txt reads: D1 (added), D2 (draft updated while the POST is pending),
  // D1 (the file reverted, so D2 is stale), D1 again (the re-verification).
  const { fetchMock, reads } = scriptedReferenceFetch(
    (_init, body) => {
      posts.push(body)
      return posts.length === 1 ? firstResponse.promise : json(202, { session: sessionA, request: {} })
    },
    { clw_ses_a: detailA, clw_ses_b: detailB },
    [DIGEST_A, DIGEST_B, DIGEST_A, DIGEST_A],
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '带引用的新消息')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_A)])

  // While the POST is pending the draft moves on to D2, then the file reverts
  // and the panel reads D1: D2 is stale by the panel verdict.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(await screen.findByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()

  // The late refusal of D1 neither replaces that panel verdict ...
  await act(async () => {
    firstResponse.resolve(json(409, { error: 'request_conflict', state: 'failed' }))
  })
  expect(await screen.findByText(/请求标识与已有内容不一致/)).toBeTruthy()
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(screen.queryByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeNull()

  // ... nor lets D1 back into the draft without a new read: the panel's D1
  // verdict was obtained before the refusal.
  await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.getByText('已更新草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  expect(reads).toEqual([DIGEST_A, DIGEST_B, DIGEST_A])
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(1)
  expect(textbox).toHaveProperty('value', '带引用的新消息')

  // Reading the file again is the re-verification even when the digest is
  // unchanged: the draft's D1 is sendable again, under a new request ID. (The
  // failed submission's own hint also mentions 已失效, so look at the list.)
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_4')).toBeTruthy()
  const draftList = within(screen.getByRole('list', { name: '草稿引用' }))
  await waitFor(() => expect(draftList.queryByText(/已失效/)).toBeNull())
  expect(draftList.getByText('随消息提交')).toBeTruthy()
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false))
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(posts[1]?.request_id).not.toBe(posts[0]?.request_id)
})

test('引用观察表有上限：相同判定不新建对象，判定变化刷新新鲜度，超出上限时淘汰最久未观察的目标', () => {
  function usable(path: string, digest = DIGEST_A): ReferenceObservation {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file',
      path,
      diffScope: null,
      status: 'usable',
      digest,
    }
  }
  let table: Record<string, ReferenceObservation> = {}
  table = applyReferenceObservation(table, usable('a.txt'))
  expect(applyReferenceObservation(table, usable('a.txt'))).toBe(table)

  // Fill the table: a.txt plus 63 newer targets.
  for (let index = 1; index < MAX_REFERENCE_OBSERVATIONS; index += 1) {
    table = applyReferenceObservation(table, usable(`f${index}.txt`))
  }
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)

  // A changed verdict for a.txt moves it to the front of the eviction order,
  // so the next overflow drops the oldest target (f1) instead of it.
  table = applyReferenceObservation(table, usable('a.txt', DIGEST_B))
  table = applyReferenceObservation(table, usable('overflow.txt'))
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  const paths = Object.values(table).map((observation) => observation.path)
  expect(paths).toContain('a.txt')
  expect(paths).toContain('overflow.txt')
  expect(paths).not.toContain('f1.txt')

  // Without that refresh the oldest target is the one evicted.
  table = applyReferenceObservation(table, usable('another.txt'))
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(Object.values(table).map((observation) => observation.path)).not.toContain('f2.txt')

  // A digest-bearing Server verdict replaces the panel verdict in place (no
  // growth) and stays distinguishable from a digest-less panel verdict.
  table = applyReferenceObservation(table, {
    sessionId: 'clw_ses_a',
    kind: 'file',
    path: 'another.txt',
    diffScope: null,
    status: 'unusable',
    reason: 'request_conflict',
    digest: DIGEST_A,
  })
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(table[Object.keys(table).at(-1)!]).toMatchObject({
    path: 'another.txt',
    status: 'unusable',
    reason: 'request_conflict',
    digest: DIGEST_A,
  })
})

test('引用观察表淘汰跳过草稿仍在引用的目标：超限时淘汰最久未观察的其他目标，解除引用后才可被淘汰', () => {
  function target(sessionId: string, path: string): string {
    return JSON.stringify([sessionId, 'file', path, ''])
  }
  function unusable(path: string): Extract<ReferenceObservation, { status: 'unusable' }> {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file',
      path,
      diffScope: null,
      status: 'unusable',
      reason: 'permission_denied',
    }
  }
  const protectedTargets = new Set([target('clw_ses_a', 'a.txt')])
  let table: Record<string, ReferenceObservation> = {}
  table = applyReferenceObservation(table, unusable('a.txt'), protectedTargets)
  for (let index = 1; index < MAX_REFERENCE_OBSERVATIONS; index += 1) {
    table = applyReferenceObservation(table, unusable(`f${index}.txt`), protectedTargets)
  }
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(applyReferenceObservation(table, unusable('a.txt'), protectedTargets)).toBe(table)

  // a.txt is the oldest entry; the draft still references it, so the overflow
  // drops the oldest unprotected target instead.
  table = applyReferenceObservation(table, unusable('f64.txt'), protectedTargets)
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  let paths = Object.values(table).map((observation) => observation.path)
  expect(paths).toContain('a.txt')
  expect(paths).toContain('f64.txt')
  expect(paths).not.toContain('f1.txt')
  // A newer verdict for the protected target still replaces it in place.
  table = applyReferenceObservation(
    table,
    { ...unusable('a.txt'), reason: 'file_not_found' },
    protectedTargets,
  )
  expect(table[target('clw_ses_a', 'a.txt')]).toMatchObject({ reason: 'file_not_found' })
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)

  // Protection is checked against the current drafts at eviction time and by
  // exact key: once no draft references the target it is evicted like any
  // other, and another session's draft does not protect it.
  table = {}
  table = applyReferenceObservation(table, unusable('a.txt'), protectedTargets)
  for (let index = 1; index < MAX_REFERENCE_OBSERVATIONS; index += 1) {
    table = applyReferenceObservation(table, unusable(`f${index}.txt`), protectedTargets)
  }
  table = applyReferenceObservation(
    table,
    unusable('f64.txt'),
    new Set([target('clw_ses_b', 'a.txt')]),
  )
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  paths = Object.values(table).map((observation) => observation.path)
  expect(paths).not.toContain('a.txt')
  expect(paths).toContain('f64.txt')

  // Once nothing else is evictable, a protected table may exceed the cap
  // rather than drop a verdict a draft depends on.
  table = {}
  for (let index = 1; index <= MAX_REFERENCE_OBSERVATIONS; index += 1) {
    table = applyReferenceObservation(table, unusable(`f${index}.txt`))
  }
  const allProtected = new Set([...Object.keys(table), target('clw_ses_a', 'f65.txt')])
  const grown = applyReferenceObservation(table, unusable('f65.txt'), allProtected)
  expect(Object.keys(grown)).toHaveLength(MAX_REFERENCE_OBSERVATIONS + 1)
  expect(Object.keys(grown)).toContain(target('clw_ses_a', 'f65.txt'))
})

test('Server 拒绝按引用完整身份单独记录：同一身份不重复且取最新原因，不同身份累计且每目标有上限，超限淘汰跳过草稿仍在引用的目标，面板新判定只清除该目标的拒绝', () => {
  function target(path: string): string {
    return JSON.stringify(['clw_ses_a', 'file', path, ''])
  }
  function rejection(path: string, identity: string, reason = 'request_conflict', readToken = 0) {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file' as const,
      path,
      diffScope: null,
      identity,
      reason,
      readToken,
    }
  }
  let rejections: Record<string, ReferenceRejections> = {}
  rejections = applyReferenceRejection(rejections, rejection('a.txt', 'D1'))
  expect(rejections[target('a.txt')]?.rejected).toEqual([
    { identity: 'D1', reason: 'request_conflict', readToken: 0 },
  ])

  // The same identity is recorded once: its entry moves to the newest
  // position with the Server's latest code, and an identical record returns
  // the same object.
  rejections = applyReferenceRejection(rejections, rejection('a.txt', 'D2', 'invalid_request'))
  rejections = applyReferenceRejection(rejections, rejection('a.txt', 'D1', 'invalid_request'))
  expect(rejections[target('a.txt')]?.rejected).toEqual([
    { identity: 'D2', reason: 'invalid_request', readToken: 0 },
    { identity: 'D1', reason: 'invalid_request', readToken: 0 },
  ])
  expect(applyReferenceRejection(rejections, rejection('a.txt', 'D1', 'invalid_request'))).toBe(rejections)

  // Distinct identities accumulate; past the per-target bound the oldest go
  // (D2, which stayed at the front while D1 was re-recorded).
  for (let index = 3; index <= MAX_REFERENCE_REJECTIONS_PER_TARGET + 1; index += 1) {
    rejections = applyReferenceRejection(rejections, rejection('a.txt', `D${index}`))
  }
  const rejected = rejections[target('a.txt')]!.rejected
  expect(rejected).toHaveLength(MAX_REFERENCE_REJECTIONS_PER_TARGET)
  expect(rejected.map((item) => item.identity)).not.toContain('D2')
  expect(rejected.map((item) => item.identity)).toContain('D1')
  expect(rejected.at(-1)?.identity).toBe(`D${MAX_REFERENCE_REJECTIONS_PER_TARGET + 1}`)

  // Targets follow the same bound as the verdict table: least recently
  // updated first, never one a draft still references.
  for (let index = 1; index < MAX_REFERENCE_OBSERVATIONS; index += 1) {
    rejections = applyReferenceRejection(rejections, rejection(`f${index}.txt`, 'X'))
  }
  expect(Object.keys(rejections)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  const protectedTargets = new Set([target('a.txt')])
  rejections = applyReferenceRejection(rejections, rejection('f64.txt', 'X'), protectedTargets)
  expect(Object.keys(rejections)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(Object.keys(rejections)).toContain(target('a.txt'))
  expect(Object.keys(rejections)).not.toContain(target('f1.txt'))
  // An unprotected target is evicted in its turn (protection is evaluated at
  // eviction time), and all-protected tables may exceed the cap rather than
  // drop a refusal a draft depends on.
  rejections = applyReferenceRejection(rejections, rejection('f65.txt', 'X'))
  expect(Object.keys(rejections)).not.toContain(target('a.txt'))
  expect(Object.keys(rejections)).toContain(target('f2.txt'))
  const allProtected = new Set([...Object.keys(rejections), target('f66.txt')])
  const grown = applyReferenceRejection(rejections, rejection('f66.txt', 'X'), allProtected)
  expect(Object.keys(grown)).toHaveLength(MAX_REFERENCE_OBSERVATIONS + 1)
  expect(Object.keys(grown)).toContain(target('f66.txt'))

  // A new panel verdict for one target clears only that target's refusals;
  // clearing a target without refusals returns the same object.
  expect(clearReferenceRejections(grown, target('missing.txt'), 1)).toBe(grown)
  expect(clearReferenceRejections(grown, target('a.txt'), 1)).toBe(grown)
  rejections = clearReferenceRejections(grown, target('f66.txt'), 1)
  expect(rejections[target('f66.txt')]).toBeUndefined()
  expect(rejections[target('f65.txt')]).toBeDefined()
  expect(Object.keys(rejections)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
})

test('Server 拒绝的内层上限跳过草稿与面板预览仍在使用的身份：超限先淘汰无依赖的最旧身份，全部受保护时允许超过上限；面板判定只清除本次读取开始前的拒绝，读取期间新增的保留', () => {
  function target(path: string): string {
    return JSON.stringify(['clw_ses_a', 'file', path, ''])
  }
  function rejection(path: string, identity: string, readToken: number) {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file' as const,
      path,
      diffScope: null,
      identity,
      reason: 'request_conflict',
      readToken,
    }
  }
  function identities(table: Record<string, ReferenceRejections>, path: string): string[] {
    return (table[target(path)]?.rejected ?? []).map((item) => item.identity)
  }
  const range = (from: number, to: number) =>
    Array.from({ length: to - from + 1 }, (_, index) => `D${from + index}`)

  // The draft carries D1, the oldest refusal. Nine refusals overflow the
  // per-target bound: the oldest unprotected identity (D2) goes, not D1.
  const draftIdentities = new Set(['D1'])
  const none = new Set<string>()
  let rejections: Record<string, ReferenceRejections> = {}
  rejections = applyReferenceRejection(
    rejections,
    rejection('a.txt', 'D1', 0),
    none,
    draftIdentities,
  )
  for (const identity of range(2, MAX_REFERENCE_REJECTIONS_PER_TARGET + 1)) {
    rejections = applyReferenceRejection(
      rejections,
      rejection('a.txt', identity, 0),
      none,
      draftIdentities,
    )
  }
  expect(identities(rejections, 'a.txt')).toEqual([
    'D1',
    ...range(3, MAX_REFERENCE_REJECTIONS_PER_TARGET + 1),
  ])

  // Protection is evaluated at eviction time by exact identity: once the
  // draft lets go of D1 it is evicted in its turn like any other.
  rejections = applyReferenceRejection(rejections, rejection('a.txt', 'D10', 0))
  expect(identities(rejections, 'a.txt')).toEqual(range(3, 10))

  // The identity a panel currently offers to add is protected alike: D3 is
  // the oldest, yet D4 goes when D11 is refused (a protected identity the
  // table does not hold protects nothing).
  rejections = applyReferenceRejection(
    rejections,
    rejection('a.txt', 'D11', 0),
    none,
    new Set(['D3', 'missing']),
  )
  expect(identities(rejections, 'a.txt')).toEqual(['D3', ...range(5, 11)])

  // With every identity protected the list may exceed the bound rather than
  // drop a refusal something depends on; the refusal just recorded is kept
  // even though nothing protects it yet.
  const allProtected = new Set(identities(rejections, 'a.txt'))
  const grown = applyReferenceRejection(
    rejections,
    rejection('a.txt', 'D12', 0),
    none,
    allProtected,
  )
  expect(identities(grown, 'a.txt')).toEqual(['D3', ...range(5, 11), 'D12'])
  expect(grown[target('a.txt')]?.rejected).toHaveLength(MAX_REFERENCE_REJECTIONS_PER_TARGET + 1)

  // Read tokens order a panel verdict against refusals. Refusals before
  // read 1 (token 1); D2 / Y are refused while read 1 is in flight.
  let table: Record<string, ReferenceRejections> = {}
  table = applyReferenceRejection(table, rejection('a.txt', 'D1', 0))
  table = applyReferenceRejection(table, rejection('b.txt', 'X', 0))
  table = applyReferenceRejection(table, rejection('a.txt', 'D2', 1))
  table = applyReferenceRejection(table, rejection('b.txt', 'Y', 1))
  // The verdict of read 1 for a.txt clears D1 only; b.txt is untouched.
  table = clearReferenceRejections(table, target('a.txt'), 1)
  expect(identities(table, 'a.txt')).toEqual(['D2'])
  expect(identities(table, 'b.txt')).toEqual(['X', 'Y'])
  // A read (token 2) that started after every refusal of b.txt clears them
  // all, and the target's entry goes with them.
  table = clearReferenceRejections(table, target('b.txt'), 2)
  expect(table[target('b.txt')]).toBeUndefined()
  expect(identities(table, 'a.txt')).toEqual(['D2'])
  // A verdict for a read that started before every remaining refusal clears
  // nothing and returns the same object, as does an unknown target.
  expect(clearReferenceRejections(table, target('a.txt'), 0)).toBe(table)
  expect(clearReferenceRejections(table, target('missing.txt'), 9)).toBe(table)

  // Re-recording the same identity with the same code at the same token is
  // the same record; at a later token it renews the refusal, so the verdict
  // of a read that started before that renewal no longer clears it.
  expect(applyReferenceRejection(table, rejection('a.txt', 'D2', 1))).toBe(table)
  const renewed = applyReferenceRejection(table, rejection('a.txt', 'D2', 3))
  expect(renewed).not.toBe(table)
  expect(renewed[target('a.txt')]?.rejected).toEqual([
    { identity: 'D2', reason: 'request_conflict', readToken: 3 },
  ])
  expect(clearReferenceRejections(renewed, target('a.txt'), 3)).toBe(renewed)
  expect(identities(clearReferenceRejections(renewed, target('a.txt'), 4), 'a.txt')).toEqual([])
})

test('在途读取关联淘汰（纯函数）：读取发起后到达、且被内层 8 条或外层 64 目标容量淘汰的拒绝使该目标的在途读取失去核对资格；读取前到达的被淘汰拒绝、未淘汰的写入与其他目标的在途读取不受影响', () => {
  function target(path: string): string {
    return JSON.stringify(['clw_ses_a', 'file', path, ''])
  }
  function rejection(path: string, identity: string, readToken: number) {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file' as const,
      path,
      diffScope: null,
      identity,
      reason: 'request_conflict',
      readToken,
    }
  }
  function identities(table: Record<string, ReferenceRejections>, path: string): string[] {
    return (table[target(path)]?.rejected ?? []).map((item) => item.identity)
  }
  const range = (from: number, to: number) =>
    Array.from({ length: to - from + 1 }, (_, index) => `D${from + index}`)
  const inFlight = (path: string, token: number) => new Map([[target(path), { token }]])

  // Read 1 of a.txt is in flight. D1 was refused before it started (token
  // 0), D2…D8 while it was in flight (token 1).
  let previous = applyReferenceRejection({}, rejection('a.txt', 'D1', 0))
  for (const identity of range(2, MAX_REFERENCE_REJECTIONS_PER_TARGET)) {
    previous = applyReferenceRejection(previous, rejection('a.txt', identity, 1))
  }
  expect(identities(previous, 'a.txt')).toEqual(range(1, MAX_REFERENCE_REJECTIONS_PER_TARGET))
  // The ninth refusal evicts D1, which the read's verdict would have cleared
  // anyway: the read still counts, and an identical record (table as is)
  // overtakes nothing.
  let next = applyReferenceRejection(previous, rejection('a.txt', 'D9', 1))
  expect(identities(next, 'a.txt')).toEqual(range(2, 9))
  expect(overtakenReferenceReads(previous, next, rejection('a.txt', 'D9', 1), inFlight('a.txt', 1))).toEqual(new Set())
  expect(overtakenReferenceReads(next, next, rejection('a.txt', 'D9', 1), inFlight('a.txt', 1))).toEqual(new Set())
  // The tenth refusal evicts D2, refused after the read started: the read can
  // no longer tell which identities the Server refused. A read of another
  // target is untouched, and a read that started after every refusal
  // (token 2) is the re-verification, not a casualty.
  previous = next
  next = applyReferenceRejection(previous, rejection('a.txt', 'D10', 1))
  expect(identities(next, 'a.txt')).toEqual(range(3, 10))
  const tenth = rejection('a.txt', 'D10', 1)
  expect(overtakenReferenceReads(previous, next, tenth, inFlight('a.txt', 1))).toEqual(
    new Set([target('a.txt')]),
  )
  expect(overtakenReferenceReads(previous, next, tenth, inFlight('b.txt', 1))).toEqual(new Set())
  expect(overtakenReferenceReads(previous, next, tenth, inFlight('a.txt', 2))).toEqual(new Set())

  // Outer bound: with every other target protected, the refusal just
  // recorded is evicted at once and overtakes the read of its target, even
  // though no older refusal was dropped.
  let full = applyReferenceRejection({}, rejection('f1.txt', 'X', 0))
  for (let index = 2; index <= MAX_REFERENCE_OBSERVATIONS; index += 1) {
    full = applyReferenceRejection(full, rejection(`f${index}.txt`, 'X', 0))
  }
  expect(Object.keys(full)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  const protectedOthers = new Set(Object.keys(full))
  const atOnce = rejection('a.txt', 'D11', 1)
  next = applyReferenceRejection(full, atOnce, protectedOthers)
  expect(next[target('a.txt')]).toBeUndefined()
  expect(Object.keys(next)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(overtakenReferenceReads(full, next, atOnce, inFlight('a.txt', 1))).toEqual(
    new Set([target('a.txt')]),
  )
  // ... and so does a whole entry: a write for another target that evicts
  // b.txt (the oldest unprotected entry), whose refusal arrived during
  // b.txt's own read, overtakes that read only. A refusal that predates the
  // read would have been cleared by its verdict, so its eviction overtakes
  // nothing.
  let table = applyReferenceRejection({}, rejection('b.txt', 'Y', 2))
  table = applyReferenceRejection(table, rejection('a.txt', 'D1', 0))
  for (let index = 1; index < MAX_REFERENCE_OBSERVATIONS - 1; index += 1) {
    table = applyReferenceRejection(table, rejection(`f${index}.txt`, 'X', 0))
  }
  expect(Object.keys(table)).toHaveLength(MAX_REFERENCE_OBSERVATIONS)
  expect(table[target('b.txt')]).toBeDefined()
  const overflow = rejection('f99.txt', 'X', 0)
  next = applyReferenceRejection(table, overflow)
  expect(next[target('b.txt')]).toBeUndefined()
  expect(next[target('a.txt')]).toBeDefined()
  expect(
    overtakenReferenceReads(
      table,
      next,
      overflow,
      new Map([
        [target('a.txt'), { token: 1 }],
        [target('b.txt'), { token: 2 }],
      ]),
    ),
  ).toEqual(new Set([target('b.txt')]))
  expect(overtakenReferenceReads(table, next, overflow, inFlight('b.txt', 3))).toEqual(new Set())
})

// Unreadable rows report synchronously on click. Batch only the intermediate
// renders: switching away from the previous preview and crossing the capacity
// boundary each get their own render. The final pending read stays separate.
function observeDeniedFiles(tree: HTMLElement, paths: string[]) {
  const activate = (path: string) =>
    fireEvent.click(tree.querySelector<HTMLButtonElement>(`button[role="treeitem"][data-path="${path}"]`)!)
  activate(paths[0]!)
  act(() => {
    for (const path of paths.slice(1, -1)) activate(path)
  })
  activate(paths.at(-1)!)
}

test('观察表淘汰不影响草稿引用：草稿引用被面板判失效后再观察 64 个其他目标仍禁用按钮与 Enter、不发请求；重新添加有效引用后恢复发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  // Unreadable tree nodes report their verdict as soon as they are activated,
  // which is the cheapest way to observe 64 other targets through the panel.
  const others = Array.from({ length: MAX_REFERENCE_OBSERVATIONS }, (_, index) => `f${index + 1}.txt`)
  let aReads = 0
  const base = referenceFetchMock((_init, body) => {
    posts.push(body)
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        fileEnvelope('tree', '', 'clw_ses_a', 7, {
          nodes: [
            refTreeNode('a.txt'),
            ...others.map((path) => ({ ...refTreeNode(path), readable: false, error: 'permission_denied' })),
          ],
        }),
      )
    }
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      const digest = aReads === 1 ? DIGEST_A : aReads === 2 ? DIGEST_B : DIGEST_C
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: `CONTENT_${aReads}`, digest }),
      )
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  const tree = within(panel).getByRole('tree', { name: '工作区文件树' })
  await user.click(await within(tree).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '淘汰测试')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)

  await observeSendWindow(async () => {
    // The panel re-reads a.txt with a new digest: the draft's D1 is stale.
    await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
    expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)

    // 64 other targets overflow the table; a.txt is the oldest entry and would
    // be evicted if verdicts for draft references were not kept.
    observeDeniedFiles(tree, others)
    await waitFor(() => expect(within(panel).getByRole('alert').textContent).toContain('没有权限读取该项'))
    expect(within(panel).getByText('f64.txt', { selector: 'code' })).toBeTruthy()
    expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
    expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
    // Enter in the composer (not on the focused tree item) must not send.
    await user.click(textbox)
    await user.keyboard('{Enter}')
  })
  expect(posts).toHaveLength(0)
  expect(textbox).toHaveProperty('value', '淘汰测试')

  // Removing the stale reference alone is enough to send without references.
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  await waitFor(() => expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false))

  // Re-adding the complete, current read (D3) makes the draft sendable again.
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('随消息提交')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_C)])
})

/**
 * Nine uncertain history requests of a.txt (one digest each) whose retries all
 * get `request_conflict`; a.txt reads DIGEST_A, then DIGEST_A again.
 */
function nineRefusalFetch(posts: Record<string, unknown>[]) {
  return scriptedReferenceFetch(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {
      clw_ses_a: detailWithUncertainReferences(
        REFUSAL_DIGESTS.map((digest) => fileReference('a.txt', digest)),
      ),
      clw_ses_b: detailB,
    },
    [DIGEST_A, DIGEST_A],
  )
}

/**
 * Opens session A with the file panel, reads a.txt once (DIGEST_A), runs
 * `arrange` (what the draft should look like before the refusals) and then
 * retries the nine uncertain requests in order, each refused by the Server.
 * DIGEST_A is refused first, so its refusal is the oldest of the target's
 * nine once the ninth has arrived. No further read happens in between.
 */
async function refuseNineIdentities(
  user: ReturnType<typeof userEvent.setup>,
  posts: Record<string, unknown>[],
  reads: string[],
  arrange: (panel: HTMLElement) => Promise<void>,
) {
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await arrange(panel)
  for (let index = 1; index <= REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index))
    const refused = fileReference('a.txt', REFUSAL_DIGESTS[index - 1]!)
    expect(posts[index - 1]?.references).toEqual([refused])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(reads).toEqual([DIGEST_A])
  return panel
}

const sendButton = () => screen.getByRole('button', { name: '发送' })

/**
 * Asserts that `posts[index]` is the fresh, re-verified submission (S12): its
 * references are exactly `references`, and its request ID is a non-empty
 * string that none of the earlier POSTs used.
 */
function expectFreshRequest(posts: Record<string, unknown>[], index: number, references: unknown[]) {
  const fresh = posts[index]
  expect(fresh?.references).toEqual(references)
  const requestId = fresh?.request_id
  expect(typeof requestId).toBe('string')
  expect((requestId as string).length).toBeGreaterThan(0)
  expect(posts.slice(0, index).map((post) => post.request_id)).not.toContain(requestId)
}

/**
 * Delivers held responses inside one React batch (W-B1-R4a): each `step` runs,
 * then the response's handlers get a macrotask to complete, while React holds
 * every update until the act scope ends — no `waitFor` in between lets React
 * flush, so the handlers see each other's writes only through the composer's
 * synchronous bookkeeping, never through rendered state.
 */
async function deliverInOneBatch(...steps: Array<() => void>) {
  await act(async () => {
    for (const step of steps) {
      step()
      await new Promise((done) => setTimeout(done, 0))
    }
  })
}

/**
 * `nineRefusalFetch` for the W-B1-R3 orderings: a.txt answers `digests` in
 * order on its reads (the last one repeats) except that the second read is
 * held back (`heldRead`); `readCount()` tells how many a.txt reads were
 * requested.
 */
function nineRefusalHeldReadFetch(posts: Record<string, unknown>[], digests: string[]) {
  const heldRead = deferred<Response>()
  let aReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {},
    {
      clw_ses_a: detailWithUncertainReferences(
        REFUSAL_DIGESTS.map((digest) => fileReference('a.txt', digest)),
      ),
      clw_ses_b: detailB,
    },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      // The second read starts before the refusals; its response is delayed.
      if (aReads === 2) return heldRead.promise
      const digest = digests[Math.min(aReads - 1, digests.length - 1)]!
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
          content: `CONTENT_${aReads}`,
          digest,
        }),
      )
    }
    return base(input, init)
  })
  return { fetchMock, heldRead, readCount: () => aReads }
}

/**
 * Opens session A with the file panel, reads a.txt once, runs `arrange` (the
 * draft before the refusals), starts a second a.txt read whose response is
 * held back and then retries the nine uncertain requests in order, each
 * refused by the Server. The panel is still loading when the ninth refusal
 * arrives: its candidate is withdrawn, so only what `arrange` put into the
 * draft protects a.txt's refusals from eviction. No further read happens.
 */
async function refuseNineDuringRead(
  user: ReturnType<typeof userEvent.setup>,
  posts: Record<string, unknown>[],
  readCount: () => number,
  arrange: (panel: HTMLElement) => Promise<void>,
) {
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await arrange(panel)
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  expect(readCount()).toBe(2)
  for (let index = 1; index <= REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index))
    expect(posts[index - 1]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[index - 1]!)])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(readCount()).toBe(2)
  return panel
}

test('同一目标累计第 9 条 Server 拒绝时不淘汰草稿仍在引用的身份：仍失效（Server 原因）、禁用发送且 Enter 不发请求、POST 数量不变；真正重新读取后恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, reads } = nineRefusalFetch(posts)
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await refuseNineIdentities(user, posts, reads, async (panel) => {
    await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
    await user.type(screen.getByRole('textbox', { name: '消息' }), '第九条拒绝')
  })
  const textbox = screen.getByRole('textbox', { name: '消息' })

  // The ninth refusal overflowed the per-target bound. The draft's DIGEST_A
  // refusal is the oldest of the nine and would have been dropped if only the
  // target (not the identity) were protected.
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  // Enter in the composer must not send. The send path records the POST
  // before its first await, so the count is final now.
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '第九条拒绝')

  // A real read is the re-verification even of the same digest: fresh again
  // and sent under a new request ID.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(reads).toEqual([DIGEST_A, DIGEST_A])
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expect(posts[REFUSAL_DIGESTS.length]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(posts[REFUSAL_DIGESTS.length]?.request_id).not.toBe('req_a_uncertain_00001')
})

test('草稿不含目标时面板当前预览的身份被 Server 拒绝，同目标累计到第 9 条也不丢失：直接「加入草稿引用」仍失效、禁发且 Enter 不发请求；重新读取后恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, reads } = nineRefusalFetch(posts)
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  // The panel shows DIGEST_A but the draft does not carry it while the nine
  // refusals arrive, so the identity is protected only as the panel's current
  // candidate (the user can add it with one click, no read in between).
  const panel = await refuseNineIdentities(user, posts, reads, async () => {
    await user.type(screen.getByRole('textbox', { name: '消息' }), '预览身份')
  })
  const textbox = screen.getByRole('textbox', { name: '消息' })
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)

  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '预览身份')

  // A read that starts after the refusals clears them: the same DIGEST_A is
  // sendable again, under a new request ID.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(reads).toEqual([DIGEST_A, DIGEST_A])
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expect(posts[REFUSAL_DIGESTS.length]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(posts[REFUSAL_DIGESTS.length]?.request_id).not.toBe('req_a_uncertain_00001')
})

test('冲突前发起的旧读取响应迟到：不解除之后到达的 Server 拒绝，仍失效、禁用发送且 Enter 不发请求；之后真正重新读取同一摘要才恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const heldRead = deferred<Response>()
  let aReads = 0
  const base = referenceFetchMock((_init, body) => {
    posts.push(body)
    return json(409, { error: 'request_conflict', state: 'failed' })
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      // The second read's response is held back; it shows the same DIGEST_A.
      if (aReads === 2) return heldRead.promise
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
          content: `CONTENT_${aReads}`,
          digest: DIGEST_A,
        }),
      )
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '迟到读取')

  // A second read starts and its response is delayed ...
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  expect(aReads).toBe(2)

  // ... while the draft's DIGEST_A is submitted and refused.
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', true)

  // The delayed read started before the refusal, so its verdict (same
  // digest, delivered now) cannot vouch for the refused identity.
  await act(async () => {
    heldRead.resolve(
      json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: 'CONTENT_2', digest: DIGEST_A }),
      ),
    )
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(aReads).toBe(2)
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(1)
  expect(textbox).toHaveProperty('value', '迟到读取')

  // A read that starts after the refusal is the re-verification, even with
  // the digest unchanged: fresh again, sent under a new request ID.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(aReads).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(posts[1]?.request_id).not.toBe(posts[0]?.request_id)
})

test('差异面板：冲突前发起的旧差异读取响应迟到不解除 Server 拒绝，仍失效且 Enter 不发请求；之后真正重新刷新同一摘要才恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const heldDiff = deferred<Response>()
  let diffReads = 0
  const base = referenceFetchMock((_init, body) => {
    posts.push(body)
    return json(409, { error: 'request_conflict', state: 'failed' })
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/git/diff?')) {
      diffReads += 1
      // The second diff read (a refresh) is held back; same content, same digest.
      if (diffReads === 2) return heldDiff.promise
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '差异' }))
  const panel = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '差异迟到读取')

  // A refresh starts a second diff read whose response is delayed ...
  await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
  await waitFor(() => expect(diffReads).toBe(2))

  // ... while the draft's diff reference is submitted and refused.
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.references).toEqual([diffReference('', DIGEST_D)])
  expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', true)

  // The delayed read started before the refusal: its verdict keeps it.
  const diffBody = () =>
    gitDiffRefBody(
      'clw_ses_a',
      7,
      'unstaged',
      '',
      'diff --git a/a.txt b/a.txt\n+A_DIFF\n',
      DIGEST_D,
    )
  await act(async () => {
    heldDiff.resolve(json(200, diffBody()))
  })
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(1)
  expect(textbox).toHaveProperty('value', '差异迟到读取')

  // A refresh that starts after the refusal is the re-verification.
  await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
  await waitFor(() => expect(diffReads).toBe(3))
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([diffReference('', DIGEST_D)])
  expect(posts[1]?.request_id).not.toBe(posts[0]?.request_id)
})

test('草稿移除目标后重试旧请求被拒，再用「恢复上次提交文本」放回原摘要：仍按面板判定失效而不是被 Server 拒绝覆盖，Enter 不发请求；更新为面板当前摘要后恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  // a.txt reads: D2 (added to the draft), then D3 (the file changed).
  const { fetchMock, reads } = scriptedReferenceFetch(
    (_init, body) => {
      posts.push(body)
      // The draft's own submission comes back uncertain; the retried history
      // request (D1) is refused with a definitive conflict.
      return posts.length === 1
        ? json(409, { error: 'request_timeout', state: 'uncertain' })
        : json(409, { error: 'request_conflict', state: 'failed' })
    },
    { clw_ses_a: detailWithUncertainReference(fileReference('a.txt', DIGEST_A)), clw_ses_b: detailB },
    [DIGEST_B, DIGEST_C],
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('带旧引用的原消息')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '不确定的提交')
  await user.click(sendButton())
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_B)])

  // The file changes: the panel's D3 makes the draft's D2 stale, and the
  // user drops the reference.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(await screen.findByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()

  // Retrying the history request replays D1 and the Server refuses it.
  await user.click(retryControl(1))
  await waitFor(() => expect(posts).toHaveLength(2))
  expect(posts[1]?.references).toEqual([fileReference('a.txt', DIGEST_A)])
  expect(await screen.findByText(/请求标识与已有内容不一致/)).toBeTruthy()
  expect(reads).toEqual([DIGEST_B, DIGEST_C])

  // Restoring the uncertain submission puts D2 back into the draft. The
  // refusal was about D1, so D2 stays stale by the panel's verdict and the
  // Server's text must not replace it; Enter sends nothing.
  await user.click(screen.getByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '不确定的提交')
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(screen.getByRole('button', { name: '重试提交' })).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(2)
  expect(posts.map((post) => (post.references as Array<{ digest: string }>)[0]?.digest)).toEqual([
    DIGEST_B,
    DIGEST_A,
  ])

  // Updating to the panel's D3 is a draft change under a new request ID.
  await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(3))
  expect(posts[2]?.references).toEqual([fileReference('a.txt', DIGEST_C)])
  expect(posts[2]?.request_id).not.toBe(posts[0]?.request_id)
})

test('面板读取中草稿不含该目标：读取期间同目标 9 条 Server 拒绝淘汰了 D1，迟到的旧读取放回 D1 仍失效（提示重新读取）并禁发、Enter 不发请求、读取次数不变；真正重新读取后恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, heldRead, readCount } = nineRefusalHeldReadFetch(posts, [
    REFUSAL_DIGESTS[0]!,
  ])
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  // The draft never carries a.txt and the loading state withdrew the panel's
  // candidate, so nothing protects D1's refusal when the ninth one overflows
  // the per-target bound: D1's refusal is the one evicted.
  const panel = await refuseNineDuringRead(user, posts, readCount, async () => {})
  const textbox = screen.getByRole('textbox', { name: '消息' })
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()

  // The read that started before the refusals now answers with the refused
  // D1. Its digest is what the file held, but it can no longer be matched
  // against the refusals that arrived while it was in flight.
  await act(async () => {
    heldRead.resolve(
      json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
          content: 'CONTENT_2',
          digest: REFUSAL_DIGESTS[0]!,
        }),
      ),
    )
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(readCount()).toBe(2)

  // Putting D1 back into the draft is still possible, and still stale: not
  // by a Server code that was evicted, but because the read that produced
  // this digest was overtaken. Send stays disabled and Enter sends nothing.
  await user.type(textbox, '读取期间被拒')
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(OVERTAKEN_READ_REASON)).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '读取期间被拒')
  expect(readCount()).toBe(2)

  // A read that starts after the refusals is the re-verification: the same
  // D1 is fresh again and sent under a new request ID.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(readCount()).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
})

test('面板读取中草稿是同目标未被拒的另一摘要：读取期间 9 条 Server 拒绝淘汰了 D1，迟到的旧读取让草稿按摘要不一致失效、「更新草稿引用」为 D1 后仍失效（提示重新读取）并禁发、Enter 不发请求、读取次数不变；真正重新读取后更新为 D1 并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  // a.txt reads: the draft's own digest first, then the refused D1 that the
  // file changed to (held back on the second read, answered again on the third).
  const { fetchMock, heldRead, readCount } = nineRefusalHeldReadFetch(posts, [
    DIGEST_UNREFUSED,
    REFUSAL_DIGESTS[0]!,
  ])
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  // The draft carries a digest none of the nine refusals is about: the
  // target is protected (outer bound) but D1 is not (inner bound).
  const panel = await refuseNineDuringRead(user, posts, readCount, async (panel) => {
    await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
    await user.type(screen.getByRole('textbox', { name: '消息' }), '另一摘要在草稿')
  })
  const textbox = screen.getByRole('textbox', { name: '消息' })
  expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('随消息提交')).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', false)

  // The stale read answers with the refused D1. The draft's own digest was
  // never refused, yet it no longer matches what the file holds.
  await act(async () => {
    heldRead.resolve(
      json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
          content: 'CONTENT_2',
          digest: REFUSAL_DIGESTS[0]!,
        }),
      ),
    )
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(readCount()).toBe(2)
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(sendButton()).toHaveProperty('disabled', true)

  // Updating the draft to D1 does not restore it: the digest comes from the
  // overtaken read. Enter sends nothing either.
  await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(OVERTAKEN_READ_REASON)).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(screen.queryByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '另一摘要在草稿')
  expect(readCount()).toBe(2)

  // A read that starts after the refusals is the re-verification: D1 is
  // fresh again and sent under a new request ID.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(readCount()).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
})

test('草稿含 D1 而面板正在重新读取（候选已清空）：读取期间同目标第 9 条 Server 拒绝不淘汰草稿仍在引用的身份，迟到的旧读取也不解除它——仍失效（Server 原因）、禁发、Enter 不发请求；真正重新读取后恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, heldRead, readCount } = nineRefusalHeldReadFetch(posts, [
    REFUSAL_DIGESTS[0]!,
  ])
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  // Unlike the candidate protection, the draft alone protects D1 here: the
  // panel shows no candidate while the second read is in flight.
  const panel = await refuseNineDuringRead(user, posts, readCount, async (panel) => {
    await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
    await user.type(screen.getByRole('textbox', { name: '消息' }), '草稿单独保护')
  })
  const textbox = screen.getByRole('textbox', { name: '消息' })
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(screen.queryByText(OVERTAKEN_READ_REASON)).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)

  // The late read (same D1) cannot vouch for an identity refused after it
  // started.
  await act(async () => {
    heldRead.resolve(
      json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, {
          content: 'CONTENT_2',
          digest: REFUSAL_DIGESTS[0]!,
        }),
      ),
    )
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(readCount()).toBe(2)
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(screen.queryByText(OVERTAKEN_READ_REASON)).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '草稿单独保护')

  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(readCount()).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
})

test('差异面板：刷新读取中同目标 9 条 Server 拒绝淘汰了 D1，迟到的旧差异读取放回 D1 仍失效（提示重新读取）并禁发、Enter 不发请求、差异读取次数不变；真正重新读取后恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const heldDiff = deferred<Response>()
  let diffReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {},
    {
      clw_ses_a: detailWithUncertainReferences(
        REFUSAL_DIGESTS.map((digest) => diffReference('', digest)),
      ),
      clw_ses_b: detailB,
    },
  )
  const diffBody = (digest: string) =>
    gitDiffRefBody('clw_ses_a', 7, 'unstaged', '', 'diff --git a/a.txt b/a.txt\n+A_DIFF\n', digest)
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/git/diff?')) {
      diffReads += 1
      // The refresh starts before the refusals; its response is delayed.
      if (diffReads === 2) return heldDiff.promise
      return json(200, diffBody(REFUSAL_DIGESTS[0]!))
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  await user.click(screen.getByRole('button', { name: '差异' }))
  const panel = await screen.findByRole('complementary', { name: 'Git 差异面板' })
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  expect(diffReads).toBe(1)
  await user.type(screen.getByRole('textbox', { name: '消息' }), '差异读取期间被拒')
  // The refresh withdraws the candidate; the draft never carries the diff.
  await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
  await waitFor(() => expect(diffReads).toBe(2))
  expect(within(panel).queryByRole('button', { name: '加入草稿引用' })).toBeNull()
  for (let index = 1; index <= REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index))
    expect(posts[index - 1]?.references).toEqual([diffReference('', REFUSAL_DIGESTS[index - 1]!)])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(diffReads).toBe(2)

  // The refresh that started before the refusals answers with the refused D1.
  await act(async () => {
    heldDiff.resolve(json(200, diffBody(REFUSAL_DIGESTS[0]!)))
  })
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  expect(diffReads).toBe(2)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(OVERTAKEN_READ_REASON)).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '差异读取期间被拒')
  expect(diffReads).toBe(2)

  // A refresh that starts after the refusals is the re-verification.
  await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
  await waitFor(() => expect(diffReads).toBe(3))
  expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expectFreshRequest(posts, REFUSAL_DIGESTS.length, [diffReference('', REFUSAL_DIGESTS[0]!)])
})

test('移除草稿引用并关闭面板后重试旧请求，同目标累计第 9 条 Server 拒绝不淘汰「恢复上次提交文本」仍可一键放回的身份：恢复后仍失效（Server 原因）、禁发且 Enter 不发请求；重新读取后恢复', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  // a.txt reads D1 throughout; the draft's own submission comes back
  // uncertain, the retried history requests are refused.
  const { fetchMock, reads } = scriptedReferenceFetch(
    (_init, body) => {
      posts.push(body)
      return posts.length === 1
        ? json(409, { error: 'request_timeout', state: 'uncertain' })
        : json(409, { error: 'request_conflict', state: 'failed' })
    },
    {
      clw_ses_a: detailWithUncertainReferences(
        REFUSAL_DIGESTS.map((digest) => fileReference('a.txt', digest)),
      ),
      clw_ses_b: detailB,
    },
    [REFUSAL_DIGESTS[0]!, REFUSAL_DIGESTS[0]!],
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '不确定的提交')
  await user.click(sendButton())
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  expect(posts[0]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[0]!)])

  // The user drops the reference and closes the panel: only the one-click
  // restore can put D1 back now.
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
  expect(screen.getByRole('button', { name: '恢复上次提交文本' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件' }))
  expect(screen.queryByRole('complementary', { name: '文件面板' })).toBeNull()
  for (let index = 1; index <= REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index + 1))
    expect(posts[index]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[index - 1]!)])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(reads).toEqual([REFUSAL_DIGESTS[0]!])

  // Restoring the submission puts D1 back. Its refusal survived the ninth
  // refusal, so the restored draft stays stale and the retry is disabled.
  await user.click(screen.getByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '不确定的提交')
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(SERVER_CONFLICT_REASON)).toBeTruthy()
  expect(screen.getByRole('button', { name: '重试提交' })).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1)
  expect(textbox).toHaveProperty('value', '不确定的提交')

  // A real read is the re-verification; the restored draft is the same
  // submission, so its retry keeps the original request ID.
  await user.click(screen.getByRole('button', { name: '文件' }))
  const reopened = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(reopened).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(reopened).findByText('CONTENT_2')).toBeTruthy()
  expect(reads).toEqual([REFUSAL_DIGESTS[0]!, REFUSAL_DIGESTS[0]!])
  await waitFor(() => expect(screen.getByRole('button', { name: '重试提交' })).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(screen.getByRole('button', { name: '重试提交' }))
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 2))
  expect(posts[REFUSAL_DIGESTS.length + 1]?.references).toEqual([
    fileReference('a.txt', REFUSAL_DIGESTS[0]!),
  ])
  expect(posts[REFUSAL_DIGESTS.length + 1]?.request_id).toBe(posts[0]?.request_id)
})

test('切换会话后旧会话面板的迟到预览响应不会把当前引用标失效，也不会改动其他会话的草稿引用', async () => {
  const user = userEvent.setup()
  const lateRead = deferred<Response>()
  let aReads = 0
  const base = referenceFetchMock(() => {})
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      if (aReads === 2) return lateRead.promise
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '甲的引用')

  // Start a second read, leave for B, then let the stale read resolve with a
  // different digest: it belongs to an unmounted panel and must be ignored.
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  // The open panel follows the active session; A's panel (and its pending
  // read) is unmounted, so the late response has no owner any more.
  const panelB = await screen.findByRole('complementary', { name: '文件面板' })
  expect(await within(panelB).findByRole('treeitem', { name: 'b.txt' })).toBeTruthy()
  expect(within(panelB).queryByText('正在读取 a.txt…')).toBeNull()
  await act(async () => {
    lateRead.resolve(json(200, fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: 'CHANGED', digest: DIGEST_B })))
  })
  expect(within(panelB).queryByText('CHANGED')).toBeNull()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  const list = screen.getByRole('list', { name: '草稿引用' })
  expect(within(list).getByText('文件 a.txt')).toBeTruthy()
  expect(within(list).getByText('随消息提交')).toBeTruthy()
  expect(screen.queryByText(/已失效/)).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '甲的引用')
})

test('会话视图挂载调用树只读面板：默认不请求，打开后加载，与文件互斥，切换会话关闭并清理', async () => {
  const user = userEvent.setup()
  function delegationNode(sessionId: string, id: string, state = 'running') {
    return {
      delegation_id: id,
      parent_session_id: sessionId,
      parent_delegation_id: null,
      root_delegation_id: id,
      depth: 1,
      caller_kind: 'http_browser',
      state,
      uncertain_reason: null,
      needs_verification: false,
      error_code: null,
      result_delivery_state: 'none',
      result_summary: null,
      target_snapshot: {
        environment_id: 'env_laptop_alice',
        instance_id: 'opencode-work',
        system_account: 'alice',
        directory: '/work/project',
        canonical_directory: '/work/project',
        provider_id: 'litellm',
        model_id: 'glm--glm-5.4',
        variant: 'default',
      },
      child_session_id: sessionId === 'clw_ses_a' ? 'clw_ses_b' : 'ses_child_0123456789abcdef',
      child_request_id: 'creq_child_0123456789abcdef',
      controller_kind: 'http_browser',
      controller_id: 'browser:alice',
      controller_epoch: 2,
      next_action: null,
      created_at: 100,
      updated_at: 110,
      terminal_at: null,
      result_delivered_at: null,
      queued_supplements: [],
      cancel_operations: [],
      children: [],
    }
  }
  function delegationPage(sessionId: string, id: string) {
    return {
      session_id: sessionId,
      roots: [delegationNode(sessionId, id)],
      has_more: false,
      next_cursor: null,
    }
  }
  function emptyFileTree(sessionId: string) {
    return {
      request_id: 'fil_chat_empty',
      action: 'tree',
      ok: true,
      binding: {
        account: 'alice',
        session_id: sessionId,
        environment_id: 'env_laptop_alice',
        instance_id: 'opencode-work',
        system_account: 'alice',
        connection_generation: 7,
        root: '/work/project',
      },
      path: '',
      complete: true,
      truncated: false,
      truncation_reason: null,
      content_kind: 'tree',
      nodes: [],
      content: null,
      size_bytes: null,
      digest: null,
      error: null,
    }
  }
  const rootA = 'dlg_root_a_0123456789abcd'
  const rootB = 'dlg_root_b_0123456789abcd'
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && init?.method === 'POST') {
      expect((init.headers as Record<string, string> | undefined)?.['X-Controller-Epoch']).toBe('2')
      expect((JSON.parse(String(init.body)) as { session_id?: string }).session_id).toBe('clw_ses_b')
      return json(202, { session: sessionB, request: { request_id: 'req_child_send', session_id: 'clw_ses_b', text: 'child send', state: 'accepted' } })
    }
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
      expect(init?.method).toBe('GET')
      return json(200, delegationPage('clw_ses_a', rootA))
    }
    if (url === '/api/sessions/clw_ses_b/delegations?limit=20') {
      expect(init?.method).toBe('GET')
      return json(200, delegationPage('clw_ses_b', rootB))
    }
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, emptyFileTree('clw_ses_a'))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const view = render(<Chat {...props} onSessionExpired={onSessionExpired} />)

  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '调用树面板' })).toBeNull()
  expect(fetchMock.mock.calls.some(([input]) => String(input).includes('/delegations'))).toBe(false)
  const treeButton = screen.getByRole('button', { name: '调用树' })
  expect(treeButton.getAttribute('aria-expanded')).toBe('false')
  expect(treeButton.getAttribute('aria-controls')).toBeNull()

  await user.click(treeButton)
  const panel = await screen.findByRole('complementary', { name: '调用树面板' })
  expect(
    await within(panel).findByRole('treeitem', { name: new RegExp(rootA) }),
  ).toBeTruthy()
  expect(treeButton.getAttribute('aria-expanded')).toBe('true')
  expect(treeButton.getAttribute('aria-controls')).toBe('session-delegations-panel')
  expect(
    fetchMock.mock.calls.some(
      ([input]) => String(input) === '/api/sessions/clw_ses_a/delegations?limit=20',
    ),
  ).toBe(true)

  await user.click(screen.getByRole('button', { name: '文件' }))
  const filesPanel = await screen.findByRole('complementary', { name: '文件面板' })
  expect(await within(filesPanel).findByText('工作区为空')).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '调用树面板' })).toBeNull()

  await user.click(screen.getByRole('button', { name: '调用树' }))
  const reopened = await screen.findByRole('complementary', { name: '调用树面板' })
  expect(
    await within(reopened).findByRole('treeitem', { name: new RegExp(rootA) }),
  ).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '文件面板' })).toBeNull()

  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '调用树面板' })).toBeNull()
  expect(screen.getByRole('button', { name: '调用树' }).getAttribute('aria-expanded')).toBe('false')
  expect(
    fetchMock.mock.calls.some(
      ([input]) => String(input) === '/api/sessions/clw_ses_b/delegations?limit=20',
    ),
  ).toBe(false)

  await user.click(screen.getByRole('button', { name: '调用树' }))
  const panelB = await screen.findByRole('complementary', { name: '调用树面板' })
  expect(
    await within(panelB).findByRole('treeitem', { name: new RegExp(rootB) }),
  ).toBeTruthy()
  expect(within(panelB).queryByText(new RegExp(rootA))).toBeNull()
  expect(
    fetchMock.mock.calls.some(
      ([input]) => String(input) === '/api/sessions/clw_ses_b/delegations?limit=20',
    ),
  ).toBe(true)
  const childTextbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(childTextbox, 'child send')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(fetchMock.mock.calls.some(([, init]) => init?.method === 'POST')).toBe(true))
  // Reconnect clears the child snapshot while retaining knownChildren/tombstones.
  // A missing snapshot must fail closed and never issue a second POST.
  const postCountBeforeReconnect = fetchMock.mock.calls.filter(([, init]) => init?.method === 'POST').length
  view.rerender(<Chat {...props} connection="reconnecting" onSessionExpired={onSessionExpired} />)
  view.rerender(<Chat {...props} connection="connected" onSessionExpired={onSessionExpired} />)
  const reconnectTextbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(reconnectTextbox, 'known child tombstone')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树'))).toBe(true))
  expect(fetchMock.mock.calls.filter(([, init]) => init?.method === 'POST').length).toBe(postCountBeforeReconnect)
  for (const [input, init] of fetchMock.mock.calls) {
    if (String(input).includes('/delegations')) {
      expect(init?.method).toBe('GET')
    }
  }
  expect(onSessionExpired).not.toHaveBeenCalled()
})

const CHAT_ROOT = 'dlg_root_parent_0123456789ab'
const CHAT_DETAIL_REQUEST_ID = 'req_child_stop_000001'

function chatDelegationNode(
  parentSessionId: string,
  delegationId: string,
  childSessionId: string,
  controllerEpoch = 2,
) {
  return {
    delegation_id: delegationId,
    parent_session_id: parentSessionId,
    parent_delegation_id: null,
    root_delegation_id: delegationId,
    depth: 1,
    caller_kind: 'http_browser',
    state: 'running',
    uncertain_reason: null,
    needs_verification: false,
    error_code: null,
    result_delivery_state: 'none',
    result_summary: null,
    target_snapshot: {
      environment_id: 'env_laptop_alice',
      instance_id: 'opencode-work',
      system_account: 'alice',
      directory: '/work/project',
      canonical_directory: '/work/project',
      provider_id: 'litellm',
      model_id: 'glm--glm-5.4',
      variant: 'default',
    },
    child_session_id: childSessionId,
    child_request_id: 'creq_child_0123456789abcdef',
    controller_kind: 'http_browser',
    controller_id: 'browser:alice',
    controller_epoch: controllerEpoch,
    next_action: null,
    created_at: 100,
    updated_at: 110,
    terminal_at: null,
    result_delivered_at: null,
    queued_supplements: [],
    cancel_operations: [],
    children: [],
  }
}

function chatDelegationPage(
  sessionId: string,
  delegationId: string,
  childSessionId: string,
  controllerEpoch = 2,
) {
  return {
    session_id: sessionId,
    roots: [chatDelegationNode(sessionId, delegationId, childSessionId, controllerEpoch)],
    has_more: false,
    next_cursor: null,
  }
}

function chatRuntimeChildDetail() {
  return {
    session: sessionB,
    requests: [
      {
        request_id: CHAT_DETAIL_REQUEST_ID,
        session_id: sessionB.id,
        text: '子会话乙运行中',
        state: 'accepted',
        error: null,
        created_at: 1,
        updated_at: 1,
      },
    ],
    events: [],
    interactions: [
      {
        interaction_id: 'question:frm_child_1',
        request_id: CHAT_DETAIL_REQUEST_ID,
        environment_id: 'env_laptop_alice',
        connection_generation: 7,
        kind: 'question',
        item_id: 'frm_child_1',
        state: 'pending',
        spec: {
          kind: 'question',
          form_id: 'frm_child_1',
          title: '继续吗',
          description: null,
          cancellable: false,
          unsupported: false,
          fields: [],
        },
        decision: null,
        answer_summary: null,
        outcome: null,
        created_at: 1,
        updated_at: 1,
      },
    ],
    pending_interaction_count: 1,
    target_capabilities: { interactions: ['permission', 'question'], supports_interrupt: true },
    active_request_id: CHAT_DETAIL_REQUEST_ID,
    stop_pending: false,
  }
}

async function openParentTreeSnapshot(
  user: ReturnType<typeof userEvent.setup>,
  rootId = CHAT_ROOT,
) {
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findByText('甲的完整问题')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '调用树' }))
  const panel = await screen.findByRole('complementary', { name: '调用树面板' })
  expect(await within(panel).findByRole('treeitem', { name: new RegExp(rootId) })).toBeTruthy()
  return panel
}

test('stop 与 reply 命中 child 快照时真实携带 X-Controller-Epoch 并成功提交', async () => {
  const user = userEvent.setup()
  const stopCalls: Array<{ headers: Record<string, string>; body: unknown }> = []
  const replyCalls: Array<{ headers: Record<string, string>; body: unknown }> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, chatRuntimeChildDetail())
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    if (url === '/api/sessions/clw_ses_b/stop' && method === 'POST') {
      stopCalls.push({
        headers: (init?.headers ?? {}) as Record<string, string>,
        body: JSON.parse(String(init?.body)) as unknown,
      })
      return json(202, { state: 'stop_requested', request_id: CHAT_DETAIL_REQUEST_ID })
    }
    if (url.includes('/api/sessions/clw_ses_b/interactions/') && method === 'POST') {
      replyCalls.push({
        headers: (init?.headers ?? {}) as Record<string, string>,
        body: JSON.parse(String(init?.body)) as unknown,
      })
      return json(200, { state: 'applied' })
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await openParentTreeSnapshot(user)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('子会话乙运行中')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: '停止' }))
  await waitFor(() => expect(stopCalls).toHaveLength(1))
  expect(stopCalls[0]?.headers['X-Controller-Epoch']).toBe('2')
  expect(stopCalls[0]?.body).toEqual({ connection_generation: 7 })

  await user.click(screen.getByRole('button', { name: '提交回答' }))
  await waitFor(() => expect(replyCalls).toHaveLength(1))
  expect(replyCalls[0]?.headers['X-Controller-Epoch']).toBe('2')
  expect(replyCalls[0]?.headers['Content-Type']).toBe('application/json')
  expect(stopCalls).toHaveLength(1)
})

test('已知 child 带 header send 收到 409 stale 后 tombstone fail-closed 并保留草稿历史', async () => {
  const user = userEvent.setup()
  const sendPosts: Array<{ headers: Record<string, string>; body: Record<string, unknown> }> = []
  let stopPosts = 0
  let replyPosts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'POST') {
      sendPosts.push({
        headers: (init?.headers ?? {}) as Record<string, string>,
        body: JSON.parse(String(init?.body)) as Record<string, unknown>,
      })
      return json(409, { error: 'stale_controller_epoch' })
    }
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, chatRuntimeChildDetail())
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    if (url === '/api/sessions/clw_ses_b/stop' && method === 'POST') {
      stopPosts += 1
      return json(202, { state: 'stop_requested', request_id: CHAT_DETAIL_REQUEST_ID })
    }
    if (url.includes('/api/sessions/clw_ses_b/interactions/') && method === 'POST') {
      replyPosts += 1
      return json(200, { state: 'applied' })
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await openParentTreeSnapshot(user)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('子会话乙运行中')).toBeTruthy()

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '待发送草稿')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
  expect(sendPosts).toHaveLength(1)
  const firstBody = sendPosts[0]!.body
  expect(sendPosts[0]!.headers['X-Controller-Epoch']).toBe('2')
  expect(firstBody.session_id).toBe('clw_ses_b')
  expect(firstBody.text).toBe('待发送草稿')
  expect(firstBody.request_id).toEqual(expect.any(String))
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '待发送草稿')
  expect(screen.getByText('子会话乙运行中')).toBeTruthy()
  expect(screen.queryByText(/提交结果不确定/)).toBeNull()
  expect(screen.queryByRole('button', { name: '重试提交' })).toBeNull()
  expect(screen.queryByRole('button', { name: '继续提交' })).toBeNull()

  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() =>
    expect(
      screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
    ).toBe(true),
  )
  expect(sendPosts).toHaveLength(1)
  expect(sendPosts[0]!.body.request_id).toBe(firstBody.request_id)

  await user.click(screen.getByRole('button', { name: '停止' }))
  await waitFor(() =>
    expect(
      screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
    ).toBe(true),
  )
  expect(stopPosts).toBe(0)

  const card = screen.getByRole('button', { name: '提交回答' }).closest('article') as HTMLElement
  await user.click(within(card).getByRole('button', { name: '提交回答' }))
  await waitFor(() =>
    expect(within(card).getByRole('alert').textContent).toContain('请重新打开父会话核对调用树'),
  )
  expect(replyPosts).toBe(0)
})

test.each([
  ['already_terminal', /会话已结束，不能继续操作/],
  ['binding_mismatch', /控制权或目标绑定已变化，请重新核对调用树/],
] as const)('已知 child 的 409/%s 使用固定分类、保留历史草稿并 tombstone', async (code, expected) => {
  const user = userEvent.setup()
  let posts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'POST') {
      posts += 1
      return json(409, { error: code })
    }
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, chatRuntimeChildDetail())
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await openParentTreeSnapshot(user)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('子会话乙运行中')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '分类草稿')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getByText(expected)).toBeTruthy())
  expect(screen.getByText('子会话乙运行中')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '分类草稿')
  expect(screen.queryByText(/提交结果不确定/)).toBeNull()
  expect(posts).toBe(1)
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() =>
    expect(
      screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
    ).toBe(true),
  )
  expect(posts).toBe(1)
})

test.each(['stop', 'reply'] as const)('独立 fresh 上下文：child 旧 epoch 2 %s 收到 409 stale 后 fail-closed 且不自动重试', async (mode) => {
  const user = userEvent.setup()
  let stopPosts = 0
  let replyPosts = 0
  let stopHeader: string | null = null
  let replyHeader: string | null = null
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, chatRuntimeChildDetail())
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    if (url === '/api/sessions/clw_ses_b/stop' && method === 'POST') {
      stopPosts += 1
      stopHeader = ((init?.headers ?? {}) as Record<string, string>)['X-Controller-Epoch'] ?? null
      return json(409, { error: 'stale_controller_epoch' })
    }
    if (url.includes('/api/sessions/clw_ses_b/interactions/') && method === 'POST') {
      replyPosts += 1
      replyHeader = ((init?.headers ?? {}) as Record<string, string>)['X-Controller-Epoch'] ?? null
      return json(409, { error: 'stale_controller_epoch' })
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  await openParentTreeSnapshot(user)
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('子会话乙运行中')).toBeTruthy()

  if (mode === 'stop') {
    await user.click(screen.getByRole('button', { name: '停止' }))
    await waitFor(() => expect(stopPosts).toBe(1))
    await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
    expect(stopHeader).toBe('2')
    expect(stopPosts).toBe(1)
    expect(screen.queryByText(/结果不确定|结果待确认/)).toBeNull()
    const card = screen.getByRole('button', { name: '提交回答' }).closest('article') as HTMLElement
    await user.click(within(card).getByRole('button', { name: '提交回答' }))
    await waitFor(() =>
      expect(within(card).getByRole('alert').textContent).toContain('请重新打开父会话核对调用树'),
    )
    expect(replyPosts).toBe(0)
  } else {
    const card = screen.getByRole('button', { name: '提交回答' }).closest('article') as HTMLElement
    await user.click(within(card).getByRole('button', { name: '提交回答' }))
    await waitFor(() => expect(replyPosts).toBe(1))
    await waitFor(() =>
      expect(within(card).getByRole('alert').textContent).toContain('控制权已被其他客户端更新'),
    )
    expect(replyHeader).toBe('2')
    expect(replyPosts).toBe(1)
    expect(screen.queryByText(/结果不确定|结果待确认/)).toBeNull()
    await user.click(screen.getByRole('button', { name: '停止' }))
    await waitFor(() =>
      expect(
        screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
      ).toBe(true),
    )
    expect(stopPosts).toBe(0)
  }
})

test.each(['parent-active-panel-open', 'child-active', 'parent-panel-closed'] as const)(
  'B7 确定性 409 仅当 source parent 为当前 active 且面板打开时 /delegations GET 恰好 +1（%s）',
  async (scenario) => {
    const user = userEvent.setup()
    let delegationsCalls = 0
    let resolveSend!: (value: Response) => void
    const sendPending = new Promise<Response>((resolve) => {
      resolveSend = resolve
    })
    let sendCount = 0
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      if (url === '/api/sessions' && method === 'POST') {
        sendCount += 1
        expect(((init?.headers ?? {}) as Record<string, string>)['X-Controller-Epoch']).toBe('2')
        return sendPending
      }
      if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
      if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
      if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
      if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
        delegationsCalls += 1
        return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
      }
      throw new Error(`unexpected request ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    await openParentTreeSnapshot(user)
    expect(delegationsCalls).toBe(1)
    await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
    expect(await screen.findByText('乙的中文回答')).toBeTruthy()
    await user.type(screen.getByRole('textbox', { name: '消息' }), 'B7 草稿')
    await user.click(screen.getByRole('button', { name: '发送' }))
    await waitFor(() => expect(sendCount).toBe(1))

    if (scenario === 'parent-active-panel-open') {
      await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
      expect(await screen.findByText('甲的完整问题')).toBeTruthy()
      await user.click(screen.getByRole('button', { name: '调用树' }))
      const panel = await screen.findByRole('complementary', { name: '调用树面板' })
      await within(panel).findByRole('treeitem', { name: new RegExp(CHAT_ROOT) })
      expect(delegationsCalls).toBe(2)
      await act(async () => {
        resolveSend(json(409, { error: 'stale_controller_epoch' }))
      })
      await waitFor(() => expect(delegationsCalls).toBe(3))
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20))
      })
      expect(delegationsCalls).toBe(3)
    } else if (scenario === 'child-active') {
      await act(async () => {
        resolveSend(json(409, { error: 'stale_controller_epoch' }))
      })
      await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
      expect(delegationsCalls).toBe(1)
    } else {
      await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
      expect(await screen.findByText('甲的完整问题')).toBeTruthy()
      await act(async () => {
        resolveSend(json(409, { error: 'stale_controller_epoch' }))
        await new Promise((resolve) => setTimeout(resolve, 20))
      })
      await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
      expect(await screen.findByText('乙的中文回答')).toBeTruthy()
      await user.type(screen.getByRole('textbox', { name: '消息' }), '再次发送')
      await user.click(screen.getByRole('button', { name: '发送' }))
      await waitFor(() =>
        expect(
          screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
        ).toBe(true),
      )
      expect(delegationsCalls).toBe(1)
      expect(sendCount).toBe(1)
    }
  },
)

test('tree takeover 401 调用 onSessionExpired 并清空 Chat 快照，后续 child 写入 fail-closed', async () => {
  const user = userEvent.setup()
  const expired = vi.fn()
  let sendPosts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'POST') {
      sendPosts += 1
      return json(202, { session: sessionB, request: { request_id: 'req_blocked', session_id: 'clw_ses_b', text: 'x', state: 'accepted' } })
    }
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    if (url.includes(`/api/delegations/${CHAT_ROOT}/takeover`) && method === 'POST') {
      return json(401, { error: 'unauthenticated' })
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} onSessionExpired={expired} />)
  const panel = await openParentTreeSnapshot(user)
  await user.click(within(panel).getByRole('treeitem', { name: new RegExp(CHAT_ROOT) }))
  await user.click(within(panel).getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(expired).toHaveBeenCalledTimes(1))
  expect(await within(panel).findByText(/登录已失效/)).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '401 后发送')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() =>
    expect(
      screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
    ).toBe(true),
  )
  expect(sendPosts).toBe(0)
})

test('Bot recent_session 命中 child 快照时携带 X-Controller-Epoch，正文保留 choice/session_id', async () => {
  const user = userEvent.setup()
  const posts: Array<{ headers: Record<string, string>; body: Record<string, unknown> }> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'POST') {
      const body = JSON.parse(String(init?.body)) as Record<string, unknown>
      posts.push({ headers: (init?.headers ?? {}) as Record<string, string>, body })
      return json(202, {
        session: sessionB,
        request: { request_id: String(body.request_id), session_id: 'clw_ses_b', text: String(body.text), state: 'accepted' },
      })
    }
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === `/api/sessions/clw_ses_a/delegations?limit=20`) {
      return json(200, chatDelegationPage('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2))
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(
    <Chat
      {...props}
      target={null}
      botEntry={{
        mode: 'ready',
        selection: { botId: 'bot_ops', choice: 'recent_session', sessionId: 'clw_ses_b' },
      }}
      onBotEntryChange={vi.fn()}
    />,
  )
  await openParentTreeSnapshot(user)
  await user.click(screen.getByRole('button', { name: /新会话/ }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '继续乙会话')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts).toHaveLength(1))
  expect(posts[0]?.headers['X-Controller-Epoch']).toBe('2')
  expect(posts[0]?.body).toMatchObject({
    bot_id: 'bot_ops',
    choice: 'recent_session',
    session_id: 'clw_ses_b',
    text: '继续乙会话',
  })
})

test('Chat 集成：调用树默认关闭不挂载补充入口，切换会话卸载补充并丢弃迟到 202/GET 不污染新会话', async () => {
  const user = userEvent.setup()
  const pendingSupplement = deferred<Response>()
  let supplementPosts = 0
  let treeAGets = 0
  let treeBGets = 0

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? 'GET'
    if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
    if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
      treeAGets += 1
      return json(200, {
        session_id: 'clw_ses_a',
        roots: [{ ...chatDelegationNode('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2), controller_id: 'account:1' }],
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === '/api/sessions/clw_ses_b/delegations?limit=20') {
      treeBGets += 1
      return json(200, { session_id: 'clw_ses_b', roots: [], has_more: false, next_cursor: null })
    }
    if (url === `/api/delegations/${CHAT_ROOT}/supplements` && method === 'POST') {
      supplementPosts += 1
      return pendingSupplement.promise
    }
    throw new Error(`unexpected request ${url}`)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<Chat {...props} />)
  // Default closed: no tree or supplement region rendered.
  expect(screen.queryByRole('complementary', { name: '调用树面板' })).toBeNull()
  expect(screen.queryByRole('region', { name: '下一轮补充' })).toBeNull()

  const panel = await openParentTreeSnapshot(user)
  await user.click(within(panel).getByRole('treeitem', { name: new RegExp(CHAT_ROOT) }))
  const supplement = within(panel).getByRole('region', { name: '下一轮补充' })
  await user.type(within(supplement).getByLabelText('补充到下一轮'), '切会话前的在途补充')
  await user.click(within(supplement).getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(supplementPosts).toBe(1))
  const supplementSignal = fetchMock.mock.calls.find(([u]) => String(u).endsWith('/supplements'))?.[1]?.signal
  expect(supplementSignal?.aborted).toBe(false)

  // Switch to session B while POST is in flight -> unmounts tree & supplement, aborts POST!
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  expect(screen.queryByRole('complementary', { name: '调用树面板' })).toBeNull()
  expect(screen.queryByRole('region', { name: '下一轮补充' })).toBeNull()
  expect(supplementSignal?.aborted).toBe(true)

  // Late 202 arrives for session A -> completely discarded, no extra GET for A or B, no alert in B.
  await act(async () => {
    pendingSupplement.resolve(
      json(202, {
        delegation_id: CHAT_ROOT,
        child_session_id: 'clw_ses_b',
        queue_id: 'qsup_late_a',
        seq: 1,
        state: 'queued',
        text: '切会话前的在途补充',
        controller_epoch: 2,
        error_code: null,
        materialized_request_id: null,
        idempotent_replay: false,
        created_at: 100,
        updated_at: 100,
      }),
    )
    await pendingSupplement.promise
  })
  expect(treeAGets).toBe(1)
  expect(treeBGets).toBe(0)
  expect(screen.queryByText(/切会话前的在途补充/)).toBeNull()
})

test('Chat 集成：补充 401 回调既有 session-expired 并清空快照（不写 tombstone），后续子会话发送 fail-closed 且无额外树 GET', async () => {
  const user = userEvent.setup()
  const expired = vi.fn()
  let treeGets = 0
  let sendPosts = 0

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      if (url === '/api/sessions' && method === 'POST') {
        sendPosts += 1
        return json(202, {})
      }
      if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
      if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
      if (url === '/api/sessions/clw_ses_b') return json(200, detailB)
      if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
        treeGets += 1
        return json(200, {
          session_id: 'clw_ses_a',
          roots: [{ ...chatDelegationNode('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2), controller_id: 'account:1' }],
          has_more: false,
          next_cursor: null,
        })
      }
      if (url === `/api/delegations/${CHAT_ROOT}/supplements` && method === 'POST') {
        return json(401, { error: 'unauthenticated' })
      }
      throw new Error(`unexpected request ${url}`)
    }),
  )

  render(<Chat {...props} onSessionExpired={expired} />)
  const panel = await openParentTreeSnapshot(user)
  await user.click(within(panel).getByRole('treeitem', { name: new RegExp(CHAT_ROOT) }))
  const supplement = within(panel).getByRole('region', { name: '下一轮补充' })
  await user.type(within(supplement).getByLabelText('补充到下一轮'), '触发 401')
  await user.click(within(supplement).getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(expired).toHaveBeenCalledTimes(1))
  expect(treeGets).toBe(1)

  // Cleared snapshot forces subsequent child send to fail-closed (0 POST to /api/sessions).
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(await screen.findByText('乙的中文回答')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '401 后发送')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() =>
    expect(
      screen.getAllByRole('alert').some((alert) => alert.textContent?.includes('请重新打开父会话核对调用树')),
    ).toBe(true),
  )
  expect(sendPosts).toBe(0)
})

test('Chat 集成：普通发送绝不触发 supplements POST，chatResync 递增 refreshNonce 刷新已打开调用树队列', async () => {
  const user = userEvent.setup()
  let supplementPosts = 0
  let sessionPosts = 0
  let treeGets = 0

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      if (url.endsWith('/supplements')) {
        supplementPosts += 1
        return json(500, {})
      }
      if (url === '/api/sessions' && method === 'POST') {
        sessionPosts += 1
        const body = JSON.parse(String(init?.body)) as Record<string, unknown>
        return json(202, {
          session: sessionA,
          request: {
            request_id: String(body.request_id),
            session_id: 'clw_ses_a',
            text: String(body.text),
            state: 'accepted',
          },
        })
      }
      if (url === '/api/sessions' && method === 'GET') return json(200, { sessions: [sessionA, sessionB] })
      if (url === '/api/sessions/clw_ses_a') return json(200, detailA)
      if (url.startsWith('/api/sessions/clw_ses_a/events')) return json(200, { events: [], has_more: false, next_cursor: null })
      if (url === '/api/sessions/clw_ses_a/delegations?limit=20') {
        treeGets += 1
        return json(200, {
          session_id: 'clw_ses_a',
          roots: [
            {
              ...chatDelegationNode('clw_ses_a', CHAT_ROOT, 'clw_ses_b', 2),
              controller_id: 'account:1',
              queued_supplements:
                treeGets >= 2
                  ? [
                      {
                        queue_id: 'qsup_resync_1',
                        seq: 1,
                        state: 'queued',
                        text: 'resync 后可见队列项',
                        controller_epoch: 2,
                        error_code: null,
                        materialized_request_id: null,
                        created_at: 100,
                        updated_at: 100,
                      },
                    ]
                  : [],
            },
          ],
          has_more: false,
          next_cursor: null,
        })
      }
      throw new Error(`unexpected request ${url}`)
    }),
  )

  const view = render(<Chat {...props} chatResync={0} />)
  const panel = await openParentTreeSnapshot(user)
  await user.click(within(panel).getByRole('treeitem', { name: new RegExp(CHAT_ROOT) }))
  expect(treeGets).toBe(1)

  // Normal chat composer send goes ONLY to /api/sessions, ZERO /supplements POST.
  await user.type(screen.getByRole('textbox', { name: '消息' }), '普通续聊消息')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(sessionPosts).toBe(1))
  expect(supplementPosts).toBe(0)

  // chatResync triggers shared Tree GET via refreshNonce and updates authoritative queue projection.
  view.rerender(<Chat {...props} chatResync={1} />)
  await waitFor(() => expect(treeGets).toBe(2))
  expect(await within(panel).findByText('resync 后可见队列项')).toBeTruthy()
  expect(supplementPosts).toBe(0)
})

// ---------------------------------------------------------------------------
// W-B1-R4a: the ninth refusal and the late read verdict handled in one React
// batch, in either order. The batch is real: both responses are delivered
// inside one act scope with no `waitFor` in between, so neither handler can
// see the other's effect through rendered state.
// ---------------------------------------------------------------------------

/**
 * `nineRefusalHeldReadFetch` for the same-batch orderings: the second a.txt
 * read is held back (`heldRead`) and so is the ninth POST's response
 * (`heldNinth`), so a test can deliver the refusal and the late verdict in
 * one React batch, in either order.
 */
function nineRefusalBatchFetch(posts: Record<string, unknown>[], digests: string[]) {
  const heldRead = deferred<Response>()
  const heldNinth = deferred<Response>()
  let aReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      // The ninth refusal's response is held back too.
      if (posts.length === REFUSAL_DIGESTS.length) return heldNinth.promise
      return json(409, { error: 'request_conflict', state: 'failed' })
    },
    {},
    {
      clw_ses_a: detailWithUncertainReferences(
        REFUSAL_DIGESTS.map((digest) => fileReference('a.txt', digest)),
      ),
      clw_ses_b: detailB,
    },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.includes('/files/read?') && url.includes('path=a.txt')) {
      aReads += 1
      if (aReads === 2) return heldRead.promise
      const digest = digests[Math.min(aReads - 1, digests.length - 1)]!
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: `CONTENT_${aReads}`, digest }),
      )
    }
    return base(input, init)
  })
  return { fetchMock, heldRead, heldNinth, readCount: () => aReads }
}

/**
 * Like `refuseNineDuringRead`, but stops after the eighth refusal: the panel
 * finished rendering the loading state (its candidate is withdrawn), so
 * nothing but `arrange`'s draft protects a.txt. `sendNinthRetry` then sends
 * the ninth retry whose response the fixture holds back. No further read
 * happens.
 */
async function refuseEightDuringRead(
  user: ReturnType<typeof userEvent.setup>,
  posts: Record<string, unknown>[],
  readCount: () => number,
  arrange: (panel: HTMLElement) => Promise<void>,
) {
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  await user.click(screen.getByRole('button', { name: '文件' }))
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await arrange(panel)
  await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  expect(readCount()).toBe(2)
  for (let index = 1; index < REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index))
    expect(posts[index - 1]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[index - 1]!)])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(readCount()).toBe(2)
  return panel
}

/** Sends the ninth retry (D9) and waits until its POST — whose response the fixture holds back — went out. */
async function sendNinthRetry(
  user: ReturnType<typeof userEvent.setup>,
  posts: Record<string, unknown>[],
  reference: ReturnType<typeof fileReference> | ReturnType<typeof diffReference>,
) {
  const ninth = REFUSAL_DIGESTS.length
  await user.click(retryControl(ninth))
  await waitFor(() => expect(posts).toHaveLength(ninth))
  expect(posts[ninth - 1]?.references).toEqual([reference])
}

const SAME_BATCH_ORDERS = [
  { label: '先第 9 次拒绝、后旧读取', refusalFirst: true },
  { label: '先旧读取、后第 9 次拒绝', refusalFirst: false },
]

const ninthRefusal = () => json(409, { error: 'request_conflict', state: 'failed' })
const lateA1 = () =>
  json(
    200,
    fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: 'CONTENT_2', digest: REFUSAL_DIGESTS[0]! }),
  )

/** D1 is stale by a Server reason or by the explicit re-read state, never fresh. */
function expectD1Stale() {
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(
    [SERVER_CONFLICT_REASON, OVERTAKEN_READ_REASON].filter((reason) => screen.queryByText(reason) !== null)
      .length,
  ).toBeGreaterThan(0)
  expect(sendButton()).toHaveProperty('disabled', true)
}

test.each(SAME_BATCH_ORDERS)(
  '面板读取中草稿不含该目标，第 9 次拒绝与迟到的旧读取在同一批次处理（$label）：放回 D1 仍失效、禁发、Enter 不新增 POST、GET 仍为 2；真正重新读取后恢复并以新请求 ID 发送',
  async ({ refusalFirst }) => {
    const user = userEvent.setup()
    const posts: Record<string, unknown>[] = []
    const { fetchMock, heldRead, heldNinth, readCount } = nineRefusalBatchFetch(posts, [
      REFUSAL_DIGESTS[0]!,
    ])
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    const panel = await refuseEightDuringRead(user, posts, readCount, async () => {})
    expect(screen.queryByRole('list', { name: '草稿引用' })).toBeNull()
    await sendNinthRetry(user, posts, fileReference('a.txt', REFUSAL_DIGESTS[8]!))
    expect(readCount()).toBe(2)

    // The ninth refusal and the late verdict (D1, refused first) are handled
    // in one batch, in the given order.
    await deliverInOneBatch(
      ...(refusalFirst
        ? [() => heldNinth.resolve(ninthRefusal()), () => heldRead.resolve(lateA1())]
        : [() => heldRead.resolve(lateA1()), () => heldNinth.resolve(ninthRefusal())]),
    )
    // Both were handled: the ninth retry completed and the panel shows the
    // late read; no further read happened.
    await waitFor(() => expect(retryControl(REFUSAL_DIGESTS.length)).toHaveProperty('disabled', false))
    expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
    expect(within(panel).getByText('CONTENT_2')).toBeTruthy()
    expect(readCount()).toBe(2)

    // Putting D1 back is still possible, and still stale: the refusal that
    // would have kept it stale was evicted by the ninth, but the read that
    // produced this digest was overtaken by exactly that eviction. Enter
    // sends nothing and no read happens.
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.type(textbox, '同批处理')
    await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
    expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
    expectD1Stale()
    await user.click(textbox)
    await user.keyboard('{Enter}')
    expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
    expect(textbox).toHaveProperty('value', '同批处理')
    expect(readCount()).toBe(2)

    // A read that starts after the refusals is the re-verification: the same
    // D1 is fresh again and sent under a new request ID.
    await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
    expect(readCount()).toBe(3)
    await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
    expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
    await user.click(sendButton())
    await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
    expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
  },
)

test.each(SAME_BATCH_ORDERS)(
  '面板读取中草稿是同目标未被拒的另一摘要，第 9 次拒绝与迟到的旧读取在同一批次处理（$label）：草稿按摘要不一致失效、「更新草稿引用」为 D1 后仍失效、禁发、Enter 不新增 POST、GET 仍为 2；真正重新读取后更新为 D1 并以新请求 ID 发送',
  async ({ refusalFirst }) => {
    const user = userEvent.setup()
    const posts: Record<string, unknown>[] = []
    const { fetchMock, heldRead, heldNinth, readCount } = nineRefusalBatchFetch(posts, [
      DIGEST_UNREFUSED,
      REFUSAL_DIGESTS[0]!,
    ])
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    // The draft carries a digest none of the nine refusals is about: the
    // target is protected (outer bound) but D1 is not (inner bound).
    const panel = await refuseEightDuringRead(user, posts, readCount, async (panel) => {
      await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
      await user.type(screen.getByRole('textbox', { name: '消息' }), '另一摘要在草稿')
    })
    expect(within(screen.getByRole('list', { name: '草稿引用' })).getByText('随消息提交')).toBeTruthy()
    expect(sendButton()).toHaveProperty('disabled', false)
    await sendNinthRetry(user, posts, fileReference('a.txt', REFUSAL_DIGESTS[8]!))
    expect(readCount()).toBe(2)

    await deliverInOneBatch(
      ...(refusalFirst
        ? [() => heldNinth.resolve(ninthRefusal()), () => heldRead.resolve(lateA1())]
        : [() => heldRead.resolve(lateA1()), () => heldNinth.resolve(ninthRefusal())]),
    )
    await waitFor(() => expect(retryControl(REFUSAL_DIGESTS.length)).toHaveProperty('disabled', false))
    expect(within(panel).getByText('CONTENT_2')).toBeTruthy()
    expect(readCount()).toBe(2)
    // The draft's own digest was never refused, yet it no longer matches
    // what the file holds.
    expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
    expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
    expect(sendButton()).toHaveProperty('disabled', true)

    // Updating the draft to D1 does not restore it: the digest comes from a
    // read the ninth refusal overtook. Enter sends nothing either.
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.click(within(panel).getByRole('button', { name: '更新草稿引用' }))
    expect(screen.queryByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeNull()
    expectD1Stale()
    await user.click(textbox)
    await user.keyboard('{Enter}')
    expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
    expect(textbox).toHaveProperty('value', '另一摘要在草稿')
    expect(readCount()).toBe(2)

    // A read that starts after the refusals is the re-verification: D1 is
    // fresh again and sent under a new request ID.
    await user.click(within(panel).getByRole('treeitem', { name: 'a.txt' }))
    expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
    expect(readCount()).toBe(3)
    await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
    expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
    await user.click(sendButton())
    await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
    expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
  },
)

test.each(SAME_BATCH_ORDERS)(
  '差异面板：刷新读取中第 9 次拒绝与迟到的旧差异读取在同一批次处理（$label）：放回 D1 仍失效、禁发、Enter 不新增 POST、差异 GET 仍为 2；真正重新读取后恢复并以新请求 ID 发送',
  async ({ refusalFirst }) => {
    const user = userEvent.setup()
    const posts: Record<string, unknown>[] = []
    const heldDiff = deferred<Response>()
    const heldNinth = deferred<Response>()
    let diffReads = 0
    const base = referenceFetchMock(
      (_init, body) => {
        posts.push(body)
        if (posts.length === REFUSAL_DIGESTS.length) return heldNinth.promise
        return json(409, { error: 'request_conflict', state: 'failed' })
      },
      {},
      {
        clw_ses_a: detailWithUncertainReferences(
          REFUSAL_DIGESTS.map((digest) => diffReference('', digest)),
        ),
        clw_ses_b: detailB,
      },
    )
    const diffBody = (digest: string) =>
      gitDiffRefBody('clw_ses_a', 7, 'unstaged', '', 'diff --git a/a.txt b/a.txt\n+A_DIFF\n', digest)
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.includes('/git/diff?')) {
        diffReads += 1
        if (diffReads === 2) return heldDiff.promise
        return json(200, diffBody(REFUSAL_DIGESTS[0]!))
      }
      return base(input, init)
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<Chat {...props} />)
    await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
    expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
    await user.click(screen.getByRole('button', { name: '差异' }))
    const panel = await screen.findByRole('complementary', { name: 'Git 差异面板' })
    expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
    await user.type(screen.getByRole('textbox', { name: '消息' }), '差异同批处理')
    // The refresh withdraws the candidate; the draft never carries the diff.
    await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
    await waitFor(() => expect(diffReads).toBe(2))
    expect(within(panel).queryByRole('button', { name: '加入草稿引用' })).toBeNull()
    for (let index = 1; index < REFUSAL_DIGESTS.length; index += 1) {
      await user.click(retryControl(index))
      await waitFor(() => expect(posts).toHaveLength(index))
      expect(posts[index - 1]?.references).toEqual([diffReference('', REFUSAL_DIGESTS[index - 1]!)])
      await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
    }
    await sendNinthRetry(user, posts, diffReference('', REFUSAL_DIGESTS[8]!))
    expect(diffReads).toBe(2)

    const lateDiff = () => json(200, diffBody(REFUSAL_DIGESTS[0]!))
    await deliverInOneBatch(
      ...(refusalFirst
        ? [() => heldNinth.resolve(ninthRefusal()), () => heldDiff.resolve(lateDiff())]
        : [() => heldDiff.resolve(lateDiff()), () => heldNinth.resolve(ninthRefusal())]),
    )
    await waitFor(() => expect(retryControl(REFUSAL_DIGESTS.length)).toHaveProperty('disabled', false))
    expect(within(panel).getByText('+A_DIFF')).toBeTruthy()
    expect(diffReads).toBe(2)
    const textbox = screen.getByRole('textbox', { name: '消息' })
    await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
    expectD1Stale()
    await user.click(textbox)
    await user.keyboard('{Enter}')
    expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
    expect(textbox).toHaveProperty('value', '差异同批处理')
    expect(diffReads).toBe(2)

    // A refresh that starts after the refusals is the re-verification.
    await user.click(within(panel).getByRole('button', { name: '刷新 Git 差异' }))
    await waitFor(() => expect(diffReads).toBe(3))
    expect(await within(panel).findByText('+A_DIFF')).toBeTruthy()
    await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
    expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
    await user.click(sendButton())
    await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
    expectFreshRequest(posts, REFUSAL_DIGESTS.length, [diffReference('', REFUSAL_DIGESTS[0]!)])
  },
)

// ---------------------------------------------------------------------------
// W-B1-R4b: the overtaken verdict must survive an observation table whose 64
// entries are all protected by other sessions' drafts, and a refusal must
// survive a refusal table in the same state.
// ---------------------------------------------------------------------------

const FILLER_SESSIONS = Array.from({ length: 8 }, (_, index) => `clw_ses_${index + 1}`)
const FILLER_FILES = Array.from({ length: 8 }, (_, index) => `f${index + 1}.txt`)
/** 64 distinct lowercase-hex digests, one per filler session and file. */
function fillerDigest(sessionId: string, path: string): string {
  const session = Number(sessionId.slice('clw_ses_'.length))
  const file = Number(path.slice(1, -'.txt'.length))
  return (session * 8 + file).toString(16).padStart(64, '0')
}
const fillerFirstMessage = (index: number) => `填充会话 ${index + 1}`

/**
 * Eight filler sessions ("填充会话 N") whose file trees hold eight readable
 * files each, every file with its own digest, plus session A with the
 * nine-refusal a.txt history. a.txt reads answer `digests` in order (the last
 * one repeats) except that the second read is held back (`heldRead`); with
 * `holdNinth` the ninth POST's response is held back too (`heldNinth`). Every
 * POST but a held ninth is a `request_conflict`, so the filler drafts can be
 * refused as well.
 */
function protectedTablesFetch(
  posts: Record<string, unknown>[],
  options: { holdNinth?: boolean; digests?: string[] } = {},
) {
  const heldRead = deferred<Response>()
  const heldNinth = deferred<Response>()
  let aReads = 0
  const details: Record<string, unknown> = Object.fromEntries(
    FILLER_SESSIONS.map((id, index) => [
      id,
      {
        session: session(id, fillerFirstMessage(index)),
        requests: [
          {
            request_id: `req_${id}_0000001`,
            session_id: id,
            text: `${fillerFirstMessage(index)}的消息`,
            state: 'accepted',
            error: null,
            created_at: 1,
            updated_at: 1,
          },
        ],
        events: [],
      },
    ]),
  )
  details.clw_ses_a = detailWithUncertainReferences(
    REFUSAL_DIGESTS.map((digest) => fileReference('a.txt', digest)),
  )
  details.clw_ses_b = detailB
  const sessions = [
    ...FILLER_SESSIONS.map((id, index) => session(id, fillerFirstMessage(index))),
    sessionA,
    sessionB,
  ]
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), 'https://localhost')
    const method = init?.method ?? 'GET'
    if (url.pathname === '/api/sessions' && method === 'GET') return json(200, { sessions })
    if (url.pathname === '/api/sessions' && method === 'POST') {
      posts.push(JSON.parse(String(init?.body)) as Record<string, unknown>)
      if (options.holdNinth && posts.length === REFUSAL_DIGESTS.length) return heldNinth.promise
      return json(409, { error: 'request_conflict', state: 'failed' })
    }
    const sessionId = url.pathname.split('/')[3] ?? ''
    if (url.pathname === `/api/sessions/${sessionId}`) return json(200, details[sessionId])
    const generation = Number(url.searchParams.get('expected_generation'))
    if (url.pathname.endsWith('/files/tree')) {
      return json(
        200,
        fileEnvelope('tree', '', sessionId, generation, {
          nodes:
            sessionId === 'clw_ses_a'
              ? [refTreeNode('a.txt')]
              : FILLER_FILES.map((path) => refTreeNode(path)),
        }),
      )
    }
    if (url.pathname.endsWith('/files/read')) {
      const path = url.searchParams.get('path') ?? ''
      if (sessionId === 'clw_ses_a' && path === 'a.txt') {
        aReads += 1
        if (aReads === 2) return heldRead.promise
        const digests = options.digests ?? [REFUSAL_DIGESTS[0]!]
        const digest = digests[Math.min(aReads - 1, digests.length - 1)]!
        return json(
          200,
          fileEnvelope('read', path, sessionId, generation, { content: `CONTENT_${aReads}`, digest }),
        )
      }
      return json(
        200,
        fileEnvelope('read', path, sessionId, generation, {
          content: `FILLER_${sessionId}_${path}`,
          size_bytes: 12,
          digest: fillerDigest(sessionId, path),
        }),
      )
    }
    throw new Error('unexpected request ' + url.toString())
  })
  return { fetchMock, heldRead, heldNinth, readCount: () => aReads }
}

/**
 * Fills both tables with 64 protected filler targets through the real UI: in
 * each filler session every file is read and added to that session's draft
 * (8 references per draft, kept); with `refuse` each draft is then submitted
 * once and refused, so its eight targets hold protected refusals too. The
 * files panel stays open across the session switches.
 */
async function fillProtectedTables(
  user: ReturnType<typeof userEvent.setup>,
  posts: Record<string, unknown>[],
  { refuse }: { refuse: boolean },
) {
  for (const [index, id] of FILLER_SESSIONS.entries()) {
    await user.click(await screen.findByRole('button', { name: new RegExp(fillerFirstMessage(index)) }))
    expect(await screen.findByText(`${fillerFirstMessage(index)}的消息`)).toBeTruthy()
    const toggle = screen.getByRole('button', { name: '文件' })
    if (toggle.getAttribute('aria-expanded') !== 'true') await user.click(toggle)
    const panel = await screen.findByRole('complementary', { name: '文件面板' })
    const tree = await within(panel).findByRole('tree', { name: '工作区文件树' })
    for (const path of FILLER_FILES) {
      fireEvent.click(within(tree).getByRole('treeitem', { name: path }))
      expect(await within(panel).findByText(`FILLER_${id}_${path}`)).toBeTruthy()
      fireEvent.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
    }
    const list = screen.getByRole('list', { name: '草稿引用' })
    expect(within(list).getAllByRole('listitem')).toHaveLength(FILLER_FILES.length)
    expect(within(list).getAllByText('随消息提交')).toHaveLength(FILLER_FILES.length)
    if (refuse) {
      await user.type(screen.getByRole('textbox', { name: '消息' }), '填充提交')
      await user.click(sendButton())
      await waitFor(() =>
        expect(within(list).getAllByText('服务端核对未通过：内容、会话绑定或连接代次与引用不一致。')).toHaveLength(
          FILLER_FILES.length,
        ),
      )
    }
  }
  expect(posts.length).toBe(refuse ? FILLER_SESSIONS.length : 0)
  // Back to session A with the nine-refusal history; the panel stays open.
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  expect(await screen.findAllByText('带旧引用的原消息')).toHaveLength(REFUSAL_DIGESTS.length)
  const panel = await screen.findByRole('complementary', { name: '文件面板' })
  return within(panel).findByRole('tree', { name: '工作区文件树' })
}

test('观察表 64 项全部受其他会话草稿保护（仅观察表满载）：读取期间同目标 9 条 Server 拒绝淘汰了 D1，迟到的旧读取放回 D1 的被超越判定不被观察表淘汰——仍失效（提示重新读取）、禁发、Enter 不新增 POST、GET 仍为 2；真正重新读取后恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, heldRead, readCount } = protectedTablesFetch(posts)
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const tree = await fillProtectedTables(user, posts, { refuse: false })

  // The W-B1-R3 orderings in session A, with the observation table full.
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  const panel = screen.getByRole('complementary', { name: '文件面板' })
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '观察表满载')
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  expect(readCount()).toBe(2)
  for (let index = 1; index <= REFUSAL_DIGESTS.length; index += 1) {
    await user.click(retryControl(index))
    await waitFor(() => expect(posts).toHaveLength(index))
    expect(posts[index - 1]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[index - 1]!)])
    await waitFor(() => expect(retryControl(index)).toHaveProperty('disabled', false))
  }
  expect(readCount()).toBe(2)

  // The overtaken verdict is stored although 64 other targets are protected
  // and would otherwise evict it at once.
  await act(async () => {
    heldRead.resolve(lateA1())
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(readCount()).toBe(2)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText(OVERTAKEN_READ_REASON)).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(sendButton()).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(REFUSAL_DIGESTS.length)
  expect(textbox).toHaveProperty('value', '观察表满载')
  expect(readCount()).toBe(2)

  // A read that starts after the refusals is the re-verification.
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(readCount()).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(REFUSAL_DIGESTS.length + 1))
  expectFreshRequest(posts, REFUSAL_DIGESTS.length, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
}, 60_000)

test('观察表与拒绝表各 64 项全部受其他会话草稿保护：读取期间一次 Server 拒绝后释放迟到的旧读取，放回 D1 仍失效、禁发、Enter 不新增 POST、GET 仍为 2；真正重新读取后恢复并以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const { fetchMock, heldRead, readCount } = protectedTablesFetch(posts)
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const tree = await fillProtectedTables(user, posts, { refuse: true })
  const refusedBefore = posts.length

  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  const panel = screen.getByRole('complementary', { name: '文件面板' })
  expect(await within(panel).findByText('CONTENT_1')).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '两表满载')
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('正在读取 a.txt…')).toBeTruthy()
  expect(readCount()).toBe(2)
  // One refusal while the read is in flight: with 64 protected targets the
  // refusal table would drop its entry at once.
  await user.click(retryControl(1))
  await waitFor(() => expect(posts).toHaveLength(refusedBefore + 1))
  expect(posts[refusedBefore]?.references).toEqual([fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
  await waitFor(() => expect(retryControl(1)).toHaveProperty('disabled', false))
  expect(readCount()).toBe(2)

  await act(async () => {
    heldRead.resolve(lateA1())
  })
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(readCount()).toBe(2)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.click(within(panel).getByRole('button', { name: '加入草稿引用' }))
  expect(screen.getByText('已加入草稿引用：文件 a.txt')).toBeTruthy()
  expectD1Stale()
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(refusedBefore + 1)
  expect(textbox).toHaveProperty('value', '两表满载')
  expect(readCount()).toBe(2)

  // A read that starts after the refusal is the re-verification.
  await user.click(within(tree).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panel).findByText('CONTENT_3')).toBeTruthy()
  expect(readCount()).toBe(3)
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  expect(within(screen.getByRole('list', { name: '草稿引用' })).queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(refusedBefore + 2))
  expectFreshRequest(posts, refusedBefore + 1, [fileReference('a.txt', REFUSAL_DIGESTS[0]!)])
}, 60_000)

test('被淘汰拒绝回溯超越已送达的判定（纯函数）：读取发起后到达、被淘汰且摘要相同的拒绝把该目标已存储的可用判定标为被超越；读取前到达的、其他摘要的、无令牌的、不可用的、已超越的与其他目标的不受影响，无变化时返回同一对象', () => {
  function target(path: string): string {
    return JSON.stringify(['clw_ses_a', 'file', path, ''])
  }
  function rejection(path: string, identity: string, readToken: number) {
    return {
      sessionId: 'clw_ses_a',
      kind: 'file' as const,
      path,
      diffScope: null,
      identity,
      reason: 'request_conflict',
      readToken,
    }
  }

  // D1 (token 0) … D8 (token 1) are refused; the ninth (D9, token 1) evicts
  // D1 — the evictions are exactly what `overtakenReferenceReads` reports.
  let previous = applyReferenceRejection({}, rejection('a.txt', 'D1', 0))
  for (const identity of ['D2', 'D3', 'D4', 'D5', 'D6', 'D7', 'D8']) {
    previous = applyReferenceRejection(previous, rejection('a.txt', identity, 1))
  }
  const ninth = rejection('a.txt', 'D9', 1)
  const next = applyReferenceRejection(previous, ninth)
  const evicted = evictedReferenceRejections(previous, next, ninth)
  expect([...evicted.keys()]).toEqual([target('a.txt')])
  expect(evicted.get(target('a.txt'))).toEqual([{ identity: 'D1', readToken: 0 }])
  expect(overtakenReferenceReads(previous, next, ninth, new Map([[target('a.txt'), { token: 1 }]]))).toEqual(
    new Set(),
  )
  // A write that changes nothing evicts nothing; the outer bound dropping
  // the whole entry just recorded counts as an eviction of that refusal.
  expect(evictedReferenceRejections(next, next, ninth).size).toBe(0)
  let full = applyReferenceRejection({}, rejection('f1.txt', 'X', 0))
  for (let index = 2; index <= MAX_REFERENCE_OBSERVATIONS; index += 1) {
    full = applyReferenceRejection(full, rejection(`f${index}.txt`, 'X', 0))
  }
  const atOnce = rejection('a.txt', 'D11', 1)
  const dropped = applyReferenceRejection(full, atOnce, new Set(Object.keys(full)))
  expect(evictedReferenceRejections(full, dropped, atOnce).get(target('a.txt'))).toEqual([
    { identity: 'D11', readToken: 1 },
  ])

  // Stored verdicts are flagged by digest. a.txt's refusals: F1 (token 0,
  // before read 1) and F2…F8 (token 1, during read 1); the ninth refusal
  // evicts F1, the tenth F2. A stored verdict of read 1 about F2 is
  // overtaken by the tenth; one about a digest no evicted refusal is about
  // is not, nor are read 2's verdict, a verdict without a token, an
  // unusable one or an already overtaken one.
  const identityOf = (digest: string) =>
    JSON.stringify([
      'file',
      'a.txt',
      '',
      '',
      digest,
      'alice',
      'clw_ses_a',
      'env_laptop_alice',
      'opencode-work',
      'alice',
      7,
      '/work/project',
    ])
  const refused = (digest: string, readToken: number) => ({
    sessionId: 'clw_ses_a',
    kind: 'file' as const,
    path: 'a.txt',
    diffScope: null,
    identity: identityOf(digest),
    reason: 'request_conflict',
    readToken,
  })
  const [f1, f2, f3, f4, f5, f6, f7, f8, f9] = REFUSAL_DIGESTS as [string, ...string[]]
  let table = applyReferenceRejection({}, refused(f1!, 0))
  for (const digest of [f2!, f3!, f4!, f5!, f6!, f7!, f8!]) {
    table = applyReferenceRejection(table, refused(digest, 1))
  }
  const ninthRecord = refused(f9!, 1)
  const afterNinth = applyReferenceRejection(table, ninthRecord)
  const evictedNinth = evictedReferenceRejections(table, afterNinth, ninthRecord)
  expect(evictedNinth.get(target('a.txt'))).toEqual([{ identity: identityOf(f1!), readToken: 0 }])
  const tenthRecord = refused(DIGEST_UNREFUSED, 1)
  const afterTenth = applyReferenceRejection(afterNinth, tenthRecord)
  const evictedTenth = evictedReferenceRejections(afterNinth, afterTenth, tenthRecord)
  expect(evictedTenth.get(target('a.txt'))).toEqual([{ identity: identityOf(f2!), readToken: 1 }])

  const about = (
    path: string,
    digest: string,
    readToken?: number,
  ): Extract<ReferenceObservation, { status: 'usable' }> => ({
    sessionId: 'clw_ses_a',
    kind: 'file',
    path,
    diffScope: null,
    status: 'usable',
    digest,
    ...(readToken === undefined ? {} : { readToken }),
  })
  const observations: Record<string, ReferenceObservation> = {
    // About F3, which no eviction took: untouched.
    [target('a.txt')]: about('a.txt', f3!, 1),
    // Another target's verdict about the evicted F2 at the same token.
    [target('b.txt')]: about('b.txt', f2!, 1),
    // Without a token, already overtaken (about F2), and unusable.
    [target('e.txt')]: about('e.txt', f2!),
    [target('g.txt')]: { ...about('g.txt', f2!, 1), overtaken: true },
    [target('h.txt')]: {
      sessionId: 'clw_ses_a',
      kind: 'file',
      path: 'h.txt',
      diffScope: null,
      status: 'unusable',
      reason: 'permission_denied',
    },
  }
  // Neither eviction changes this table: the ninth's (token 0) predates
  // read 1 and the tenth's digest is not what a.txt's verdict is about.
  expect(overtakeReferenceObservations(observations, evictedNinth)).toBe(observations)
  expect(overtakeReferenceObservations(observations, evictedTenth)).toBe(observations)
  // With a.txt's verdict about F2, that one entry is flagged in place.
  const aboutF2: Record<string, ReferenceObservation> = {
    ...observations,
    [target('a.txt')]: about('a.txt', f2!, 1),
  }
  const overtaken = overtakeReferenceObservations(aboutF2, evictedTenth)
  expect(overtaken).not.toBe(aboutF2)
  expect(overtaken[target('a.txt')]).toEqual({ ...about('a.txt', f2!, 1), overtaken: true })
  for (const path of ['b.txt', 'e.txt', 'g.txt', 'h.txt']) {
    expect(overtaken[target(path)]).toBe(aboutF2[target(path)])
  }
  // Already overtaken stays as is (same object), as does an empty eviction.
  expect(overtakeReferenceObservations(overtaken, evictedTenth)).toBe(overtaken)
  expect(overtakeReferenceObservations(aboutF2, new Map())).toBe(aboutF2)
})

// ---------------------------------------------------------------------------
// S8-R4: a restorable submission keeps its protection when another session
// fills the observation table.
// ---------------------------------------------------------------------------

test('移除草稿引用后切换到其他会话观察 64 个目标，「恢复上次提交文本」仍可一键放回的引用不丢失失效判定：恢复后仍按面板判定失效、重试禁用且 Enter 不发请求；更新为面板当前摘要后以新请求 ID 发送', async () => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const others = Array.from({ length: MAX_REFERENCE_OBSERVATIONS }, (_, index) => `f${index + 1}.txt`)
  let aReads = 0
  const base = referenceFetchMock(
    (_init, body) => {
      posts.push(body)
      // The draft's own submission comes back uncertain.
      return posts.length === 1
        ? json(409, { error: 'request_timeout', state: 'uncertain' })
        : json(202, { session: sessionA, request: {} })
    },
    {},
    { clw_ses_a: detailA, clw_ses_b: detailB },
  )
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), 'https://localhost')
    const sessionId = url.pathname.split('/')[3] ?? ''
    if (url.pathname.endsWith('/files/tree')) {
      return json(
        200,
        fileEnvelope('tree', '', sessionId, 7, {
          nodes:
            sessionId === 'clw_ses_b'
              ? others.map((path) => ({ ...refTreeNode(path), readable: false, error: 'permission_denied' }))
              : [refTreeNode('a.txt'), refTreeNode('b.txt')],
        }),
      )
    }
    if (url.pathname.endsWith('/files/read') && url.searchParams.get('path') === 'a.txt') {
      aReads += 1
      const digest = aReads === 1 ? DIGEST_B : DIGEST_C
      return json(
        200,
        fileEnvelope('read', 'a.txt', 'clw_ses_a', 7, { content: `CONTENT_${aReads}`, digest }),
      )
    }
    return base(input, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panelA = await openSessionAWithFiles(user)
  await user.click(await within(panelA).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panelA).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '不确定的提交')
  await user.click(sendButton())
  expect(await screen.findByRole('button', { name: '重试提交' })).toBeTruthy()
  expect(posts[0]?.references).toEqual([fileReference('a.txt', DIGEST_B)])

  // The file changes: the panel's D_C makes the draft's D_B stale, and the
  // user drops the reference; the one-click restore remains.
  await user.click(within(panelA).getByRole('treeitem', { name: 'a.txt' }))
  expect(await within(panelA).findByText('CONTENT_2')).toBeTruthy()
  expect(await screen.findByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  expect(screen.getByRole('button', { name: '恢复上次提交文本' })).toBeTruthy()

  // Session B observes 64 other targets: the observation table overflows
  // while session A's restorable reference is not the active composer's.
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  const panelB = await screen.findByRole('complementary', { name: '文件面板' })
  const treeB = await within(panelB).findByRole('tree', { name: '工作区文件树' })
  observeDeniedFiles(treeB, others)
  await waitFor(() => expect(within(panelB).getByRole('alert').textContent).toContain('没有权限读取该项'))

  // Back in session A, restoring the submission puts D_B back: still stale
  // by the panel verdict that was kept for it, the retry disabled, Enter
  // sends nothing.
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  await user.click(screen.getByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '不确定的提交')
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(screen.queryByText(SERVER_CONFLICT_REASON)).toBeNull()
  expect(screen.getByRole('button', { name: '重试提交' })).toHaveProperty('disabled', true)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(1)

  // Updating to the panel's D_C is a draft change under a new request ID.
  const reopened = await screen.findByRole('complementary', { name: '文件面板' })
  await user.click(await within(reopened).findByRole('treeitem', { name: 'a.txt' }))
  expect(await within(reopened).findByText('CONTENT_3')).toBeTruthy()
  await user.click(within(reopened).getByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await waitFor(() => expect(sendButton()).toHaveProperty('disabled', false))
  await user.click(sendButton())
  await waitFor(() => expect(posts).toHaveLength(2))
  expectFreshRequest(posts, 1, [fileReference('a.txt', DIGEST_C)])
}, 30_000)

test('回到前台后，调用树等会话与控制权均核对完才允许操作', async () => {
  const user = userEvent.setup()
  const auth = deferred<boolean>()
  const tree = deferred<Response>()
  const page = chatDelegationPage(sessionA.id, CHAT_ROOT, sessionB.id)
  page.roots[0]!.controller_id = 'account:1'
  let treeReads = 0
  const writes: string[] = []
  vi.stubGlobal('fetch', async (input: string, init?: RequestInit) => {
    if (init?.method === 'POST') writes.push(input)
    if (input === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (input === '/api/sessions/clw_ses_a') return json(200, detailA)
    if (input.includes('/events?')) return json(200, { events: [], latest_seq: 4, last_seq: 0 })
    if (input.includes('/delegations?')) return ++treeReads === 1 ? json(200, page) : tree.promise
    throw new Error(input)
  })
  render(<Chat {...props} revalidate={() => auth.promise} />)
  const panel = await openParentTreeSnapshot(user)
  await user.click(within(panel).getByRole('treeitem', { name: new RegExp(CHAT_ROOT) }))
  await user.type(within(panel).getByLabelText('补充到下一轮'), '保留补充')
  const takeover = within(panel).getByRole('button', { name: /接管控制权/ })
  const cancel = within(panel).getByRole('button', { name: /取消控制/ })
  expect(takeover).toHaveProperty('disabled', false)
  expect(cancel).toHaveProperty('disabled', false)
  act(() => window.dispatchEvent(new Event('pagehide')))
  act(() => document.dispatchEvent(new Event('visibilitychange')))
  expect(takeover).toHaveProperty('disabled', true)
  expect(cancel).toHaveProperty('disabled', true)
  expect(treeReads).toBe(1)
  await act(async () => auth.resolve(true))
  expect(treeReads).toBe(2)
  expect(takeover).toHaveProperty('disabled', true)
  expect(cancel).toHaveProperty('disabled', true)
  await act(async () => tree.resolve(json(200, page)))
  expect(takeover).toHaveProperty('disabled', false)
  expect(cancel).toHaveProperty('disabled', false)
  expect(within(panel).getByLabelText('补充到下一轮')).toHaveProperty('value', '保留补充')
  expect(writes).toEqual([])
})

function activity(session_id: string, phase: string) {
  const pending = phase === 'waiting'
    ? [{ kind: 'question', interaction_id: 'q' }, { kind: 'permission', interaction_id: 'p' }]
    : []
  return { session_id, phase, updated_at: 2, needs_verification: false, processing_count: 0, pending }
}

test('activity_group_counts：十个会话按状态计数，待核对优先，离线和处理中独立展示', async () => {
  const phases = ['waiting', 'running', 'running', 'completed', 'failed', 'interrupted', 'unknown', 'idle', 'waiting', 'unknown']
  const sessions = phases.map((_, i) => ({
    ...session('task_' + i, '任务' + i),
    organization: { title: null, pinned: i === 2 || i === 8, archived: [0, 2, 8].includes(i), revision: 1 },
  }))
  sessions[2]!.environment_id = 'offline'
  sessions.reverse()
  const items = phases.map((phase, i) => activity('task_' + i, phase))
  items[8]!.needs_verification = true
  items[8]!.updated_at = 3
  items[1]!.processing_count = 2
  vi.stubGlobal('fetch', async (url: string) =>
    json(200, url === '/api/session-activity' ? { items } : { sessions }))
  render(<Chat {...props} environments={[...environments, { ...environments[0]!, id: 'offline', status: 'offline' }]} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  const groups = await nav.findByRole('combobox', { name: '任务状态' })
  await waitFor(() => expect(within(groups).getAllByRole('option').map((o) => o.textContent)).toEqual([
    '全部状态 · 10', '待核对 · 1', '等待处理 · 1', '运行中 · 2', '已结束 · 2', '异常 · 1', '空闲 · 1', '未知 · 2', '未核对 · 0',
  ]))
  expect(nav.getAllByRole('button', { name: /归档会话/ })).toHaveLength(2)
  expect(nav.getByRole('button', { name: /任务1.*运行中.*处理中 2/ })).toBeTruthy()
  expect(nav.getByRole('button', { name: /任务2.*运行中.*离线/ })).toBeTruthy()
  expect(nav.getByRole('button', { name: /任务5.*已中断/ })).toBeTruthy()
  expect(nav.getByRole('button', { name: /任务8.*待核对/ })).toBeTruthy()
  const order = () => nav.getAllByRole('listitem').map((row) => within(row).getByText(/^task_/).textContent)
  expect(order()).toEqual(['task_8', 'task_2', 'task_0', 'task_1', 'task_3', 'task_4', 'task_5', 'task_6', 'task_7', 'task_9'])
  const inbox = within(nav.getByRole('region', { name: '集中待办' }))
  expect(inbox.getByText('待办 4')).toBeTruthy()
  expect(inbox.getAllByText(/^task_/).map((el) => el.textContent)).toEqual(['task_8', 'task_8', 'task_0', 'task_0'])
  await userEvent.selectOptions(groups, 'running')
  expect(order()).toEqual(['task_2', 'task_1'])
})

test('stale_refresh_ignored：同一次读取中的多条事件合并补查，失效结果不闪现', async () => {
  const old = deferred<Response>()
  const fresh = deferred<Response>()
  let reads = 0
  vi.stubGlobal('fetch', async (url: string) => url === '/api/sessions'
    ? json(200, { sessions: [sessionA] }) : ++reads === 1 ? old.promise : fresh.promise)
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  expect(await nav.findByText('正在加载任务状态…')).toBeTruthy()
  for (const seq of [1, 2, 3]) {
    const data = { type: 'chat_event', session_id: sessionA.id, request_id: 'req_a', seq, event: { kind: 'delta' } }
    view.rerender(<Chat {...props} chatEvents={[{ nonce: seq, data }]} />)
  }
  expect(reads).toBe(1)
  await act(async () => old.resolve(json(200, { items: [activity(sessionA.id, 'completed')] })))
  expect(reads).toBe(2)
  expect(nav.queryByRole('button', { name: /已结束/ })).toBeNull()
  expect(nav.getByText(/已过期/)).toBeTruthy()
  await act(async () => fresh.resolve(json(200, { items: [activity(sessionA.id, 'running')] })))
  expect(nav.getByRole('button', { name: /会话甲.*运行中/ })).toBeTruthy()
  expect(nav.queryByText(/已过期/)).toBeNull()
})

test('filter_preserves_draft：状态计数与其他条件取交集，隐藏当前会话和清空筛选均保留草稿', async () => {
  const user = userEvent.setup()
  const sessions = [sessionA, sessionB, session('c', '其他任务')]
  const items = sessions.map((s) => activity(s.id, s === sessionA ? 'completed' : 'running'))
  vi.stubGlobal('fetch', async (url: string) => json(200,
    url === '/api/sessions' ? { sessions } : url === '/api/session-activity' ? { items } : detailA))
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  await user.click(await nav.findByRole('button', { name: /会话甲的问题/ }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '保留内容')
  await user.type(nav.getByRole('searchbox'), '问题')
  const groups = nav.getByRole('combobox', { name: '任务状态' })
  await user.selectOptions(groups, nav.getByRole('option', { name: '运行中 · 1' }))
  expect(nav.getByText('匹配 1 条会话')).toBeTruthy()
  expect(nav.queryByText('会话甲的问题')).toBeNull()
  expect(nav.getByText('会话乙的问题')).toBeTruthy()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '保留内容')
  await user.click(nav.getByRole('button', { name: '清空筛选' }))
  expect(nav.getAllByRole('listitem')).toHaveLength(3)
  expect(nav.getByRole('button', { current: 'page' }).textContent).toContain('会话甲的问题')
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '保留内容')
})

test('reconnect_refreshes_once：先复核登录，重连只补查一次，旧请求失效', async () => {
  const gate = deferred<boolean>()
  const old = deferred<Response>()
  const signals: AbortSignal[] = []
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    signals.push(init.signal!)
    if (signals.length === 1) return old.promise
    return json(200, { items: [activity(sessionA.id, 'running')] })
  })
  const revalidate = () => gate.promise
  const view = render(<Chat {...props} revalidate={revalidate} />)
  await screen.findByText('会话甲的问题')
  view.rerender(<Chat {...props} revalidate={revalidate} connection="reconnecting" />)
  expect(signals[0]?.aborted).toBe(true)
  expect(screen.getByText(/任务状态已过期/)).toBeTruthy()
  view.rerender(<Chat {...props} revalidate={revalidate} />)
  expect(signals).toHaveLength(1)
  await act(async () => gate.resolve(true))
  await act(async () => old.resolve(json(200, { items: [activity(sessionA.id, 'failed')] })))
  expect(signals).toHaveLength(2)
  expect(screen.getByRole('button', { name: /会话甲.*运行中/ })).toBeTruthy()
})

test('摘要新增多个 ID 只补查一次目录，部分匹配时保留当前会话并提示过期', async () => {
  const user = userEvent.setup()
  let lists = 0
  let reads = 0
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return json(200, { sessions: ++lists === 1 ? [sessionA] : [sessionB] })
    if (url !== '/api/session-activity') return json(200, detailA)
    const items = [activity(sessionA.id, 'completed')]
    if (++reads > 1) items.push(activity(sessionB.id, 'running'), activity('not_matched', 'idle'))
    return json(200, { items })
  })
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  await user.click(await nav.findByRole('button', { name: /会话甲的问题/ }))
  await screen.findByText('甲的中文回答')
  view.rerender(<Chat {...props} chatResync={1} />)
  expect(await nav.findByRole('button', { name: /会话乙.*运行中/ })).toBeTruthy()
  expect(nav.getByText(/已过期/)).toBeTruthy()
  expect(nav.getByRole('button', { current: 'page' }).textContent).toContain('会话甲的问题')
  expect(lists).toBe(2)
  expect(reads).toBe(2)
})

test('前台每 15 秒补查，目录连通性改变立即刷新，停留后台不轮询', async () => {
  vi.useFakeTimers()
  try {
    let reads = 0
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
      reads++
      return json(200, { items: [activity(sessionA.id, 'running')] })
    })
    const revalidate = async () => true
    const view = render(<Chat {...props} revalidate={revalidate} />)
    await act(async () => vi.advanceTimersByTimeAsync(14_999))
    expect(reads).toBe(1)
    await act(async () => vi.advanceTimersByTimeAsync(1))
    expect(reads).toBe(2)
    await act(async () => view.rerender(
      <Chat {...props} revalidate={revalidate} environments={[{ ...environments[0]!, status: 'offline' }]} />,
    ))
    expect(reads).toBe(3)
    act(() => { window.dispatchEvent(new Event('pagehide')) })
    await act(async () => vi.advanceTimersByTimeAsync(45_000))
    expect(reads).toBe(3)
    await act(async () => { window.dispatchEvent(new Event('pageshow')) })
    expect(reads).toBe(4)
  } finally {
    vi.useRealTimers()
  }
})

test('无效子待办或读取失败时不展示为最新，重试后缺少摘要的会话显示未核对', async () => {
  const invalid = { ...activity(sessionA.id, 'waiting'),
    pending: [{ kind: 'question', interaction_id: 'q', parent_session_id: 'p', delegation_id: 'd' }] }
  const responses = [json(200, { items: [invalid] }), json(500, {}), json(200, { items: [] })]
  vi.stubGlobal('fetch', async (url: string) => url === '/api/sessions'
    ? json(200, { sessions: [sessionA] }) : responses.shift())
  render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  for (let i = 0; i < 2; i++) {
    expect(await nav.findByText(/任务状态加载失败/)).toBeTruthy()
    expect(nav.queryByRole('button', { name: /会话甲.*等待处理/ })).toBeNull()
    await userEvent.click(nav.getByRole('button', { name: '重试任务状态' }))
  }
  expect(nav.queryByText(/任务状态加载失败/)).toBeNull()
  expect(nav.getByRole('button', { name: /会话甲.*未核对/ })).toBeTruthy()
})

test('提交新会话后即使还没有实时事件，也会补查任务状态', async () => {
  const user = userEvent.setup()
  let submitted = false
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    if (init.method === 'POST') {
      submitted = true
      return json(202, { session: sessionA, request: detailA.requests[0] })
    }
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url === '/api/session-activity') {
      return json(200, { items: submitted ? [activity(sessionA.id, 'unknown')] : [] })
    }
    return json(200, detailA)
  })
  render(<Chat {...props} />)
  await screen.findByText('暂无会话')
  await user.type(screen.getByRole('textbox', { name: '消息' }), '会话甲的问题')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByRole('button', { name: /会话甲的问题.*未知/ })).toBeTruthy()
})

test('目录补查失败时已加载的任务仍可导航，下一次真实刷新再试', async () => {
  let lists = 0
  const items = [activity(sessionA.id, 'running'), activity(sessionB.id, 'unknown')]
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/session-activity') return json(200, { items })
    if (++lists === 2) throw new Error('offline')
    return json(200, { sessions: lists === 1 ? [sessionA] : [sessionA, sessionB] })
  })
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  expect(await nav.findByText(/补查失败/)).toBeTruthy()
  expect(nav.getByRole('button', { name: /会话甲.*运行中/ })).toBeTruthy()
  expect(lists).toBe(2)
  view.rerender(<Chat {...props} chatResync={1} />)
  expect(await nav.findByRole('button', { name: /会话乙.*未知/ })).toBeTruthy()
  expect(nav.queryByText(/已过期/)).toBeNull()
  expect(lists).toBe(3)
})

test('新登录不沿用活动快照，忽略旧账号迟到的响应，只处理本次登录的 401', async () => {
  const old = deferred<Response>()
  const current = deferred<Response>()
  const expire = vi.fn()
  let reads = 0
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return json(200, { sessions: [sessionA] })
    if (++reads === 1) return json(200, { items: [activity(sessionA.id, 'running')] })
    return reads === 2 ? old.promise : current.promise
  })
  const first = render(<Chat {...props} onSessionExpired={expire} />)
  await screen.findByRole('button', { name: /会话甲.*运行中/ })
  first.rerender(<Chat {...props} onSessionExpired={expire} chatResync={1} />)
  first.unmount()
  render(<Chat {...props} onSessionExpired={expire} />)
  await screen.findByRole('button', { name: /会话甲.*未核对/ })
  await act(async () => old.resolve(json(200, { items: [activity(sessionA.id, 'completed')] })))
  expect(screen.getByRole('button', { name: /会话甲.*未核对/ })).toBeTruthy()
  expect(expire).not.toHaveBeenCalled()
  await act(async () => current.resolve(json(401, {})))
  expect(expire).toHaveBeenCalledTimes(1)
})

test('迟到的常规目录不清除补查后选中的会话与草稿，下一次权威读取仍可移除会话', async () => {
  const old = deferred<Response>()
  const user = userEvent.setup()
  let lists = 0
  let activities = 0
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') {
      if (++lists === 2) return old.promise
      return json(200, { sessions: lists === 3 ? [sessionA, sessionB] : [sessionA] })
    }
    if (url === '/api/session-activity') {
      const items = [activity(sessionA.id, 'running')]
      if (++activities === 2) items.push(activity(sessionB.id, 'completed'))
      return json(200, { items })
    }
    return json(200, detailB)
  })
  const view = render(<Chat {...props} />)
  const nav = within(screen.getByRole('complementary', { name: '会话导航' }))
  const reconnect = () => {
    view.rerender(<Chat {...props} connection="reconnecting" />)
    view.rerender(<Chat {...props} />)
  }
  await nav.findByText('会话甲的问题')
  reconnect()
  await user.click(await nav.findByRole('button', { name: /会话乙.*已结束/ }))
  await screen.findByText('乙的中文回答')
  await user.type(screen.getByRole('textbox', { name: '消息' }), '乙的草稿')
  await act(async () => old.resolve(json(200, { sessions: [sessionA] })))
  expect(nav.getByRole('button', { current: 'page' }).textContent).toContain('会话乙的问题')
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '乙的草稿')
  expect(lists).toBe(3)
  reconnect()
  await waitFor(() => expect(nav.queryByText('会话乙的问题')).toBeNull())
  expect(nav.queryByRole('button', { current: 'page' })).toBeNull()
  expect(lists).toBe(4)
})

test('stale_diff_keeps_draft：拒绝后保留原稿、整项差异核对和范围，重新读取前不能再确认', async () => {
  mockDialog()
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  vi.stubGlobal('fetch', referenceFetchMock((_init, body) => {
    posts.push(body)
    return json(409, { error: 'request_conflict', state: 'failed' })
  }))
  render(<Chat {...props} />)
  await user.click(await screen.findByRole('button', { name: /会话甲的问题/ }))
  await user.click(await screen.findByRole('button', { name: '差异' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '解释改动')
  const preview = await screen.findByRole('button', { name: '预览片段消息' })
  fireEvent.change(screen.getByLabelText('起始行'), { target: { value: '2' } })
  fireEvent.change(screen.getByLabelText('结束行'), { target: { value: '2' } })
  await user.click(preview)
  await user.click(screen.getByRole('button', { name: '确认发送' }))
  expect(posts[0]?.text).toBe('解释改动\n\n{"device":"laptop","path":"","start_line":2,"end_line":2,"kind":"diff","copy":false}\n+A_DIFF\n')
  expect(posts[0]?.references).toEqual([diffReference('', DIGEST_D)])
  expect(await screen.findByText(/消息未提交/)).toBeTruthy()
  expect(textbox).toHaveProperty('value', '解释改动')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', true)
  await user.click(screen.getByRole('button', { name: /移除引用/ }))
  await user.click(preview)
  expect(screen.getByRole('dialog').textContent).toContain('重新读取')
  expect(screen.queryByRole('button', { name: '确认发送' })).toBeNull()
  expect(posts).toHaveLength(1)
})

test('changed_target_invalidates_confirmation：草稿、范围、目标和离线变化使旧确认永久失效，切回不复活', async () => {
  mockDialog()
  const user = userEvent.setup()
  const post = vi.fn()
  vi.stubGlobal('fetch', referenceFetchMock(post, { reads: { 'a.txt': { content: 'first\nsecond' } } }))
  const view = render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '草稿')
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  const preview = await within(panel).findByRole('button', { name: '预览片段消息' })
  const confirm = () => screen.queryByRole('button', { name: '确认发送' })
  const cancel = () => user.click(screen.getByRole('button', { name: '取消发送' }))
  await user.click(preview)
  fireEvent.change(textbox, { target: { value: '另一条' } })
  fireEvent.change(textbox, { target: { value: '草稿' } })
  expect(confirm()).toBeNull()
  await cancel()
  await user.click(preview)
  fireEvent.change(screen.getByLabelText('结束行'), { target: { value: '2' } })
  fireEvent.change(screen.getByLabelText('结束行'), { target: { value: '1' } })
  expect(confirm()).toBeNull()
  await cancel()
  await user.click(preview)
  view.rerender(<Chat {...props} environments={[{ ...environments[0]!, status: 'offline' }]} />)
  expect(confirm()).toBeNull()
  view.rerender(<Chat {...props} />)
  expect(confirm()).toBeNull()
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  await user.click(await within(panel).findByRole('button', { name: '预览片段消息' }))
  expect(confirm()).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  expect(confirm()).toBeNull()
  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  expect(confirm()).toBeNull()
  expect(textbox).toHaveProperty('value', '草稿')
  expect(post).not.toHaveBeenCalled()
})

test('copy_requires_confirmation：跨会话仅在再次确认后交回文字，标明来源和无法核对版本', async () => {
  mockDialog()
  const user = userEvent.setup()
  const send = vi.fn()
  const input = {
    draft: { text: '原问题', version: 3 },
    target: { sessionId: 'parent', device: 'laptop', systemAccount: 'alice', environmentId: 'parent-env', instanceId: 'parent-agent', generation: 3 },
    selection: {
      device: 'desktop', startLine: 2, endLine: 2,
      source: {
        path: 'a.txt', status: 'ready', complete: true, truncated: false, contentKind: 'text',
        content: 'hidden\nselected', digest: DIGEST_A, binding: { ...refBinding('child'), environment_id: 'child-env' },
      },
    },
  } as const
  const view = render(<ExcerptConfirmation input={input} cancel={() => view.unmount()} send={send} />)
  expect(screen.getByText(/文本副本.*无法.*核对/)).toBeTruthy()
  expect(screen.getByText(/desktop.*a.txt.*2–2/)).toBeTruthy()
  expect(screen.getByText(/laptop.*alice.*parent/)).toBeTruthy()
  expect(send).not.toHaveBeenCalled()
  await user.click(screen.getByRole('button', { name: '确认发送' }))
  expect(send.mock.calls).toEqual([['原问题\n\n{"device":"desktop","path":"a.txt","start_line":2,"end_line":2,"kind":"file","copy":true}\nselected']])
})

test('excerpt_retry：丢响应后重新确认相同正文和引用复用原请求，编辑后使用新请求，迟到成功不清掉新草稿', async () => {
  mockDialog()
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const late = deferred<Response>()
  vi.stubGlobal('fetch', referenceFetchMock((_init, body) => {
    posts.push(body)
    if (posts.length < 4) throw new Error('offline')
    return late.promise
  }))
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '提问')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  const submit = async () => {
    await user.click(await within(panel).findByRole('button', { name: '预览片段消息' }))
    await user.click(screen.getByRole('button', { name: '确认发送' }))
  }
  await submit()
  expect(await screen.findByText(/提交结果不确定/)).toBeTruthy()
  expect(posts).toHaveLength(2)
  expect(posts[0]?.request_id).not.toBe(posts[1]?.request_id)
  await submit()
  expect(posts[2]).toEqual(posts[1])
  await user.type(textbox, '新')
  await submit()
  expect(posts[3]?.request_id).not.toBe(posts[2]?.request_id)
  await user.type(textbox, '编辑')
  await act(async () => late.resolve(json(202, { session: sessionA, request: {} })))
  expect(textbox).toHaveProperty('value', '提问新编辑')
  expect(posts).toHaveLength(4)
})

test('excerpt_limit：6001 字节不截断，缩选后 6000 字节可发送，原料仍只在浏览器里', async () => {
  mockDialog()
  const user = userEvent.setup()
  const label = '\n\n{"device":"laptop","path":"a.txt","start_line":1,"end_line":1,"kind":"file","copy":false}\n'
  const line = '片'.repeat(1900) + 'x'.repeat(6000 - label.length - 5701) + '\n'
  const posts: Record<string, unknown>[] = []
  vi.stubGlobal('fetch', referenceFetchMock((_init, body) => { posts.push(body) }, {
    reads: { 'a.txt': { content: line + 'z' } },
  }))
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  const preview = await within(panel).findByRole('button', { name: '预览片段消息' })
  const end = within(panel).getByLabelText('结束行')
  expect(end).toHaveProperty('max', '2')
  fireEvent.change(end, { target: { value: '2' } })
  await user.click(preview)
  expect(screen.getByRole('dialog').textContent).toContain('超过 6000 字节')
  expect(screen.queryByRole('button', { name: '确认发送' })).toBeNull()
  await user.click(screen.getByRole('button', { name: '取消发送' }))
  expect(posts).toHaveLength(0)
  fireEvent.change(end, { target: { value: '1' } })
  await user.click(preview)
  await user.click(screen.getByRole('button', { name: '确认发送' }))
  expect(posts[0]?.text).toBe(label + line)
  expect(posts).toHaveLength(1)
})

test('excerpt_preview_lines：文件空行、CRLF、末尾换行及差异都从预览第 1 行定位，正文不含行号', async () => {
  mockDialog()
  const user = userEvent.setup()
  const content = 'before\r\n\nselected\n'
  const post = vi.fn()
  vi.stubGlobal('fetch', referenceFetchMock(post, { reads: { 'a.txt': { content } } }))
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  await user.click(await within(panel).findByRole('treeitem', { name: 'a.txt' }))
  const file = await screen.findByRole('region', { name: '文件内容：a.txt' })
  expect(file.textContent).toBe(content)
  expect(screen.getByRole('spinbutton', { name: '起始行', description: /预览行号.*3 行/ })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '差异' }))
  const diff = await screen.findByRole('region', { name: '差异内容：全部改动' })
  expect(diff.textContent).toBe('diff --git a/a.txt b/a.txt\n+A_DIFF\n')
  expect(screen.getByRole('spinbutton', { name: '结束行', description: /预览行号.*2 行.*补丁/ })).toBeTruthy()
  expect(post).not.toHaveBeenCalled()
})

test.each([
  ['分步，容量内', 63, 'late'],
  ['分步，容量溢出', 64, 'late'],
  ['同批，先写判定', 64, 'read-first'],
  ['同批，先收到提交结果', 64, 'post-first'],
  ['仅恢复记录', 64, 'retry'],
  ['仅草稿', 64, 'draft'],
] as const)('引用容量保护：%s，旧版本不能再次发送，更新后使用新请求 ID', async (_, count, order) => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const pending = deferred<Response>()
  const lastRead = deferred<Response>()
  const { fetchMock, reads } = scriptedReferenceFetch((_init, body) => {
    posts.push(body)
    if (posts.length === 1 && order !== 'draft') return pending.promise
  }, undefined, [DIGEST_A, DIGEST_C])
  const denied = Array.from({ length: count - 2 }, (_, i) => ({
    ...refTreeNode(`denied-${i}.txt`), readable: false, error: 'permission_denied',
  }))
  vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), 'https://localhost')
    if (url.pathname === '/api/session-activity') return json(200, { items: [] })
    if (url.pathname.endsWith('/clw_ses_b/files/tree')) {
      return json(200, fileEnvelope('tree', '', 'clw_ses_b', 7, {
        nodes: [refTreeNode('b.txt'), ...denied, refTreeNode('last.txt')],
      }))
    }
    if (url.pathname.endsWith('/clw_ses_b/files/read') && url.searchParams.get('path') === 'last.txt') {
      return lastRead.promise
    }
    return fetchMock(input, init)
  })
  render(<Chat {...props} />)
  const panelA = await openSessionAWithFiles(user)
  const fileA = await within(panelA).findByRole('treeitem', { name: 'a.txt' })
  await user.click(fileA)
  await user.click(await within(panelA).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '保留已提交的引用')
  const settle = () => pending.resolve(json(409, { error: 'request_timeout', state: 'uncertain' }))
  if (order !== 'draft') {
    await user.click(sendButton())
    expect(posts).toHaveLength(1)
    expectFreshRequest(posts, 0, [fileReference('a.txt', DIGEST_A)])
  }
  await user.click(fileA)
  expect(await screen.findByText('已失效 · 内容已变化')).toBeTruthy()
  if (order !== 'draft') {
    await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
    if (order === 'retry') {
      settle()
      expect(await screen.findByRole('button', { name: '恢复上次提交文本' })).toBeTruthy()
    }
  }

  // Replace the panel target with a completed read, then overflow the table.
  await user.click(screen.getByRole('button', { name: /会话乙的问题/ }))
  const tree = await screen.findByRole('tree', { name: '工作区文件树' })
  await user.click(await within(tree).findByRole('treeitem', { name: 'b.txt' }))
  expect(await screen.findByText('CONTENT_OF_b.txt')).toBeTruthy()
  observeDeniedFiles(tree, denied.map(({ path }) => path))
  expect(screen.getByText(denied.at(-1)!.path, { selector: 'code' })).toBeTruthy()
  await user.click(within(tree).getByRole('treeitem', { name: 'last.txt' }))
  const observe = () => lastRead.resolve(json(200, fileEnvelope('read', 'last.txt', 'clw_ses_b', 7, {
    content: 'LAST_TARGET', digest: DIGEST_D,
  })))
  if (order === 'post-first') await deliverInOneBatch(settle, observe)
  else if (order === 'read-first') await deliverInOneBatch(observe, settle)
  else {
    observe()
    expect(await screen.findByText('LAST_TARGET')).toBeTruthy()
    if (order === 'late') await deliverInOneBatch(settle)
  }
  expect(screen.getByText('LAST_TARGET')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /会话甲的问题/ }))
  if (order !== 'draft') await user.click(await screen.findByRole('button', { name: '恢复上次提交文本' }))
  expect(textbox).toHaveProperty('value', '保留已提交的引用')
  const action = screen.getByRole('button', { name: order === 'draft' ? '发送' : '重试提交' })
  const previous = order === 'draft' ? 0 : 1
  await user.click(action)
  expect(posts).toHaveLength(previous)
  await user.click(textbox)
  await user.keyboard('{Enter}')
  expect(posts).toHaveLength(previous)
  expect(action).toHaveProperty('disabled', true)
  expect(screen.getByText('已失效 · 内容已变化')).toBeTruthy()
  expect(screen.getByText('文件或差异内容已变化，与加入草稿时的摘要不一致。')).toBeTruthy()
  expect(reads).toEqual([DIGEST_A, DIGEST_C])

  await user.click(await screen.findByRole('treeitem', { name: 'a.txt' }))
  expect(await screen.findByText('CONTENT_3')).toBeTruthy()
  expect(action).toHaveProperty('disabled', true)
  await user.click(screen.getByRole('button', { name: '更新草稿引用' }))
  expect(screen.queryByText(/已失效/)).toBeNull()
  await user.click(sendButton())
  expect(posts).toHaveLength(previous + 1)
  expectFreshRequest(posts, previous, [fileReference('a.txt', DIGEST_C)])
  expect(posts[previous]).toMatchObject({ text: '保留已提交的引用', session_id: 'clw_ses_a' })
})

test.each([
  ['uncertain', 'request_timeout', '重试提交'],
  ['submitting', 'request_in_flight', '继续提交'],
])('恢复 %s 的原引用并重读相同摘要，保留请求 ID，确认后移除恢复入口', async (state, error, label) => {
  const user = userEvent.setup()
  const posts: Record<string, unknown>[] = []
  const pending = deferred<Response>()
  const { fetchMock, reads } = scriptedReferenceFetch((_init, body) => {
    posts.push(body)
    if (posts.length === 1) return pending.promise
  }, undefined, [DIGEST_A])
  vi.stubGlobal('fetch', fetchMock)
  render(<Chat {...props} />)
  const panel = await openSessionAWithFiles(user)
  const file = await within(panel).findByRole('treeitem', { name: 'a.txt' })
  await user.click(file)
  await user.click(await within(panel).findByRole('button', { name: '加入草稿引用' }))
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '同版本')
  await user.click(sendButton())
  await user.click(screen.getByRole('button', { name: '移除引用 a.txt' }))
  pending.resolve(json(409, { state, error }))
  await user.click(await screen.findByRole('button', { name: '恢复上次提交文本' }))
  await user.click(file)
  expect(await within(panel).findByText('CONTENT_2')).toBeTruthy()
  expect(reads).toEqual([DIGEST_A, DIGEST_A])
  expect(posts).toHaveLength(1)
  await user.click(screen.getByRole('button', { name: label }))
  expect(posts).toHaveLength(2)
  expect(posts[1]).toEqual(posts[0])
  await waitFor(() => expect(textbox).toHaveProperty('value', ''))
  expect(screen.queryByRole('button', { name: '恢复上次提交文本' })).toBeNull()
})

const FILE_A_IDENTITY = JSON.stringify([
  'file', 'a.txt', '', '', DIGEST_A, 'alice', 'clw_ses_a', 'env_laptop_alice', 'opencode-work', 'alice', 7, '/work/project',
])

test('无面板保护时，草稿、在途请求和恢复记录分别保留目标及被拒版本，释放后再次超限会淘汰两者', () => {
  const panels = { candidates: new Map(), panelTargets: new Map() }
  const sessionId = 'clw_ses_a'
  const key = JSON.stringify([sessionId, 'file', 'a.txt', ''])
  const identity = FILE_A_IDENTITY
  const draft = {
    text: '草稿', targetKey: sessionId, version: 1,
    references: [{ ...fileReference('a.txt', DIGEST_A), kind: 'file' as const }],
  }
  const feedback = { message: '', requestId: 'req_a' }
  const request = { ...draft, requestId: feedback.requestId, bindingKey: sessionId }
  const retry = { ...request, kind: 'uncertain' as const }
  const inFlight = { ...request, sessionId, submissionKey: 'a', epoch: 1 }
  const released = referenceProtection(panels, {}, { a: feedback })
  expect(released).toEqual({ targets: new Set(), identities: new Set() })
  for (const protectedBy of [
    referenceProtection(panels, { a: draft }, {}),
    referenceProtection(panels, {}, { a: { ...feedback, inFlight } }),
    referenceProtection(panels, {}, { a: { ...feedback, retry } }),
  ]) {
    expect(protectedBy.targets).toEqual(new Set([key]))
    expect(protectedBy.identities).toEqual(new Set([identity]))
    const target = { sessionId, path: 'a.txt', kind: 'file', diffScope: null } as const
    const observation = { ...target, status: 'usable', digest: DIGEST_C } as const
    let verdicts = applyReferenceObservation({}, observation)
    for (let i = 0; i < 64; i++) {
      verdicts = applyReferenceObservation(verdicts, { ...observation, path: String(i) }, protectedBy.targets)
    }
    expect(Object.keys(verdicts)).toHaveLength(64)
    expect(verdicts[key]).toEqual(observation)
    verdicts = applyReferenceObservation(verdicts, { ...observation, path: 'next' }, released.targets)
    expect(verdicts[key]).toBeUndefined()

    const refusal = { ...target, reason: 'request_conflict', readToken: 1, identity }
    let rejections = applyReferenceRejection({}, refusal)
    for (let i = 0; i < 8; i++) {
      rejections = applyReferenceRejection(rejections, { ...refusal, identity: String(i) },
        protectedBy.targets, protectedBy.identities)
    }
    expect(rejections[key]?.rejected).toHaveLength(8)
    expect(rejections[key]?.rejected[0]?.identity).toBe(identity)
    rejections = applyReferenceRejection(rejections, { ...refusal, identity: 'next' },
      released.targets, released.identities)
    expect(rejections[key]?.rejected.some(item => item.identity === identity)).toBe(false)
  }
})

test('同目标的在途读取与已送达判定只受读取开始后被淘汰的拒绝影响，已送达还须摘要相同', () => {
  const target = { kind: 'file', sessionId: 'clw_ses_a', path: 'a.txt', diffScope: null } as const
  const key = JSON.stringify([target.sessionId, 'file', target.path, ''])
  const other = JSON.stringify(['clw_ses_b', 'file', target.path, ''])
  const identity = FILE_A_IDENTITY
  const evicted = new Map([[key, [{ identity, readToken: 2 }]]])
  const verdict = { ...target, status: 'usable', digest: DIGEST_A } as const
  for (const token of [1, 2, 3]) {
    const reads = new Map([[key, { token }], [other, { token }]])
    expect(overtakenReferenceTargets(evicted, reads)).toEqual(new Set(token === 3 ? [] : [key]))
    expect(overtakenReferenceTargets(new Map(), reads)).toEqual(new Set())
    const observed = { [key]: { ...verdict, readToken: token } }
    const result = overtakeReferenceObservations(observed, evicted)
    if (token === 3) expect(result).toBe(observed)
    else expect(result[key]).toEqual({ ...observed[key], overtaken: true })
  }
  for (const entry of [
    verdict, { ...verdict, readToken: 2, digest: DIGEST_B },
    { ...verdict, readToken: 2, overtaken: true } as const,
    { ...target, status: 'unusable', reason: 'permission_denied' } as const,
  ]) {
    const observed = { [key]: entry }
    expect(overtakeReferenceObservations(observed, evicted)).toBe(observed)
  }
})
