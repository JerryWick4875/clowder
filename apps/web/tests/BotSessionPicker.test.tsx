import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { useState, type ReactNode } from 'react'
import { afterEach, expect, onTestFinished, test, vi } from 'vitest'
import { Chat, type BotChatEntry, type BotChatSelection } from '../src/Chat'
import { BotSessionPicker, type BotSessionPickerProps } from '../src/BotSessionPicker'
import { TargetSelection, type ChatTarget, type TargetEnvironment } from '../src/TargetSelection'

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

const CSRF = 'csrf-token-123'

const environments: TargetEnvironment[] = [
  {
    id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'online',
    connection_generation: 7,
  },
]

const offlineEnvironments: TargetEnvironment[] = [
  environments[0]!,
  {
    id: 'env_remote_bob',
    device_name: 'remote',
    system_account: 'bob',
    status: 'offline',
    connection_generation: null,
  },
]

function bot(overrides: Record<string, unknown> = {}) {
  return {
    id: 'bot_ops',
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/work/ops',
    connection_generation: 7,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手',
    status: 'enabled',
    version: 3,
    deleted_at: null,
    created_at: 1700000000,
    updated_at: 1700000001,
    ...overrides,
  }
}

// The Server persists a flat snapshot (provider_id/model_id/variant at the
// top level); the Bot DTO's nested `model` object is a different contract.
function snapshot(overrides: Record<string, unknown> = {}) {
  return {
    bot_id: 'bot_ops',
    version: 2,
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/work/ops',
    connection_generation: 6,
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'low',
    prompt: '创建会话时的提示词',
    ...overrides,
  }
}

function botSession(id: string, first: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    environment_id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/work/ops',
    provider_id: 'litellm',
    model_id: 'glm--glm-5.4',
    variant: 'low',
    created_at: 1,
    updated_at: 2,
    first_message: first,
    needs_verification: false,
    verification_reason: null,
    bot_id: 'bot_ops',
    bot_snapshot: snapshot(),
    ...extra,
  }
}

const sessionA = botSession('clw_ses_a', '会话甲的问题')
const sessionB = botSession('clw_ses_b', '会话乙的问题')

interface FetchCall {
  url: string
  method: string
  init: RequestInit | undefined
}

function installFetch(
  handler: (url: string, init?: RequestInit) => Response | Promise<Response>,
) {
  const calls: FetchCall[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    calls.push({ url, method: init?.method ?? 'GET', init })
    return handler(url, init)
  })
  vi.stubGlobal('fetch', fetchMock)
  return calls
}

const posts = (calls: FetchCall[]) => calls.filter((call) => call.method === 'POST')
const bodyOf = (call: FetchCall | undefined) =>
  JSON.parse(String(call?.init?.body)) as Record<string, unknown>

function requestRecord(sessionId: string, requestId: string, text: string) {
  return {
    request_id: requestId,
    session_id: sessionId,
    text,
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 1,
  }
}

// A tiny in-memory Server for the chat endpoints: every POST is accepted and
// remembered so the detail page shows exactly what was submitted.
function chatServer(session: (text: string) => Record<string, unknown>) {
  const posted: Array<{ request_id: string; text: string }> = []
  return {
    posted,
    handle(url: string, init?: RequestInit): Response | null {
      if (url === '/api/sessions' && init?.method === 'POST') {
        const body = JSON.parse(String(init.body)) as {
          request_id: string
          text: string
          session_id?: string
        }
        posted.push(body)
        const record = session(body.text)
        return json(202, {
          session: record,
          request: requestRecord(record.id as string, body.request_id, body.text),
        })
      }
      if (url === '/api/sessions') return json(200, { sessions: posted.length ? [session(posted[0]!.text)] : [] })
      const detail = /^\/api\/sessions\/([^/]+)$/.exec(url)
      if (detail) {
        return json(200, {
          session: session(posted[0]?.text ?? ''),
          requests: posted.map((item) => requestRecord(detail[1]!, item.request_id, item.text)),
          events: [],
        })
      }
      return null
    },
  }
}

const isDisabled = (element: HTMLElement) =>
  (element as HTMLButtonElement | HTMLInputElement).disabled === true

// Mirrors the App wiring for the Bot entry: App owns the entry state, clears a
// previously validated target when the entry opens and mounts the picker as
// the chat setup panel.
function Harness({
  initialTarget = null,
  targetPanel,
  environments: envs = environments,
}: {
  initialTarget?: ChatTarget | null
  targetPanel?: ReactNode
  environments?: TargetEnvironment[]
}) {
  const [target, setTarget] = useState<ChatTarget | null>(initialTarget)
  const [botEntry, setBotEntry] = useState<BotChatEntry>({ mode: 'normal' })
  const [expired] = useState(() => vi.fn())
  function changeBotEntry(next: BotChatEntry) {
    setBotEntry(next)
    if (next.mode !== 'normal') setTarget(null)
  }
  return (
    <Chat
      environments={envs}
      csrfToken={CSRF}
      connection="connected"
      target={target}
      targetPanel={
        targetPanel ?? (
          <TargetSelection
            environments={envs}
            csrfToken={CSRF}
            connection="connected"
            onSessionExpired={expired}
            onTargetChange={setTarget}
          />
        )
      }
      botEntry={botEntry}
      botPanel={
        <BotSessionPicker
          connection="connected"
          environments={envs}
          onSelectionChange={(selection: BotChatSelection | null) => {
            setBotEntry(selection ? { mode: 'ready', selection } : { mode: 'picking' })
          }}
          onExit={() => changeBotEntry({ mode: 'normal' })}
          onSessionExpired={expired}
        />
      }
      onBotEntryChange={changeBotEntry}
      chatEvents={[]}
      chatResync={0}
      onSessionExpired={expired}
    />
  )
}

async function enterBotModeAndPick(user: ReturnType<typeof userEvent.setup>, name = /运维助手/) {
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  await user.click(await screen.findByRole('radio', { name }))
}

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

test('到期提醒保留 UTC 日期，只有手动发送才提交普通 Bot 新会话', async () => {
  const user = userEvent.setup()
  const server = chatServer((text) => botSession('clw_ses_new', text))
  const due = {
    bot_id: 'bot_ops', name: '运维助手', environment_id: 'env_laptop_alice',
    status: 'enabled', revision: 2, due_at: 1704067200,
  }
  const calls = installFetch((url, init) => {
    if (url === '/api/session-activity') return json(200, { items: [], due_reminders: [due] })
    return server.handle(url, init) ?? json(500, { error: 'unexpected' })
  })
  render(<Harness />)
  const list = await screen.findByRole('region', { name: '到期提醒' })
  expect(screen.queryByRole('region', { name: '集中待办' })).toBeNull()
  await user.click(within(list).getByRole('button', { name: /运维助手.*2024-01-01 00:00 UTC/ }))
  expect(screen.getByText(/将用 Bot「运维助手」新建会话/)).toBeTruthy()
  const message = screen.getByRole('textbox', { name: '消息' })
  expect(message).toHaveProperty('value', '')
  await user.type(message, '核对日志')
  expect(calls.map((call) => call.url)).toEqual(['/api/sessions', '/api/session-activity'])
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(posts(calls)).toHaveLength(1)
  expect(bodyOf(posts(calls)[0])).toStrictEqual({
    request_id: expect.any(String), bot_id: 'bot_ops', choice: 'new_session', text: '核对日志',
  })
})

test.each([202, 409])('切到第二条提醒后，第一条迟到的 %i 不会清除新选择和草稿', async (status) => {
  const due = { environment_id: 'env_laptop_alice', status: 'enabled', revision: 2, due_at: 1704067200 }
  const first = deferred<Response>()
  const calls = installFetch((url, init) => {
    if (url === '/api/session-activity') return json(200, { items: [], due_reminders: [
      { ...due, bot_id: 'bot_ops', name: '运维助手' }, { ...due, bot_id: 'bot_b', name: '备份助手' },
    ] })
    if (url === '/api/sessions') return init?.method === 'POST' ? first.promise : json(200, { sessions: [] })
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    throw Error('unexpected request')
  })
  render(<Harness />)
  const list = within(await screen.findByRole('region', { name: '到期提醒' }))
  const message = screen.getByRole('textbox', { name: '消息' })
  fireEvent.click(list.getByRole('button', { name: /运维助手/ }))
  fireEvent.change(message, { target: { value: '核对日志' } })
  fireEvent.click(screen.getByRole('button', { name: '发送' }))
  const { request_id } = bodyOf(posts(calls)[0])
  fireEvent.click(list.getByRole('button', { name: /备份助手/ }))
  fireEvent.change(message, { target: { value: '备份草稿' } })
  await act(async () => first.resolve(json(status, status === 202
    ? { session: botSession(sessionA.id, '核对日志'), request: requestRecord(sessionA.id, String(request_id), '核对日志') }
    : { error: 'bot_disabled', state: 'failed' })))
  expect(screen.getByText(/将用 Bot「备份助手」新建会话/)).toBeTruthy()
  expect(screen.queryByText(/上一次提交/)).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '备份草稿')
  expect(screen.getByRole('button', { name: '发送' })).toHaveProperty('disabled', false)
  expect(posts(calls)).toHaveLength(1)
})

test('禁用或离线的提醒不可选，迟到的摘要不能恢复旧修订，切换后草稿仍保留', async () => {
  const due = {
    bot_id: 'bot_ops', name: '运维助手', environment_id: 'env_laptop_alice',
    status: 'enabled', revision: 2, due_at: 1704067200,
  }
  const old = deferred<Response>()
  const snapshot = { items: [], due_reminders: [
    due, { ...due, bot_id: 'bot_other', name: '备份助手', status: 'disabled' },
    { ...due, bot_id: 'bot_off', name: '离线助手', environment_id: 'env_remote_bob' },
  ] }
  let reads = 0
  const calls = installFetch((url) => {
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url !== '/api/session-activity') throw Error('unexpected request')
    if (++reads === 1) return json(200, snapshot)
    if (reads === 2) return old.promise
    return json(200, { items: [], due_reminders: [{ ...due, revision: 4, due_at: 1704153600 }] })
  })
  const view = render(<Harness environments={offlineEnvironments} />)
  const list = within(await screen.findByRole('region', { name: '到期提醒' }))
  expect(list.getByRole('button', { name: /备份助手.*已禁用/ })).toHaveProperty('disabled', true)
  expect(list.getByRole('button', { name: /离线助手.*运行环境离线/ })).toHaveProperty('disabled', true)
  fireEvent.click(list.getByRole('button', { name: /运维助手/ }))
  const message = screen.getByRole('textbox', { name: '消息' })
  fireEvent.change(message, { target: { value: '待确认' } })
  const send = screen.getByRole('button', { name: '发送' })
  expect(send).toHaveProperty('disabled', false)
  view.rerender(<Harness environments={[{ ...environments[0]!, status: 'offline', connection_generation: null }]} />)
  expect(send).toHaveProperty('disabled', true)
  view.rerender(<Harness environments={offlineEnvironments} />)
  await act(async () => old.resolve(json(200, snapshot)))
  expect(list.getAllByRole('button')).toHaveLength(1)
  expect(list.getByText('2024-01-02 00:00 UTC')).toBeTruthy()
  expect(send).toHaveProperty('disabled', true)
  expect(message).toHaveProperty('value', '待确认')
  expect(posts(calls)).toHaveLength(0)
})

test('bot_session_picker_requires_explicit_choice', async () => {
  const user = userEvent.setup()
  const server = chatServer((text) => botSession('clw_ses_new', text))
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    return server.handle(url, init) ?? json(500, { error: 'unexpected' })
  })
  render(<Harness />)

  // Entry: the Bot entry replaces the normal target selection entirely.
  expect(screen.getByRole('region', { name: '发送前目标选择' })).toBeTruthy()
  expect(screen.getByRole('button', { name: '用 Bot 开始' }).getAttribute('aria-expanded')).toBeNull()
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  const picker = screen.getByRole('region', { name: 'Bot 会话' })
  expect(screen.queryByRole('region', { name: '发送前目标选择' })).toBeNull()
  expect(screen.queryByRole('button', { name: '修改目标' })).toBeNull()

  expect(screen.queryByRole('radio', { name: /新建会话/ })).toBeNull()
  await user.click(await within(picker).findByRole('radio', { name: /运维助手/ }))

  // Picking a Bot never implies a choice: nothing is pre-selected and the
  // composer stays blocked until the user states new_session or recent_session.
  const newRadio = screen.getByRole('radio', { name: /新建会话/ })
  const recentRadio = screen.getByRole('radio', { name: /继续最近会话/ })
  expect(newRadio).toHaveProperty('checked', false)
  expect(recentRadio).toHaveProperty('checked', false)
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '帮我看看日志')
  const send = screen.getByRole('button', { name: '发送' })
  expect(isDisabled(send)).toBe(true)
  expect(screen.getByText('请先选择 Bot，并明确新建会话或继续最近会话后再发送。')).toBeTruthy()
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter' })
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(posts(calls)).toHaveLength(0)

  await user.click(newRadio)
  expect(newRadio).toHaveProperty('checked', true)
  await waitFor(() => expect(isDisabled(send)).toBe(false))
  expect(
    screen.getByText('将用 Bot「运维助手」新建会话；发送时服务端按其当前默认目标重新校验。'),
  ).toBeTruthy()
  await user.click(send)

  await waitFor(() => expect(posts(calls).length).toBe(1))
  const body = bodyOf(posts(calls)[0])
  expect(body).toStrictEqual({
    request_id: expect.any(String),
    bot_id: 'bot_ops',
    choice: 'new_session',
    text: '帮我看看日志',
  })
  // new_session must not carry session_id nor any target/model override.
  expect(Object.keys(body).sort()).toStrictEqual(['bot_id', 'choice', 'request_id', 'text'])
  const init = posts(calls)[0]!.init!
  expect(init.credentials).toBe('same-origin')
  expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
  expect(new Headers(init.headers).get('Content-Type')).toBe('application/json')
  // The session list and the opened conversation both carry the first message.
  await waitFor(() => expect(screen.getAllByText('帮我看看日志').length).toBeGreaterThanOrEqual(2))
  expect(screen.getByText('跨会话记忆 · 实际状态未知')).toBeTruthy()
})

test('bot_session_picker_lists_owner_sessions', async () => {
  const user = userEvent.setup()
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/bots/bot_ops/sessions') {
      expect(init?.credentials).toBe('same-origin')
      return json(200, { sessions: [sessionA, sessionB] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as { request_id: string; text: string }
      return json(202, {
        session: { ...sessionB, updated_at: 3 },
        request: requestRecord('clw_ses_b', body.request_id, body.text),
      })
    }
    if (url === '/api/sessions') return json(200, { sessions: [sessionA, sessionB] })
    if (url === '/api/sessions/clw_ses_b') {
      return json(200, {
        session: { ...sessionB, updated_at: 3 },
        requests: [requestRecord('clw_ses_b', 'req_b_detail_000002', '继续乙')],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)

  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  const picker = screen.getByRole('region', { name: 'Bot 会话' })
  const sessionListReads = () => calls.filter((call) => call.url === '/api/bots/bot_ops/sessions')
  expect(sessionListReads()).toHaveLength(0)
  await user.click(await within(picker).findByRole('radio', { name: /运维助手/ }))
  expect(sessionListReads()).toHaveLength(0)
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))

  const history = within(screen.getByRole('group', { name: '历史会话' }))
  const radioB = await history.findByRole('radio', { name: /会话乙的问题/ })
  const radioA = history.getByRole('radio', { name: /会话甲的问题/ })
  expect(radioA).toHaveProperty('checked', false)
  expect(radioB).toHaveProperty('checked', false)
  expect(history.getAllByText('laptop · alice · opencode-work')).toHaveLength(2)
  // The session list is owner scoped by the Server; the client only reads it.
  expect(sessionListReads()).toHaveLength(1)

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '继续乙')
  const send = screen.getByRole('button', { name: '发送' })
  expect(isDisabled(send)).toBe(true)
  await user.click(radioB)
  expect(radioB).toHaveProperty('checked', true)
  await waitFor(() => expect(isDisabled(send)).toBe(false))
  expect(
    screen.getByText('将继续会话「会话乙的问题」，沿用该会话创建时的 Bot 快照（v2）。'),
  ).toBeTruthy()
  await user.click(send)

  await waitFor(() => expect(posts(calls).length).toBe(1))
  // recent_session only adds the chosen session_id to the Bot payload.
  const body = bodyOf(posts(calls)[0])
  expect(body).toStrictEqual({
    request_id: expect.any(String),
    bot_id: 'bot_ops',
    choice: 'recent_session',
    session_id: 'clw_ses_b',
    text: '继续乙',
  })
  expect(Object.keys(body).sort()).toStrictEqual([
    'bot_id',
    'choice',
    'request_id',
    'session_id',
    'text',
  ])
  // The continued session opens as the active conversation with its history.
  await waitFor(() =>
    expect(screen.getByRole('button', { name: /会话乙的问题/ }).getAttribute('aria-current')).toBe(
      'page',
    ),
  )
  expect(await screen.findByText('会话乙的问题')).toBeTruthy()
})

test('bot_session_picker_uses_flat_snapshot_for_continue', async () => {
  const user = userEvent.setup()
  // The Bot was edited after the session was created; continuation must show
  // and keep the persisted snapshot, not the Bot's current nested model.
  const original = botSession('clw_ses_a', '会话甲的问题', {
    instance_id: 'hermes',
    bot_snapshot: snapshot({ instance_id: 'hermes', memory_mode: 'native' }),
  })
  const editedBot = bot({
    memory_mode: 'off',
    instance_id: 'hermes',
    model: { provider_id: 'litellm', id: 'claude-sonnet', variant: 'high' },
    version: 5,
  })
  const nestedSnapshotSession = botSession('clw_ses_c', '嵌套快照的会话', {
    bot_snapshot: {
      bot_id: 'bot_ops',
      version: 9,
      model: { provider_id: 'litellm', id: 'claude-sonnet', variant: 'high' },
    },
  })
  const posted: Array<{ request_id: string; text: string }> = []
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [editedBot] })
    if (url === '/api/bots/bot_ops/sessions') {
      return json(200, { sessions: [original, nestedSnapshotSession] })
    }
    if (url === '/api/sessions' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as { request_id: string; text: string }
      posted.push(body)
      return json(202, {
        session: original,
        request: requestRecord('clw_ses_a', body.request_id, body.text),
      })
    }
    if (url === '/api/sessions') return json(200, { sessions: [original] })
    if (url === '/api/sessions/clw_ses_a') {
      return json(200, {
        session: original,
        requests: posted.map((item) => requestRecord('clw_ses_a', item.request_id, item.text)),
        events: posted.length < 2 ? [] : [{
          request_id: posted[1]!.request_id, seq: 1,
          event: { kind: 'terminal', status: 'succeeded', error: null },
        }],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)

  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  const history = within(screen.getByRole('group', { name: '历史会话' }))
  const rowA = (await history.findByRole('radio', { name: /会话甲的问题/ })).closest('label')!
  expect(within(rowA).getByText('litellm / glm--glm-5.4 · low · 快照 v2')).toBeTruthy()
  expect(rowA.textContent).not.toContain('claude-sonnet')
  expect(rowA.textContent).not.toContain('创建会话时的提示词')
  // A nested `model` object is the Bot DTO shape, never a session snapshot.
  const radioC = history.getByRole('radio', { name: /嵌套快照的会话/ })
  const rowC = radioC.closest('label')!
  expect(within(rowC).getByText('未提供快照')).toBeTruthy()
  expect(isDisabled(radioC)).toBe(true)
  expect(rowC.textContent).not.toContain('claude-sonnet')

  await user.click(history.getByRole('radio', { name: /会话甲的问题/ }))
  expect(screen.getByText(/续聊沿用记忆选择「原生记忆」/)).toBeTruthy()
  await user.type(screen.getByRole('textbox', { name: '消息' }), '继续甲')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await screen.findByText('继续甲')
  expect(bodyOf(posts(calls)[0])).toStrictEqual({
    request_id: expect.any(String),
    bot_id: 'bot_ops',
    choice: 'recent_session',
    session_id: 'clw_ses_a',
    text: '继续甲',
  })

  // The opened session exposes the Server snapshot it continues with.
  const identifiers = screen.getByText('会话详情').closest('details')!
  expect(within(identifiers).getByText('Bot bot_ops')).toBeTruthy()
  expect(identifiers.textContent).toContain('已选择「原生记忆」，实际状态待核实')
  expect(
    within(identifiers).getByText('Bot 快照：v2 · litellm / glm--glm-5.4 / low'),
  ).toBeTruthy()

  // The explicit choice applied to the first message only: the next turn is a
  // regular session_id continuation that still runs on the persisted snapshot.
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await waitFor(() => expect(isDisabled(textbox)).toBe(false))
  await user.type(textbox, '第二句')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(posts(calls).length).toBe(2))
  expect(bodyOf(posts(calls)[1])).toStrictEqual({
    request_id: expect.any(String),
    session_id: 'clw_ses_a',
    connection_generation: 7,
    text: '第二句',
  })
  expect(await screen.findByText('跨会话记忆 · 最近一轮已核实「原生记忆」')).toBeTruthy()
  expect(screen.queryByRole('region', { name: 'Bot 会话' })).toBeNull()
  expect(screen.queryByRole('button', { name: '用 Bot 开始' })).toBeNull()
})

test('bot_session_picker_blocks_empty_recent_session', async () => {
  const user = userEvent.setup()
  let sessionsMode: 'empty' | 'error' | 'list' = 'empty'
  const calls = installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/bots/bot_ops/sessions') {
      if (sessionsMode === 'error') return json(500, { error: 'internal_error' })
      if (sessionsMode === 'list') return json(200, { sessions: [sessionA] })
      return json(200, { sessions: [] })
    }
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)

  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  const group = within(screen.getByRole('group', { name: '历史会话' }))
  expect(await group.findByText('没有可继续的历史会话')).toBeTruthy()
  expect(
    group.getByText('该 Bot 还没有历史会话，无法继续最近会话；请选择「新建会话」。'),
  ).toBeTruthy()

  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '不该发出')
  const send = screen.getByRole('button', { name: '发送' })
  expect(isDisabled(send)).toBe(true)
  expect(screen.getByText('请先选择 Bot，并明确新建会话或继续最近会话后再发送。')).toBeTruthy()
  fireEvent.keyDown(textbox, { key: 'Enter', code: 'Enter' })
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(posts(calls)).toHaveLength(0)

  // A failed list load is not an empty list: it offers a retry instead.
  sessionsMode = 'error'
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  expect(screen.queryByRole('group', { name: '历史会话' })).toBeNull()
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  // Re-choosing recent_session re-reads the list; the group is a new subtree.
  const reloaded = within(screen.getByRole('group', { name: '历史会话' }))
  expect(await reloaded.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，无法加载历史会话，请稍后重试。',
  )
  expect(isDisabled(send)).toBe(true)
  sessionsMode = 'list'
  await user.click(reloaded.getByRole('button', { name: '重试加载历史会话' }))
  const radioA = await reloaded.findByRole('radio', { name: /会话甲的问题/ })
  await user.click(radioA)
  await waitFor(() => expect(isDisabled(send)).toBe(false))
  expect(screen.queryByText('没有可继续的历史会话')).toBeNull()
})

test('bot_session_picker_handles_disabled_deleted_offline', async () => {
  const user = userEvent.setup()
  const bots = [
    bot(),
    bot({ id: 'bot_standby', name: '备用助手', status: 'disabled', version: 4 }),
    bot({ id: 'bot_old', name: '旧助手', status: 'deleted', version: 6, deleted_at: 1700000100 }),
    bot({ id: 'bot_remote', name: '远端助手', environment_id: 'env_remote_bob' }),
  ]
  let listMode: 'ok' | 'loading' | 'empty' | 'forbidden' | 'unauthenticated' | 'server' | 'network' =
    'loading'
  let releaseLoading: ((response: Response) => void) | null = null
  const onSessionExpired = vi.fn()
  const calls = installFetch((url) => {
    if (url !== '/api/bots') throw new Error('unexpected request ' + url)
    switch (listMode) {
      case 'loading':
        return new Promise<Response>((resolve) => {
          releaseLoading = resolve
        })
      case 'empty':
        return json(200, { bots: [] })
      case 'forbidden':
        return json(403, { error: 'forbidden' })
      case 'unauthenticated':
        return json(401, { error: 'unauthenticated' })
      case 'server':
        return json(500, { error: 'internal_error' })
      case 'network':
        throw new TypeError('Failed to fetch')
      default:
        return json(200, { bots })
    }
  })
  const mount = (props: Partial<BotSessionPickerProps> = {}) =>
    render(
      <BotSessionPicker
        connection="connected"
        environments={offlineEnvironments}
        onSelectionChange={vi.fn()}
        onExit={vi.fn()}
        onSessionExpired={onSessionExpired}
        {...props}
      />,
    )
  mount()
  const picker = screen.getByRole('region', { name: 'Bot 会话' })
  expect(within(picker).getByRole('status')).toHaveProperty('textContent', '正在加载 Bot 列表…')
  expect(within(picker).queryByRole('radio')).toBeNull()
  await act(async () => {
    releaseLoading!(json(200, { bots }))
  })

  const enabled = within(picker).getByRole('radio', { name: /运维助手/ })
  expect(isDisabled(enabled)).toBe(false)
  const disabled = within(picker).getByRole('radio', { name: /备用助手/ })
  expect(isDisabled(disabled)).toBe(true)
  expect(within(disabled.closest('label')!).getByText('已禁用')).toBeTruthy()
  expect(
    within(disabled.closest('label')!).getByText(
      '已禁用的 Bot 不能用于新会话；请先在 Bot 管理中启用。',
    ),
  ).toBeTruthy()
  const deleted = within(picker).getByRole('radio', { name: /旧助手/ })
  expect(isDisabled(deleted)).toBe(true)
  expect(within(deleted.closest('label')!).getByText('已删除')).toBeTruthy()
  expect(
    within(deleted.closest('label')!).getByText(
      '已删除的 Bot 只读保留，不能再开始新会话；历史会话仍可查看。',
    ),
  ).toBeTruthy()
  const offline = within(picker).getByRole('radio', { name: /远端助手/ })
  expect(isDisabled(offline)).toBe(false)
  expect(within(offline.closest('label')!).getByText('运行环境离线')).toBeTruthy()
  expect(
    within(offline.closest('label')!).getByText(
      '运行环境离线：发送时服务端仍会重新校验目标，离线会导致本次提交失败。',
    ),
  ).toBeTruthy()
  expect(within(enabled.closest('label')!).queryByText(/运行环境/)).toBeNull()

  // Disabled and deleted rows can never drive a selection.
  await user.click(disabled)
  expect(disabled).toHaveProperty('checked', false)
  expect(screen.queryByRole('radio', { name: /新建会话/ })).toBeNull()
  await user.click(deleted)
  expect(deleted).toHaveProperty('checked', false)
  expect(onSessionExpired).not.toHaveBeenCalled()

  listMode = 'forbidden'
  cleanup()
  mount()
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '当前账号没有权限访问 Bot，无法加载 Bot 列表。',
  )
  expect(screen.queryByRole('button', { name: '重试加载 Bot 列表' })).toBeNull()
  expect(screen.queryByRole('radio')).toBeNull()

  listMode = 'unauthenticated'
  cleanup()
  mount()
  await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
  expect(screen.queryByRole('radio')).toBeNull()

  listMode = 'server'
  cleanup()
  mount()
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，无法加载 Bot 列表，请稍后重试。',
  )
  expect(screen.getByRole('button', { name: '重试加载 Bot 列表' })).toBeTruthy()

  listMode = 'network'
  cleanup()
  mount()
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '无法连接服务器，加载 Bot 列表失败，请检查网络后重试。',
  )

  listMode = 'empty'
  await user.click(screen.getByRole('button', { name: '重试加载 Bot 列表' }))
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.queryByRole('button', { name: '改用普通目标' })).toBeTruthy()
  expect(calls.every((call) => call.url === '/api/bots' && call.method === 'GET')).toBe(true)
})

test('bot_entry_hides_target_selection_and_bypasses_target_validation', async () => {
  const user = userEvent.setup()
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
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/sessions' && init?.method === 'POST') {
      return json(400, { error: 'choice_required', state: 'failed' })
    }
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  render(<Harness initialTarget={target} targetPanel={<div>目标面板占位</div>} />)

  // A previously validated normal target is visible before entering.
  expect(screen.getByText('目标面板占位')).toBeTruthy()
  expect(screen.getByRole('button', { name: '收起设置' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))

  // Bot mode hides the normal target selection and never asks for it.
  expect(screen.queryByText('目标面板占位')).toBeNull()
  expect(screen.queryByRole('button', { name: '修改目标' })).toBeNull()
  expect(screen.queryByRole('button', { name: '收起设置' })).toBeNull()
  expect(screen.queryByRole('heading', { name: '新会话' })).toBeNull()
  expect(screen.getByRole('heading', { name: 'Bot 会话' })).toBeTruthy()
  const textbox = screen.getByRole('textbox', { name: '消息' })
  await user.type(textbox, '绕过目标校验')
  expect(screen.queryByText('可以先写草稿，选好目标并校验目录后再发送。')).toBeNull()
  expect(screen.getByText('请先选择 Bot，并明确新建会话或继续最近会话后再发送。')).toBeTruthy()

  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  const send = screen.getByRole('button', { name: '发送' })
  await waitFor(() => expect(isDisabled(send)).toBe(false))
  // The picker replaces the "核对上方目标" placeholder; no target wording leaks.
  expect(screen.queryByText(/核对上方目标后/)).toBeNull()
  expect(screen.queryByText('请先完成目标和目录校验，再发送消息。')).toBeNull()
  await user.click(send)
  await waitFor(() => expect(posts(calls).length).toBe(1))
  expect(Object.keys(bodyOf(posts(calls)[0])).sort()).toStrictEqual([
    'bot_id',
    'choice',
    'request_id',
    'text',
  ])
  expect(
    await screen.findByText(
      '上一次提交：请明确选择新建会话或继续最近的会话；有多个历史会话时不会自动选择。 消息未提交，请保留输入后重试。',
    ),
  ).toBeTruthy()
  expect(textbox).toHaveProperty('value', '绕过目标校验')

  // Leaving the Bot entry restores the normal target selection, which starts
  // from a clean state instead of the target that was cleared on entry.
  await user.click(screen.getByRole('button', { name: '改用普通目标' }))
  expect(await screen.findByText('目标面板占位')).toBeTruthy()
  expect(screen.queryByRole('region', { name: 'Bot 会话' })).toBeNull()
  expect(isDisabled(send)).toBe(true)
  expect(screen.getByText('可以先写草稿，选好目标并校验目录后再发送。')).toBeTruthy()
  expect(textbox).toHaveProperty('value', '绕过目标校验')
})

test('bot_entry_choice_is_consumed_after_the_first_message', async () => {
  const user = userEvent.setup()
  const server = chatServer((text) => botSession('clw_ses_new', text))
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    return server.handle(url, init) ?? json(500, { error: 'unexpected' })
  })
  render(<Harness />)
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '第一句')
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getAllByText('第一句').length).toBeGreaterThanOrEqual(2))
  expect(screen.queryByRole('region', { name: 'Bot 会话' })).toBeNull()

  // Starting another new session returns to the normal entry; the previous
  // choice is never reused silently.
  await user.click(screen.getByRole('button', { name: '新会话' }))
  expect(screen.getByRole('region', { name: '发送前目标选择' })).toBeTruthy()
  expect(screen.queryByRole('region', { name: 'Bot 会话' })).toBeNull()
  expect(isDisabled(screen.getByRole('button', { name: '发送' }))).toBe(true)
  expect(screen.getByRole('button', { name: '用 Bot 开始' })).toBeTruthy()
  expect(posts(calls)).toHaveLength(1)
})

test('bot_entry_maps_server_choice_errors_by_code_not_status', async () => {
  const user = userEvent.setup()
  const cases: Array<{ status: number; error: string; message: string }> = [
    {
      status: 400,
      error: 'choice_required',
      message: '请明确选择新建会话或继续最近的会话；有多个历史会话时不会自动选择。',
    },
    {
      status: 409,
      error: 'choice_required',
      message: '请明确选择新建会话或继续最近的会话；有多个历史会话时不会自动选择。',
    },
    { status: 400, error: 'invalid_choice', message: '会话选择无效，只能选择新建会话或继续最近会话。' },
    { status: 400, error: 'choice_requires_bot', message: '会话选择需要同时指定 Bot。' },
    { status: 409, error: 'choice_conflict', message: '新建会话不能再指定历史会话，请重新选择。' },
    { status: 409, error: 'request_conflict', message: '请求标识与已有内容不一致。' },
    { status: 404, error: 'not_found', message: 'Bot 或会话不存在，或不属于当前账号。' },
    { status: 409, error: 'no_session', message: '该 Bot 没有可继续的历史会话，请改为新建会话。' },
  ]
  for (const item of cases) {
    cleanup()
    const calls = installFetch((url, init) => {
      if (url === '/api/bots') return json(200, { bots: [bot()] })
      if (url === '/api/sessions' && init?.method === 'POST') {
        return json(item.status, { error: item.error, state: 'failed' })
      }
      if (url === '/api/sessions') return json(200, { sessions: [] })
      throw new Error('unexpected request ' + url)
    })
    render(<Harness />)
    await enterBotModeAndPick(user)
    await user.click(screen.getByRole('radio', { name: /新建会话/ }))
    await user.type(screen.getByRole('textbox', { name: '消息' }), '触发错误')
    await user.click(screen.getByRole('button', { name: '发送' }))
    expect(
      await screen.findByText(`上一次提交：${item.message} 消息未提交，请保留输入后重试。`),
    ).toBeTruthy()
    expect(screen.queryByText(/提交结果不确定/)).toBeNull()
    expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '触发错误')
    // The explicit selection survives a failure so the same choice can be retried.
    expect(screen.getByRole('radio', { name: /新建会话/ })).toHaveProperty('checked', true)
    expect(posts(calls)).toHaveLength(1)
  }
})

test('bot_entry_surfaces_disabled_deleted_offline_submit_failures', async () => {
  const user = userEvent.setup()
  const cases = [
    { error: 'bot_disabled', message: '该 Bot 已禁用，不能用于新会话；请先在 Bot 管理中启用。' },
    { error: 'bot_deleted', message: '该 Bot 已删除，不能用于新会话；历史会话仍可查看。' },
    { error: 'environment_offline', message: '运行环境已离线。' },
    { error: 'environment_revoked', message: '运行环境已撤销。' },
  ]
  for (const item of cases) {
    cleanup()
    installFetch((url, init) => {
      if (url === '/api/bots') return json(200, { bots: [bot()] })
      if (url === '/api/sessions' && init?.method === 'POST') {
        return json(409, { error: item.error, state: 'failed' })
      }
      if (url === '/api/sessions') return json(200, { sessions: [] })
      throw new Error('unexpected request ' + url)
    })
    render(<Harness />)
    await enterBotModeAndPick(user)
    await user.click(screen.getByRole('radio', { name: /新建会话/ }))
    await user.type(screen.getByRole('textbox', { name: '消息' }), '触发失败')
    await user.click(screen.getByRole('button', { name: '发送' }))
    expect(
      await screen.findByText(`上一次提交：${item.message} 消息未提交，请保留输入后重试。`),
    ).toBeTruthy()
    expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '触发失败')
    expect(screen.getByRole('radio', { name: /新建会话/ })).toHaveProperty('checked', true)
  }
})

test('bot_entry_keeps_draft_and_isolates_feedback_between_bot_choices', async () => {
  const user = userEvent.setup()
  let outcome: 'bot_disabled' | 'ok' = 'bot_disabled'
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot(), bot({ id: 'bot_second', name: '第二助手' })] })
    if (url === '/api/sessions' && init?.method === 'POST') {
      if (outcome === 'bot_disabled') return json(409, { error: 'bot_disabled', state: 'failed' })
      const body = JSON.parse(String(init.body)) as { request_id: string; text: string }
      return json(202, {
        session: botSession('clw_ses_second', body.text),
        request: requestRecord('clw_ses_second', body.request_id, body.text),
      })
    }
    if (url === '/api/sessions') return json(200, { sessions: [] })
    if (url === '/api/sessions/clw_ses_second') {
      return json(200, {
        session: botSession('clw_ses_second', '换一个 Bot'),
        requests: [requestRecord('clw_ses_second', 'req_second_detail_001', '换一个 Bot')],
        events: [],
      })
    }
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)
  await enterBotModeAndPick(user)
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  await user.type(screen.getByRole('textbox', { name: '消息' }), '换一个 Bot')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByText(/上一次提交：该 Bot 已禁用/)).toBeTruthy()

  // Switching the Bot keeps the draft but not the previous Bot's feedback or
  // choice: the new Bot starts without a choice again.
  await user.click(screen.getByRole('radio', { name: /第二助手/ }))
  expect(screen.getByRole('radio', { name: /新建会话/ })).toHaveProperty('checked', false)
  expect(screen.queryByText(/上一次提交/)).toBeNull()
  expect(screen.getByRole('textbox', { name: '消息' })).toHaveProperty('value', '换一个 Bot')
  expect(isDisabled(screen.getByRole('button', { name: '发送' }))).toBe(true)
  outcome = 'ok'
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  await user.click(screen.getByRole('button', { name: '发送' }))
  await waitFor(() => expect(screen.getAllByText('换一个 Bot').length).toBeGreaterThanOrEqual(2))
  expect(bodyOf(posts(calls)[1])).toStrictEqual({
    request_id: expect.any(String),
    bot_id: 'bot_second',
    choice: 'new_session',
    text: '换一个 Bot',
  })
  expect(screen.queryByText(/上一次提交/)).toBeNull()
})

// ---------------------------------------------------------------------------
// Round 2: list-level defensive states (review B2 / S1 / S2 / N1).
// ---------------------------------------------------------------------------

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

function renderPicker(props: Partial<BotSessionPickerProps> = {}) {
  const onSelectionChange = vi.fn()
  const onExit = vi.fn()
  const onSessionExpired = vi.fn()
  const view = render(
    <BotSessionPicker
      connection="connected"
      environments={environments}
      onSelectionChange={onSelectionChange}
      onExit={onExit}
      onSessionExpired={onSessionExpired}
      {...props}
    />,
  )
  return { ...view, onSelectionChange, onExit, onSessionExpired }
}

const historyGroup = () => within(screen.getByRole('group', { name: '历史会话' }))

test('bot_session_picker_rejects_malformed_bot_lists', async () => {
  const user = userEvent.setup()
  const cases: Array<{ name: string; respond: () => Response }> = [
    { name: 'bots_not_an_array', respond: () => json(200, { bots: { id: 'bot_ops' } }) },
    { name: 'bot_missing_fields', respond: () => json(200, { bots: [{ id: 'bot_broken' }] }) },
    { name: 'no_bots_key', respond: () => json(200, {}) },
    { name: 'unknown_status', respond: () => json(200, { bots: [bot({ status: 'archived' })] }) },
    { name: 'nested_model_missing', respond: () => json(200, { bots: [bot({ model: 'glm' })] }) },
    // A non-JSON body is a malformed response, not a network failure.
    { name: 'non_json_body', respond: () => new Response('<html>gateway</html>', { status: 200 }) },
  ]
  for (const item of cases) {
    cleanup()
    let mode: 'malformed' | 'ok' = 'malformed'
    const calls = installFetch((url) => {
      if (url !== '/api/bots') throw new Error('unexpected request ' + url)
      return mode === 'malformed' ? item.respond() : json(200, { bots: [bot()] })
    })
    const { onSessionExpired } = renderPicker()
    const alert = await screen.findByRole('alert')
    expect(alert, item.name).toHaveProperty('textContent', '服务暂时不可用，无法加载 Bot 列表，请稍后重试。')
    expect(screen.queryByRole('radio'), item.name).toBeNull()
    expect(screen.queryByText('正在加载 Bot 列表…'), item.name).toBeNull()
    expect(onSessionExpired, item.name).not.toHaveBeenCalled()
    // The list is never partially rendered from a malformed response.
    expect(screen.queryByText('运维助手'), item.name).toBeNull()
    expect(screen.queryByText('bot_broken'), item.name).toBeNull()
    // A malformed list is a transient read failure: retry re-reads the list.
    mode = 'ok'
    await user.click(screen.getByRole('button', { name: '重试加载 Bot 列表' }))
    await screen.findByRole('radio', { name: /运维助手/ })
    expect(screen.queryByRole('alert'), item.name).toBeNull()
    expect(calls.filter((call) => call.url === '/api/bots')).toHaveLength(2)
    expect(calls.every((call) => call.init?.credentials === 'same-origin')).toBe(true)
  }
})

test('bot_session_picker_surfaces_history_list_states', async () => {
  const user = userEvent.setup()
  const SESSIONS_FAULT = '服务暂时不可用，无法加载历史会话，请稍后重试。'
  const SESSIONS_NETWORK = '无法连接服务器，加载历史会话失败，请检查网络后重试。'
  const cases: Array<{
    name: string
    respond: () => Response | Promise<Response>
    status?: number
    error?: string | null
    message: string
    retry: boolean
    action?: string
  }> = [
    {
      name: 'forbidden_403',
      status: 403,
      error: 'forbidden',
      respond: () => json(403, { error: 'forbidden' }),
      message: '当前账号没有权限读取该 Bot 的历史会话。',
      retry: false,
    },
    {
      name: 'not_found_404',
      status: 404,
      error: 'not_found',
      respond: () => json(404, { error: 'not_found' }),
      message: 'Bot 不存在或不属于当前账号，无法读取历史会话；请重新选择 Bot。',
      retry: false,
      action: '重新选择 Bot',
    },
    {
      name: 'server_500',
      status: 500,
      error: 'internal_error',
      respond: () => json(500, { error: 'internal_error' }),
      message: SESSIONS_FAULT,
      retry: true,
    },
    {
      name: 'network_failure',
      respond: () => {
        throw new TypeError('Failed to fetch')
      },
      message: SESSIONS_NETWORK,
      retry: true,
    },
    {
      name: 'sessions_not_an_array',
      status: 200,
      error: null,
      respond: () => json(200, { sessions: { id: 'clw_ses_a' } }),
      message: SESSIONS_FAULT,
      retry: true,
    },
    {
      name: 'session_missing_fields',
      status: 200,
      error: null,
      respond: () => json(200, { sessions: [{ id: 'clw_ses_broken' }] }),
      message: SESSIONS_FAULT,
      retry: true,
    },
    {
      name: 'no_sessions_key',
      status: 200,
      error: null,
      respond: () => json(200, {}),
      message: SESSIONS_FAULT,
      retry: true,
    },
    {
      name: 'non_json_body',
      status: 200,
      error: null,
      respond: () => new Response('<html>gateway</html>', { status: 200 }),
      message: SESSIONS_FAULT,
      retry: true,
    },
  ]
  for (const item of cases) {
    cleanup()
    let mode: 'case' | 'ok' = 'case'
    const calls = installFetch((url, init) => {
      if (url === '/api/bots') return json(200, { bots: [bot()] })
      if (url === '/api/bots/bot_ops/sessions') {
        expect(init?.credentials, item.name).toBe('same-origin')
        if (mode === 'ok') return json(200, { sessions: [sessionA] })
        return item.respond()
      }
      throw new Error('unexpected request ' + url)
    })
    const { onSessionExpired, onSelectionChange } = renderPicker()
    await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
    await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
    const alert = await historyGroup().findByRole('alert')
    expect(alert, item.name).toHaveProperty('textContent', item.message)
    // Nothing from a failed or malformed list is ever offered as a choice.
    expect(screen.queryByRole('radio', { name: /会话甲的问题/ }), item.name).toBeNull()
    expect(screen.queryByRole('radio', { name: 'clw_ses_broken' }), item.name).toBeNull()
    expect(isDisabled(screen.getByRole('button', { name: '改用普通目标' })), item.name).toBe(false)
    const retry = screen.queryByRole('button', { name: /重试加载历史会话/ })
    if (item.retry) {
      expect(retry, item.name).toBeTruthy()
      expect(screen.queryByRole('button', { name: '重新选择 Bot' }), item.name).toBeNull()
      // Retry re-reads the list and recovers.
      mode = 'ok'
      await user.click(retry!)
      await historyGroup().findByRole('radio', { name: /会话甲的问题/ })
      expect(screen.queryByRole('alert'), item.name).toBeNull()
      expect(calls.filter((call) => call.url === '/api/bots/bot_ops/sessions')).toHaveLength(2)
    } else {
      expect(retry, item.name).toBeNull()
      expect(calls.filter((call) => call.url === '/api/bots/bot_ops/sessions')).toHaveLength(1)
      if (item.action) {
        await user.click(screen.getByRole('button', { name: item.action }))
        // Back on the Bot list with a fresh read; no choice survives.
        await screen.findByRole('radio', { name: /运维助手/ })
        expect(screen.queryByRole('group', { name: '会话' }), item.name).toBeNull()
        expect(screen.queryByRole('group', { name: '历史会话' }), item.name).toBeNull()
        expect(screen.queryByRole('alert'), item.name).toBeNull()
        expect(calls.filter((call) => call.url === '/api/bots')).toHaveLength(2)
        expect(onSelectionChange).toHaveBeenLastCalledWith(null)
      } else {
        expect(screen.queryByRole('button', { name: '重新选择 Bot' }), item.name).toBeNull()
      }
    }
    expect(onSessionExpired, item.name).not.toHaveBeenCalled()
    if (item.status !== undefined) {
      expect(calls.find((call) => call.url === '/api/bots/bot_ops/sessions')?.init?.method ?? 'GET', item.name).toBe('GET')
    }
  }
})

test('bot_session_picker_history_list_loading_and_expired', async () => {
  const user = userEvent.setup()
  const first = deferred<Response>()
  let reads = 0
  installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/bots/bot_ops/sessions') {
      reads += 1
      return first.promise
    }
    throw new Error('unexpected request ' + url)
  })
  const { onSessionExpired } = renderPicker()
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  expect(reads).toBe(0)
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  const group = historyGroup()
  expect(reads).toBe(1)
  expect(group.getByRole('status')).toHaveProperty('textContent', '正在加载历史会话…')
  expect(group.queryByRole('radio')).toBeNull()
  expect(group.queryByRole('alert')).toBeNull()
  await act(async () => {
    first.resolve(json(200, { sessions: [sessionA] }))
  })
  await group.findByRole('radio', { name: /会话甲的问题/ })
  expect(group.queryByRole('status')).toBeNull()
  expect(onSessionExpired).not.toHaveBeenCalled()

  // A 401 on the history list expires the session and offers nothing else.
  cleanup()
  let expiredReads = 0
  installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/bots/bot_ops/sessions') {
      expiredReads += 1
      return json(401, { error: 'unauthenticated' })
    }
    throw new Error('unexpected request ' + url)
  })
  const second = renderPicker()
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  await waitFor(() => expect(second.onSessionExpired).toHaveBeenCalledTimes(1))
  expect(expiredReads).toBe(1)
  expect(historyGroup().queryByRole('radio')).toBeNull()
  expect(historyGroup().queryByRole('button', { name: /重试加载历史会话/ })).toBeNull()
})

test('bot_session_picker_clears_stale_history_when_rechoosing_recent', async () => {
  const user = userEvent.setup()
  const secondRead = deferred<Response>()
  let reads = 0
  installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/bots/bot_ops/sessions') {
      reads += 1
      // The second read is slow and returns a different list.
      return reads === 1 ? json(200, { sessions: [sessionA] }) : secondRead.promise
    }
    throw new Error('unexpected request ' + url)
  })
  const { onSelectionChange } = renderPicker()
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  await historyGroup().findByRole('radio', { name: /会话甲的问题/ })

  // Switch to new_session and back: the previously loaded list must not be
  // offered while the fresh read is still in flight.
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  expect(onSelectionChange).toHaveBeenLastCalledWith({ botId: 'bot_ops', choice: 'new_session' })
  expect(reads).toBe(1)
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  expect(reads).toBe(2)
  const group = historyGroup()
  expect(group.getByRole('status')).toHaveProperty('textContent', '正在加载历史会话…')
  expect(group.queryByRole('radio')).toBeNull()
  expect(onSelectionChange).toHaveBeenLastCalledWith(null)

  await act(async () => {
    secondRead.resolve(json(200, { sessions: [sessionB] }))
  })
  await group.findByRole('radio', { name: /会话乙的问题/ })
  expect(group.queryByRole('radio', { name: /会话甲的问题/ })).toBeNull()
  expect(group.queryByRole('status')).toBeNull()
})

test('bot_entry_sidebar_copy_covers_bot_mode', async () => {
  const user = userEvent.setup()
  installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)
  const copy = '选好目标或 Bot 后发送第一条消息，会创建一条 Clowder 会话。'
  expect(await screen.findByText(copy)).toBeTruthy()
  expect(screen.queryByText('选好目标并发送第一条消息后会创建一条 Clowder 会话。')).toBeNull()
  await user.click(screen.getByRole('button', { name: '用 Bot 开始' }))
  await screen.findByRole('radio', { name: /运维助手/ })
  expect(screen.getByText(copy)).toBeTruthy()
})

test('bot_session_picker_rereads_bot_list_after_not_found', async () => {
  const user = userEvent.setup()
  // After the history list reports the Bot is gone, 重新选择 Bot re-reads the
  // Bot list: the re-read is held, then fails, then recovers on retry.
  const heldReread = deferred<Response>()
  let listReads = 0
  const calls = installFetch((url) => {
    if (url === '/api/bots') {
      listReads += 1
      if (listReads === 1) return json(200, { bots: [bot()] })
      if (listReads === 2) return heldReread.promise
      return json(200, { bots: [bot()] })
    }
    if (url === '/api/bots/bot_ops/sessions') return json(404, { error: 'not_found' })
    throw new Error('unexpected request ' + url)
  })
  const { onSelectionChange } = renderPicker()
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  expect(await historyGroup().findByRole('alert')).toHaveProperty(
    'textContent',
    'Bot 不存在或不属于当前账号，无法读取历史会话；请重新选择 Bot。',
  )
  await user.click(screen.getByRole('button', { name: '重新选择 Bot' }))

  // While the re-read is in flight the stale rows are gone: the list shows its
  // own loading state and nothing can be picked into a ready selection.
  expect(listReads).toBe(2)
  expect(screen.queryByRole('radio'), 'stale Bot rows must not stay selectable during the re-read').toBeNull()
  expect(screen.getByRole('status')).toHaveProperty('textContent', '正在加载 Bot 列表…')
  expect(screen.queryByRole('group', { name: '会话' })).toBeNull()
  expect(screen.queryByRole('group', { name: '历史会话' })).toBeNull()
  expect(screen.queryByRole('alert')).toBeNull()
  expect(onSelectionChange).toHaveBeenLastCalledWith(null)

  // A failed re-read shows only the list error; the parent never sees a
  // ready selection for a Bot it can no longer offer.
  await act(async () => {
    heldReread.resolve(json(500, { error: 'internal_error' }))
  })
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '服务暂时不可用，无法加载 Bot 列表，请稍后重试。',
  )
  expect(screen.queryByRole('radio')).toBeNull()
  expect(screen.queryByText('正在加载 Bot 列表…')).toBeNull()
  expect(onSelectionChange).toHaveBeenLastCalledWith(null)
  expect(onSelectionChange.mock.calls.filter(([selection]) => selection !== null)).toHaveLength(0)

  // Retry recovers the list with nothing pre-selected.
  await user.click(screen.getByRole('button', { name: '重试加载 Bot 列表' }))
  const radio = await screen.findByRole('radio', { name: /运维助手/ })
  expect(radio).toHaveProperty('checked', false)
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.queryByRole('group', { name: '会话' })).toBeNull()
  expect(listReads).toBe(3)
  expect(onSelectionChange).toHaveBeenLastCalledWith(null)
  expect(calls.filter((call) => call.url === '/api/bots/bot_ops/sessions')).toHaveLength(1)
})

function mobileChat() {
  vi.stubGlobal('matchMedia', () => ({
    matches: true,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }))
  // jsdom does not implement the native dialog methods.
  const prototype = HTMLDialogElement.prototype
  if (!prototype.showModal) {
    prototype.showModal = function () {
      this.open = true
    }
    prototype.close = function () {
      this.open = false
    }
    onTestFinished(() => {
      Reflect.deleteProperty(prototype, 'showModal')
      Reflect.deleteProperty(prototype, 'close')
    })
  }
  const user = userEvent.setup()
  const session = botSession('original', '查日志')
  const calls = installFetch((url) => {
    if (url === '/api/sessions') return json(200, { sessions: [session] })
    if (url === '/api/sessions/original') {
      return json(200, {
        session,
        requests: [requestRecord('original', 'req_a', '原任务')],
        events: [],
      })
    }
    if (url === '/api/bots') {
      return json(200, {
        bots: [bot(), bot({ id: 'other', name: '备用助手', environment_id: 'env_remote_bob' })],
      })
    }
    if (url === '/api/bots/bot_ops/sessions') return json(200, { sessions: [session] })
    throw new Error('unexpected request ' + url)
  })
  render(<Harness environments={offlineEnvironments} />)
  const button = (name: string | RegExp) => screen.getByRole('button', { name })
  return { user, button, calls }
}

test('mobile_open_bot_from_session', async () => {
  const { user, button, calls } = mobileChat()
  await user.click(button('会话'))
  await user.click(await screen.findByRole('button', { name: /查日志/ }))
  expect(await screen.findByText('原任务')).toBeTruthy()
  await user.click(button('Bot'))
  const dialog = screen.getByRole('dialog', { name: '选择 Bot' })
  await user.click(await within(dialog).findByRole('radio', { name: /运维助手/ }))
  expect(isDisabled(button('进入对话'))).toBe(true)
  await user.click(within(dialog).getByRole('radio', { name: /新建会话/ }))
  await user.click(button('进入对话'))
  expect(screen.queryByRole('dialog')).toBeNull()
  const selected = screen.getByRole('radio', { name: /新建会话/ })
  expect(selected).toHaveProperty('checked', true)
  await user.click(button('Bot'))
  const next = within(screen.getByRole('dialog'))
  expect(isDisabled(button('进入对话'))).toBe(true)
  await user.click(await next.findByRole('radio', { name: /备用助手/ }))
  await user.click(button('返回对话'))
  expect(screen.getByRole('radio', { name: /新建会话/ })).toBe(selected)
  expect(selected).toHaveProperty('checked', true)
  expect(posts(calls)).toHaveLength(0)
})

test('cancel_keeps_original_draft', async () => {
  const { user, button, calls } = mobileChat()
  await user.click(button('会话'))
  await user.click(await screen.findByRole('button', { name: /查日志/ }))
  expect(await screen.findByText('原任务')).toBeTruthy()
  const message = screen.getByRole('textbox', { name: '消息' })
  await user.type(message, '别丢这句')
  const history = screen.getByRole('region', { name: '消息历史' })
  history.scrollTop = 75
  await user.click(button('Bot'))
  await user.click(await screen.findByRole('radio', { name: /备用助手.*运行环境离线/ }))
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  history.scrollTop = 120
  await user.click(button('返回对话'))
  expect(history.scrollTop).toBe(75)
  expect(screen.getByText('原任务')).toBeTruthy()
  expect(message).toHaveProperty('value', '别丢这句')
  await user.click(button('Bot'))
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  expect(isDisabled(button('进入对话'))).toBe(true)
  await user.click(await screen.findByRole('radio', { name: /查日志/ }))
  await user.click(button('进入对话'))
  expect(screen.getByRole('radio', { name: /查日志/ })).toHaveProperty('checked', true)
  await user.click(button('会话'))
  await user.click(button(/查日志/))
  expect(await screen.findByText('原任务')).toBeTruthy()
  expect(message).toHaveProperty('value', '别丢这句')
  expect(posts(calls)).toHaveLength(0)
})

test('窄屏阅读历史时可从对话导航回到底部，焦点回到消息，草稿保留', async () => {
  vi.stubGlobal('ResizeObserver', class {
    observe() {}
    disconnect() {}
  })
  const { user, button, calls } = mobileChat()
  await user.click(button('会话'))
  await user.click(await screen.findByRole('button', { name: /查日志/ }))
  await screen.findByText('原任务')
  const message = screen.getByRole('textbox', { name: '消息' })
  await user.type(message, '继续检查')
  const history = screen.getByRole('region', { name: '消息历史' })
  Object.defineProperties(history, { scrollHeight: { value: 900 }, clientHeight: { value: 300 } })
  history.scrollTop = 75
  fireEvent.scroll(history)
  const nav = within(screen.getByRole('navigation', { name: '对话导航' }))
  await user.click(nav.getByRole('button', { name: '回到底部' }))
  expect(document.activeElement).toBe(history)
  expect(history.scrollTop).toBe(history.scrollHeight)
  expect(message).toHaveProperty('value', '继续检查')
  expect(posts(calls)).toHaveLength(0)
})

test('narrow_keyboard_navigation', async () => {
  const { user, button, calls } = mobileChat()
  for (const name of ['会话', 'Bot']) {
    const trigger = button(name)
    trigger.focus()
    await user.keyboard('{Enter}')
    const dialog = screen.getByRole('dialog')
    button('返回对话').focus()
    await user.tab()
    expect(dialog.contains(document.activeElement)).toBe(true)
    // Native dialogs dispatch cancel on Escape.
    fireEvent(dialog, new Event('cancel', { cancelable: true }))
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(document.activeElement).toBe(trigger)
  }
  expect(posts(calls)).toHaveLength(0)
})

test('窄屏预览只允许返回或确认，改用普通目标须从已确认的 Bot 会话退出', async () => {
  const { user, button, calls } = mobileChat()
  await user.click(button('Bot'))
  await user.click(await screen.findByRole('radio', { name: /运维助手/ }))
  await user.click(screen.getByRole('radio', { name: /继续最近会话/ }))
  await user.click(await screen.findByRole('radio', { name: /查日志/ }))
  await user.click(button('进入对话'))
  const message = screen.getByRole('textbox', { name: '消息' })
  await user.type(message, '待核对')
  expect(isDisabled(button('发送'))).toBe(false)

  await user.click(button('Bot'))
  const preview = within(screen.getByRole('dialog'))
  await preview.findByRole('radio', { name: /运维助手/ })
  expect(preview.queryByRole('button', { name: '改用普通目标' })).toBeNull()
  await user.click(button('返回对话'))
  expect(screen.getByRole('radio', { name: /查日志/ })).toHaveProperty('checked', true)
  expect(message).toHaveProperty('value', '待核对')

  await user.click(button('改用普通目标'))
  expect(screen.getByRole('region', { name: '发送前目标选择' })).toBeTruthy()
  expect(isDisabled(button('发送'))).toBe(true)
  expect(message).toHaveProperty('value', '待核对')
  expect(posts(calls)).toHaveLength(0)
})

test('unsupported_tool_shows_reason', async () => {
  const user = userEvent.setup()
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [bot()] })
    if (url === '/api/sessions' && init?.method === 'POST') {
      return json(422, { error: 'capability_unsupported', state: 'failed' })
    }
    if (url === '/api/sessions') return json(200, { sessions: [] })
    throw new Error('unexpected request ' + url)
  })
  render(<Harness />)
  await enterBotModeAndPick(user)
  await user.click(screen.getByRole('radio', { name: /新建会话/ }))
  const draft = screen.getByRole('textbox', { name: '消息' })
  await user.type(draft, '先核对')
  await user.click(screen.getByRole('button', { name: '发送' }))
  expect(await screen.findByText(/当前目标不支持 Bot 职责说明/)).toBeTruthy()
  expect(draft).toHaveProperty('value', '先核对')
  expect(posts(calls)).toHaveLength(1)
  expect(screen.queryByText(/先看日志再动手/)).toBeNull()
})
