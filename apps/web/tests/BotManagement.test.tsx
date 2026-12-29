import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { BotManagement, type Bot, type BotManagementProps } from '../src/BotManagement'
import type { TargetEnvironment } from '../src/TargetSelection'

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

const CSRF = 'csrf-token-123'

const environments: TargetEnvironment[] = [
  {
    id: 'env_laptop_alice',
    device_name: 'laptop',
    system_account: 'alice',
    status: 'online',
    connection_generation: 1,
  },
]

function botRecord(overrides: Partial<Bot> = {}): Bot {
  return {
    id: 'bot_ops',
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    canonical_directory: '/real/work/ops',
    connection_generation: 1,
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

const writes = (calls: FetchCall[]) => calls.filter((call) => call.method !== 'GET')
const listReads = (calls: FetchCall[]) =>
  calls.filter((call) => call.url === '/api/bots' && call.method === 'GET')

// TargetSelection talks to the real target-check endpoints; only the network
// boundary is faked.
function targetApi(url: string, init?: RequestInit): Response | null {
  const instances = /^\/api\/environments\/([^/]+)\/instances$/.exec(url)
  if (instances) {
    const environmentId = decodeURIComponent(instances[1]!)
    return json(200, {
      environment: { id: environmentId, connection_generation: 1 },
      instances: [
        {
          id: 'opencode-work',
          tool: 'opencode',
          tool_label: 'OpenCode',
          system_account: 'alice',
          status: 'available',
        },
      ],
    })
  }
  const check = /^\/api\/environments\/([^/]+)\/target\/check$/.exec(url)
  if (check && init?.method === 'POST') {
    expect(init.credentials).toBe('same-origin')
    expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
    const body = JSON.parse(String(init.body)) as { instance_id: string; directory: string }
    return json(200, {
      target: {
        environment_id: decodeURIComponent(check[1]!),
        instance_id: body.instance_id,
        directory: body.directory,
        canonical_directory: `/real${body.directory}`,
        connection_generation: 1,
      },
      models: [
        { provider_id: 'litellm', id: 'glm--glm-5.4', name: 'GLM 5.4', variants: [], tools: true },
      ],
    })
  }
  return null
}

function renderPage(props: Partial<BotManagementProps> = {}) {
  const onSessionExpired = vi.fn()
  const merged: BotManagementProps = {
    environments,
    csrfToken: CSRF,
    connection: 'connected',
    onSessionExpired,
    ...props,
  }
  const view = render(<BotManagement {...merged} />)
  return {
    onSessionExpired,
    rerender: (next: Partial<BotManagementProps>) =>
      view.rerender(<BotManagement {...merged} {...next} />),
  }
}

async function selectEnvironment(user: ReturnType<typeof userEvent.setup>) {
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await user.click(target.getByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice.*env_laptop_alice/ }))
}

async function enterDirectory(user: ReturnType<typeof userEvent.setup>, directory: string) {
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), directory)
}

async function selectTarget(user: ReturnType<typeof userEvent.setup>, directory: string) {
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await selectEnvironment(user)
  await enterDirectory(user, directory)
  await user.click(target.getByRole('button', { name: '校验目录' }))
  await target.findByText(`实际目录：「/real${directory}」`)
  await user.click(target.getByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /GLM 5\.4.*glm--glm-5\.4/ }))
}

// The repo does not use jest-dom matchers; inspect the DOM property directly.
function isDisabled(element: HTMLElement) {
  return (element as HTMLButtonElement | HTMLInputElement).disabled === true
}

function expectDisabled(element: HTMLElement) {
  expect(isDisabled(element)).toBe(true)
}

function expectEnabled(element: HTMLElement) {
  expect(isDisabled(element)).toBe(false)
}

async function clickWhenEnabled(user: ReturnType<typeof userEvent.setup>, element: HTMLElement) {
  await waitFor(() => expect(isDisabled(element)).toBe(false))
  await user.click(element)
}

beforeEach(() => {
  window.history.replaceState(null, '', '/')
})

afterEach(async () => {
  cleanup()
  // Drain jsdom rendering callbacks before restoring the clock for later pickers.
  if (vi.isFakeTimers()) {
    await vi.runOnlyPendingTimersAsync()
    vi.useRealTimers()
  }
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

test('bot_management_renders_loading_empty_and_error', async () => {
  const user = userEvent.setup()
  const first = deferred<Response>()
  let mode: 'deferred' | 'ok' | 'server' | 'network' | 'forbidden' | 'unauthenticated' | 'malformed' =
    'deferred'
  const calls = installFetch((url) => {
    if (url !== '/api/bots') throw new Error('unexpected request ' + url)
    switch (mode) {
      case 'deferred':
        return first.promise
      case 'server':
        return json(500, { error: 'internal_error' })
      case 'network':
        throw new TypeError('Failed to fetch')
      case 'forbidden':
        return json(403, { error: 'forbidden' })
      case 'unauthenticated':
        return json(401, { error: 'unauthenticated' })
      case 'malformed':
        return json(200, { bots: [{ id: 'bot_broken' }] })
      default:
        return json(200, { bots: [] })
    }
  })

  renderPage()
  expect(screen.getByText('正在加载 Bot 列表…')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '新建 Bot' })).toBeNull()

  await act(async () => {
    first.resolve(json(200, { bots: [] }))
  })
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()
  expect(screen.getByText(/点击「新建 Bot」保存第一个默认目标/)).toBeTruthy()
  expect(screen.getByRole('button', { name: '新建 Bot' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
  for (const call of listReads(calls)) {
    expect(call.init?.credentials).toBe('same-origin')
  }

  cleanup()
  mode = 'server'
  renderPage()
  expect(await screen.findByText('服务暂时不可用，无法加载 Bot 列表，请稍后重试。')).toBeTruthy()
  expect(screen.queryByText('正在加载 Bot 列表…')).toBeNull()
  expect(screen.queryByRole('button', { name: '新建 Bot' })).toBeNull()
  mode = 'ok'
  await user.click(screen.getByRole('button', { name: '重试加载 Bot 列表' }))
  expect(await screen.findByText('暂无 Bot')).toBeTruthy()

  cleanup()
  mode = 'network'
  renderPage()
  expect(await screen.findByText('无法连接服务器，加载 Bot 列表失败，请检查网络后重试。')).toBeTruthy()

  cleanup()
  mode = 'forbidden'
  renderPage()
  expect(await screen.findByText('当前账号没有权限管理 Bot，无法加载 Bot 列表。')).toBeTruthy()

  cleanup()
  mode = 'malformed'
  renderPage()
  expect(await screen.findByText('服务暂时不可用，无法加载 Bot 列表，请稍后重试。')).toBeTruthy()
  expect(screen.queryByText('bot_broken')).toBeNull()

  cleanup()
  mode = 'unauthenticated'
  const expired = renderPage()
  await waitFor(() => expect(expired.onSessionExpired).toHaveBeenCalledTimes(1))
  expect(screen.queryByText('服务暂时不可用，无法加载 Bot 列表，请稍后重试。')).toBeNull()
})

function installCreateApi(stored: Bot[], create: (init: RequestInit) => Response) {
  return installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') {
      return json(200, { bots: stored })
    }
    const target = targetApi(url, init)
    if (target) return target
    if (url === '/api/bots' && init?.method === 'POST') {
      expect(init.credentials).toBe('same-origin')
      expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
      expect(new Headers(init.headers).get('Content-Type')).toBe('application/json')
      return create(init)
    }
    throw new Error('unexpected request ' + url)
  })
}

function catalog(size = 0, directory = '/work') {
  return json(200, {
    target: {
      environment_id: 'env_laptop_alice', instance_id: 'opencode-work',
      directory, canonical_directory: `/real${directory}`, connection_generation: 1,
    },
    models: Array.from({ length: size }, (_, i) => ({
      provider_id: 'lab', id: String(i), name: `Model ${i}`, tools: true,
    })),
  })
}

async function checkEmptyCatalog(next: () => Response | Promise<Response>) {
  const user = userEvent.setup()
  let checks = 0
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [] })
    if (url.endsWith('/target/check')) return ++checks === 1 ? catalog() : next()
    return targetApi(url, init)!
  })
  const page = renderPage()
  await user.click(await screen.findByRole('button', { name: '新建 Bot' }))
  await selectEnvironment(user)
  await enterDirectory(user, '/work')
  vi.useFakeTimers()
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '校验目录' })) })
  return { ...page, user, checks: () => writes(calls) }
}

test('empty_model_catalog_rechecks_once_and_offers_all_models_without_auto_selection', async () => {
  const { checks, user } = await checkEmptyCatalog(() => catalog(19))
  await act(() => vi.advanceTimersByTimeAsync(1999))
  expect(checks()).toHaveLength(1)
  await act(() => vi.advanceTimersByTimeAsync(1))
  expect(checks()).toHaveLength(2)
  expect(checks()[1]?.init?.body).toEqual(checks()[0]?.init?.body)
  expect((screen.getByLabelText('工作目录') as HTMLInputElement).value).toBe('/work')
  await act(() => vi.runOnlyPendingTimersAsync())
  vi.useRealTimers()
  await user.click(screen.getByRole('combobox', { name: '模型' }))
  expect(await screen.findAllByRole('option')).toHaveLength(19)
  expect(screen.queryByRole('option', { selected: true })).toBeNull()
  await user.click(screen.getByRole('option', { name: /Model 18/ }))
  expect(screen.getByText(/已选模型：提供方 lab · 模型 ID 18/)).toBeTruthy()
})

test.each([true, false])('empty_model_catalog_stops_after_one_retry_manual=%s', async (manual) => {
  const { checks } = await checkEmptyCatalog(() => catalog())
  expect(screen.getByText(/2 秒后自动复查/)).toBeTruthy()
  if (manual) {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '重试读取模型' })) })
  } else {
    await act(() => vi.advanceTimersByTimeAsync(2000))
  }
  expect(screen.getByText(/检查.*提供方/)).toBeTruthy()
  await act(() => vi.advanceTimersByTimeAsync(6000))
  expect(checks()).toHaveLength(2)
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '重试读取模型' })) })
  await act(() => vi.advanceTimersByTimeAsync(6000))
  expect(checks()).toHaveLength(3)
})

test.each(['offline', 'pagehide', 'directory'])('empty_model_catalog_cancels_pending_retry_on_%s', async (reason) => {
  const { checks } = await checkEmptyCatalog(() => catalog(0, '/other'))
  if (reason === 'directory') {
    fireEvent.change(screen.getByLabelText('工作目录'), { target: { value: '/other' } })
  } else {
    fireEvent(window, new Event(reason))
  }
  await act(() => vi.advanceTimersByTimeAsync(3000))
  expect(checks()).toHaveLength(1)
  expect(screen.queryByText(/自动复查/)).toBeNull()
  if (reason === 'directory') {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '校验目录' })) })
    await act(() => vi.advanceTimersByTimeAsync(2000))
    expect(checks()).toHaveLength(3)
    expect(screen.getByText(/检查.*提供方/)).toBeTruthy()
  }
})

test('empty_model_catalog_stops_when_recheck_fails', async () => {
  const { checks } = await checkEmptyCatalog(() => json(504, { error: 'target_timeout' }))
  await act(() => vi.advanceTimersByTimeAsync(2000))
  expect(screen.getByRole('alert').textContent).toContain('目录校验超时')
  await act(() => vi.advanceTimersByTimeAsync(6000))
  expect(checks()).toHaveLength(2)
})

test.each(['close', 'offline', 'pagehide'])('empty_model_catalog_discards_inflight_recheck_on_%s', async (reason) => {
  const late = deferred<Response>()
  const next = vi.fn(async () => catalog()).mockImplementationOnce(() => late.promise)
  const { onSessionExpired, checks } = await checkEmptyCatalog(next)
  await act(() => vi.advanceTimersByTimeAsync(2000))
  expect(checks()).toHaveLength(2)
  if (reason === 'close') {
    fireEvent.click(screen.getByRole('button', { name: '取消' }))
    expect(screen.queryByLabelText('工作目录')).toBeNull()
  } else {
    fireEvent(window, new Event(reason))
  }
  await act(async () => late.resolve(json(401, { error: 'unauthenticated' })))
  expect(onSessionExpired).not.toHaveBeenCalled()
  if (reason === 'close') return

  fireEvent(window, new Event(reason === 'offline' ? 'online' : 'pageshow'))
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '校验目录' })) })
  await act(() => vi.advanceTimersByTimeAsync(4000))
  expect(checks()).toHaveLength(3)
  expect(checks()[2]?.init?.body).toEqual(checks()[0]?.init?.body)
  expect(screen.getByText(/检查.*提供方/)).toBeTruthy()
})

test('bot_management_creates_bot_from_trimmed_target_payload', async () => {
  const user = userEvent.setup()
  const stored: Bot[] = []
  const calls = installCreateApi(stored, (init) => {
    const body = JSON.parse(String(init.body)) as Record<string, unknown>
    const bot = botRecord({
      id: 'bot_new',
      name: body.name as string,
      prompt: body.prompt as string,
      version: 1,
      created_at: 1700000010,
      updated_at: 1700000010,
    })
    stored.push(bot)
    return json(201, { bot })
  })

  renderPage()
  await screen.findByText('暂无 Bot')
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  const editor = screen.getByRole('region', { name: '创建 Bot' })
  const submit = within(editor).getByRole('button', { name: '创建 Bot' })
  const nameInput = within(editor).getByLabelText('名称')
  expectDisabled(submit)
  expect(within(editor).getByRole('region', { name: '发送前目标选择' })).toBeTruthy()

  await user.type(nameInput, '   ')
  expectDisabled(submit)
  await user.clear(nameInput)
  await user.type(nameInput, '运维助手')
  expectDisabled(submit)
  await selectTarget(user, '/work/ops')
  await user.type(within(editor).getByLabelText('提示词'), '先看日志再动手')
  await clickWhenEnabled(user, submit)
  expect(await screen.findByText('已创建 Bot「运维助手」。')).toBeTruthy()

  const create = writes(calls).find((call) => call.url === '/api/bots' && call.method === 'POST')!
  expect(create.init?.credentials).toBe('same-origin')
  expect(new Headers(create.init?.headers).get('X-CSRF-Token')).toBe(CSRF)
  expect(new Headers(create.init?.headers).get('Content-Type')).toBe('application/json')
  const body = JSON.parse(String(create.init?.body)) as Record<string, unknown>
  // Only the whitelisted CreateBotPayload keys are sent; the trimmed ChatTarget
  // fields (canonicalDirectory, deviceName, systemAccount, toolLabel) never are.
  expect(body).toStrictEqual({
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    connection_generation: 1,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手',
  })
  expect(body).not.toHaveProperty('canonical_directory')
  expect(body).not.toHaveProperty('canonicalDirectory')
  expect(body).not.toHaveProperty('deviceName')
  expect(body).not.toHaveProperty('systemAccount')
  expect(body).not.toHaveProperty('toolLabel')
  expect(body).not.toHaveProperty('expected_version')
  expect(screen.queryByRole('region', { name: '创建 Bot' })).toBeNull()
  expect(screen.getByText('bot_new')).toBeTruthy()
  expect(screen.getByText('启用')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()

  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  const nextEditor = within(screen.getByRole('region', { name: '创建 Bot' }))
  expect(nextEditor.getByLabelText('名称')).toHaveProperty('value', '')
  expect(nextEditor.getByLabelText('提示词')).toHaveProperty('value', '')
  expectDisabled(nextEditor.getByRole('button', { name: '创建 Bot' }))
})

test('bot_management_keeps_create_draft_across_errors_and_session_expiry', async () => {
  const user = userEvent.setup()
  let failure = json(422, { error: 'invalid_name' })
  installCreateApi([botRecord({ id: 'bot_new', version: 1 })], () => failure)
  const page = renderPage()
  await screen.findByText('bot_new')

  // Field errors keep the submitted values so the user can fix and retry.
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  const retryEditor = screen.getByRole('region', { name: '创建 Bot' })
  const retrySubmit = within(retryEditor).getByRole('button', { name: '创建 Bot' })
  const retryName = within(retryEditor).getByLabelText('名称')
  await user.type(retryName, ' bad name ')
  await selectTarget(user, '/work/ops')
  await user.type(within(retryEditor).getByLabelText('提示词'), '再试一次')
  await clickWhenEnabled(user, retrySubmit)
  expect(await screen.findByText(/名称无效：需为 1–128 个字符/)).toBeTruthy()
  expect(retryName).toHaveProperty('value', ' bad name ')
  expect(within(retryEditor).getByLabelText('提示词')).toHaveProperty('value', '再试一次')

  failure = json(422, { error: 'invalid_prompt' })
  await clickWhenEnabled(user, retrySubmit)
  expect(await screen.findByText(/提示词无效/)).toBeTruthy()

  failure = json(409, { error: 'name_taken' })
  await user.clear(retryName)
  await user.type(retryName, '运维助手')
  await clickWhenEnabled(user, retrySubmit)
  expect(await screen.findByText(/名称已被其他 Bot 占用/)).toBeTruthy()
  expect(retryName).toHaveProperty('value', '运维助手')

  failure = json(401, { error: 'unauthenticated' })
  await clickWhenEnabled(user, retrySubmit)
  await waitFor(() => expect(page.onSessionExpired).toHaveBeenCalledTimes(1))
  expect(within(retryEditor).getByLabelText('提示词')).toHaveProperty('value', '再试一次')
})

test('bot_management_submits_expected_version', async () => {
  const user = userEvent.setup()
  let bots: Bot[] = [botRecord()]
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    const match = /^\/api\/bots\/([^/]+)(?:\/(disable|enable))?$/.exec(url)
    if (!match || !init) throw new Error('unexpected request ' + url)
    expect(init.credentials).toBe('same-origin')
    expect(new Headers(init.headers).get('X-CSRF-Token')).toBe(CSRF)
    expect(new Headers(init.headers).get('Content-Type')).toBe('application/json')
    const body = JSON.parse(String(init.body)) as Record<string, unknown>
    const current = bots.find((bot) => bot.id === match[1])!
    let next: Bot
    if (match[2] === 'disable' || match[2] === 'enable') {
      expect(init.method).toBe('POST')
      expect(body).toStrictEqual({ expected_version: current.version })
      next = botRecord({
        ...current,
        status: match[2] === 'disable' ? 'disabled' : 'enabled',
        version: current.version + 1,
      })
    } else if (init.method === 'PATCH') {
      expect(body.expected_version).toBe(current.version)
      next = botRecord({
        ...current,
        name: body.name as string,
        prompt: body.prompt as string,
        directory: body.directory as string,
        version: current.version + 1,
      })
    } else if (init.method === 'DELETE') {
      expect(body).toStrictEqual({ expected_version: current.version })
      next = botRecord({
        ...current,
        status: 'deleted',
        deleted_at: 1700000020,
        version: current.version + 1,
      })
    } else {
      throw new Error('unexpected request ' + init.method + ' ' + url)
    }
    bots = bots.map((bot) => (bot.id === next.id ? next : bot))
    return json(200, { bot: next })
  })

  renderPage()
  const row = () => screen.getByText('bot_ops').closest('li')!
  await screen.findByText('bot_ops')
  expect(within(row()).getByText('版本 3')).toBeTruthy()
  expect(within(row()).getByText('启用')).toBeTruthy()

  // Edit: the form keeps the stored target and sends expected_version with the
  // full configuration; TargetSelection is not mounted by default.
  await user.click(within(row()).getByRole('button', { name: '编辑' }))
  const editor = screen.getByRole('region', { name: '编辑 Bot' })
  expect(within(editor).getByLabelText('名称')).toHaveProperty('value', '运维助手')
  expect(within(editor).getByLabelText('提示词')).toHaveProperty('value', '先看日志再动手')
  const current = within(editor).getByRole('region', { name: '当前目标' })
  expect(within(current).getByText('env_laptop_alice')).toBeTruthy()
  expect(within(current).getByText('opencode-work')).toBeTruthy()
  expect(within(current).getByText('/real/work/ops')).toBeTruthy()
  expect(within(current).getByText('litellm / glm--glm-5.4 · default')).toBeTruthy()
  expect(within(editor).queryByRole('region', { name: '发送前目标选择' })).toBeNull()
  await user.type(within(editor).getByLabelText('提示词'), '，再确认')
  await clickWhenEnabled(user, within(editor).getByRole('button', { name: '保存修改' }))
  expect(await screen.findByText('已保存 Bot「运维助手」的修改。')).toBeTruthy()
  const patch = writes(calls).find((call) => call.method === 'PATCH')!
  expect(patch.url).toBe('/api/bots/bot_ops')
  expect(JSON.parse(String(patch.init?.body))).toStrictEqual({
    expected_version: 3,
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    connection_generation: 1,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手，再确认',
  })
  expect(screen.queryByRole('region', { name: '编辑 Bot' })).toBeNull()
  expect(within(row()).getByText('版本 4')).toBeTruthy()

  await user.click(within(row()).getByRole('button', { name: '禁用' }))
  expect(
    await screen.findByText('已禁用 Bot「运维助手」，不能再用于新会话；已有会话不受影响。'),
  ).toBeTruthy()
  const disable = writes(calls).find((call) => call.url.endsWith('/disable'))!
  expect(disable.url).toBe('/api/bots/bot_ops/disable')
  expect(JSON.parse(String(disable.init?.body))).toStrictEqual({ expected_version: 4 })
  expect(within(row()).getByText('已禁用')).toBeTruthy()
  expect(within(row()).queryByRole('button', { name: '禁用' })).toBeNull()
  expect(within(row()).getByRole('button', { name: '启用' })).toBeTruthy()

  await user.click(within(row()).getByRole('button', { name: '启用' }))
  expect(await screen.findByText('已启用 Bot「运维助手」，可以再次用于新会话。')).toBeTruthy()
  const enable = writes(calls).find((call) => call.url.endsWith('/enable'))!
  expect(JSON.parse(String(enable.init?.body))).toStrictEqual({ expected_version: 5 })
  expect(within(row()).getByText('启用')).toBeTruthy()

  // Delete needs an explicit confirmation and carries the JSON body too.
  expect(writes(calls).some((call) => call.method === 'DELETE')).toBe(false)
  await user.click(within(row()).getByRole('button', { name: '删除' }))
  await user.click(await screen.findByRole('button', { name: '确认删除' }))
  expect(await screen.findByText('已删除 Bot「运维助手」；历史会话保留，名称继续占用。')).toBeTruthy()
  const remove = writes(calls).find((call) => call.method === 'DELETE')!
  expect(remove.url).toBe('/api/bots/bot_ops')
  expect(JSON.parse(String(remove.init?.body))).toStrictEqual({ expected_version: 6 })
  expect(within(row()).getByText('已删除')).toBeTruthy()
  expect(within(row()).queryByRole('button')).toBeNull()
  expect(writes(calls).map((call) => `${call.method} ${call.url}`)).toStrictEqual([
    'PATCH /api/bots/bot_ops',
    'POST /api/bots/bot_ops/disable',
    'POST /api/bots/bot_ops/enable',
    'DELETE /api/bots/bot_ops',
  ])
})

test('bot_management_edit_revalidates_target_only_on_demand', async () => {
  const user = userEvent.setup()
  let bots: Bot[] = [botRecord({ environment_id: 'env_server', instance_id: 'archive', memory_mode: 'off' })]
  const patches: Record<string, unknown>[] = []
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    const target = targetApi(url, init)
    if (target) return target
    if (url === '/api/bots/bot_ops' && init?.method === 'PATCH') {
      const body = JSON.parse(String(init.body)) as Record<string, unknown>
      patches.push(body)
      const next = botRecord({
        ...(bots[0] as Bot),
        environment_id: body.environment_id as string,
        directory: body.directory as string,
        instance_id: body.instance_id as string,
        connection_generation: body.connection_generation as number,
        model: body.model as Bot['model'],
        version: (body.expected_version as number) + 1,
      })
      bots = [next]
      return json(200, { bot: next })
    }
    throw new Error('unexpected request ' + url)
  })

  renderPage({
    environments: [
      ...environments,
      { ...environments[0]!, id: 'env_server', device_name: 'server', connection_generation: 3 },
    ],
  })
  await user.click(await screen.findByText('跨会话记忆 · 实际状态未知'))
  const memory = () => screen.getByRole('group', { name: '跨会话记忆' }).textContent
  expect(memory()).toContain('env_server · archive · 连接代次 3')
  await user.click(within(screen.getByText('bot_ops').closest('li')!).getByRole('button', { name: '编辑' }))
  const editor = screen.getByRole('region', { name: '编辑 Bot' })
  const save = within(editor).getByRole('button', { name: '保存修改' })
  expectEnabled(save)

  await user.click(within(editor).getByRole('button', { name: '重新校验目标' }))
  const selection = within(editor).getByRole('region', { name: '发送前目标选择' })
  expect(selection).toBeTruthy()
  expect(editor.textContent).toMatch(/更换运行环境或实例.*重新核验并保存.*不能新建会话/)
  expectDisabled(save)
  expect(within(editor).getByText('尚未完成新的目标校验，完成前不能保存修改。')).toBeTruthy()

  // Going back keeps the stored target without sending anything.
  await user.click(within(editor).getByRole('button', { name: '保留原目标' }))
  expect(within(editor).queryByRole('region', { name: '发送前目标选择' })).toBeNull()
  expectEnabled(save)

  await user.click(within(editor).getByRole('button', { name: '重新校验目标' }))
  await selectTarget(user, '/work/ops2')
  await clickWhenEnabled(user, save)
  expect(await screen.findByText('已保存 Bot「运维助手」的修改。')).toBeTruthy()
  expect(await screen.findByText(/目标已更换.*重新核验并保存记忆选择/)).toBeTruthy()
  expect(memory()).toContain('env_laptop_alice · opencode-work · 连接代次 1')
  expect(memory()).not.toMatch(/env_server|archive|已生效/)
  expect(memory()).toContain('实际状态未知')
  expect(calls.map((call) => call.url)).toEqual([
    '/api/bots',
    '/api/environments/env_laptop_alice/instances',
    '/api/environments/env_laptop_alice/target/check',
    '/api/bots/bot_ops',
  ])
  expect(patches).toHaveLength(1)
  expect(patches[0]).toStrictEqual({
    expected_version: 3,
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops2',
    connection_generation: 1,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手',
  })
  expect(patches[0]).not.toHaveProperty('canonical_directory')
  expect(within(screen.getByText('bot_ops').closest('li')!).getByText('/work/ops2')).toBeTruthy()
})

test('bot_management_surfaces_target_check_offline_conflict_disable_delete_forbidden', async () => {
  const user = userEvent.setup()
  let bots: Bot[] = [
    botRecord(),
    botRecord({ id: 'bot_old', name: '旧助手', status: 'deleted', deleted_at: 1700000005, version: 2 }),
  ]
  let nextResponse: () => Response = () => json(500, { error: 'internal_error' })
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    if (init && init.method !== 'GET' && /^\/api\/bots\/bot_ops(\/(disable|enable))?$/.test(url)) {
      return nextResponse()
    }
    throw new Error('unexpected request ' + url)
  })

  const page = renderPage({
    environments: [{ ...environments[0]!, status: 'offline', connection_generation: null }],
  })
  await screen.findByText('bot_old')
  // Soft-deleted rows stay visible read-only and never offer write actions.
  const deletedRow = screen.getByText('bot_old').closest('li')!
  expect(within(deletedRow).getByText('已删除')).toBeTruthy()
  expect(within(deletedRow).queryByRole('button')).toBeNull()
  const row = screen.getByText('bot_ops').closest('li')!
  expect(within(row).getByText('运行环境离线')).toBeTruthy()

  const editorFor = async () => {
    await user.click(within(row).getByRole('button', { name: '编辑' }))
    const editor = screen.getByRole('region', { name: '编辑 Bot' })
    expect(await within(editor).findByRole('alert')).toHaveProperty(
      'textContent',
      '该 Bot 的运行环境已离线，保存前无法通过目标校验；恢复在线后再试。',
    )
    return editor
  }

  // Target-check failures reported by the server while saving.
  const editor = await editorFor()
  const save = within(editor).getByRole('button', { name: '保存修改' })
  const targetCases: Array<[number, string, string]> = [
    [409, 'environment_offline', '运行环境已离线，无法校验 Bot 目标；恢复在线后再试。'],
    [409, 'environment_revoked', '运行环境已撤销，无法校验 Bot 目标，请重新选择。'],
    [409, 'target_generation_mismatch', '运行环境连接代次已变化，请重新校验目录后再保存。'],
    [422, 'invalid_directory', '工作目录无效、不存在或不在该实例允许的范围内，请重新校验目录。'],
    [422, 'model_unavailable', '所选模型或思考强度在该目录不可用，请重新校验并选择。'],
    [503, 'target_unavailable', '目标运行环境当前不可用或连接已断开，请稍后重试。'],
    [504, 'target_timeout', '目标校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。'],
    [502, 'target_mismatch', '返回结果与提交的目标不一致，已停止保存，请重新校验目录。'],
    [400, 'invalid_target', '目标配置无效，请重新选择实例、目录或模型。'],
    [400, 'invalid_bot', 'Bot 配置无效，请检查名称、目标与模型后重试。'],
  ]
  for (const [status, code, message] of targetCases) {
    nextResponse = () => json(status, { error: code })
    await clickWhenEnabled(user, save)
    expect(await screen.findByText(message)).toBeTruthy()
    expect(within(editor).getByLabelText('提示词')).toHaveProperty('value', '先看日志再动手')
  }
  const readsBeforeConflict = listReads(calls).length

  // Version conflict: nothing is saved, the list refreshes, the form keeps input.
  nextResponse = () => json(409, { error: 'bot_version_conflict' })
  await user.type(within(editor).getByLabelText('提示词'), 'X')
  await clickWhenEnabled(user, save)
  expect(
    await screen.findByText(
      '版本冲突：该 Bot 已在其他页面被修改，本次未保存、未覆盖较新的配置；列表已刷新，请取消后重新打开。',
    ),
  ).toBeTruthy()
  expect(within(editor).getByLabelText('提示词')).toHaveProperty('value', '先看日志再动手X')
  expect(listReads(calls).length).toBeGreaterThan(readsBeforeConflict)

  nextResponse = () => json(403, { error: 'forbidden' })
  await clickWhenEnabled(user, save)
  expect(await screen.findByText('当前账号没有权限管理 Bot，操作被拒绝。')).toBeTruthy()

  nextResponse = () => {
    throw new TypeError('Failed to fetch')
  }
  await clickWhenEnabled(user, save)
  expect(await screen.findByText('无法连接服务器，保存 Bot 失败，请检查网络后重试。')).toBeTruthy()
  nextResponse = () => json(500, { error: 'internal_error' })
  await clickWhenEnabled(user, save)
  expect(await screen.findByText('服务暂时不可用，保存 Bot 失败，请稍后重试。')).toBeTruthy()

  // The bot disappeared server-side: the list refreshes and the editor closes.
  nextResponse = () => json(409, { error: 'bot_deleted' })
  await clickWhenEnabled(user, save)
  expect(await screen.findByText('该 Bot 已删除，不能再编辑、启用或删除；已刷新列表。')).toBeTruthy()
  expect(screen.queryByRole('region', { name: '编辑 Bot' })).toBeNull()

  // Lifecycle failures surface next to the list without touching other rows.
  const listCases: Array<[string, () => Response, string]> = [
    ['禁用', () => json(409, { error: 'bot_version_conflict' }), '版本冲突：该 Bot 已在其他页面被修改，本次未保存、未覆盖较新的配置；列表已刷新，请取消后重新打开。'],
    ['禁用', () => json(409, { error: 'bot_deleted' }), '该 Bot 已删除，不能再编辑、启用或删除；已刷新列表。'],
    ['禁用', () => json(403, { error: 'forbidden' }), '当前账号没有权限管理 Bot，操作被拒绝。'],
    ['禁用', () => json(500, { error: 'internal_error' }), '服务暂时不可用，禁用 Bot 失败，请稍后重试。'],
  ]
  for (const [action, respond, message] of listCases) {
    nextResponse = respond
    await clickWhenEnabled(user, within(row).getByRole('button', { name: action }))
    expect(await screen.findByText(message)).toBeTruthy()
    expect(within(row).getByText('启用')).toBeTruthy()
  }
  nextResponse = () => json(404, { error: 'not_found' })
  await user.click(within(row).getByRole('button', { name: '删除' }))
  await clickWhenEnabled(user, await screen.findByRole('button', { name: '确认删除' }))
  expect(await screen.findByText('Bot 不存在或不属于当前账号，已刷新列表。')).toBeTruthy()
  nextResponse = () => json(403, { error: 'forbidden' })
  await user.click(within(row).getByRole('button', { name: '删除' }))
  await clickWhenEnabled(user, await screen.findByRole('button', { name: '确认删除' }))
  expect(await screen.findByText('当前账号没有权限管理 Bot，操作被拒绝。')).toBeTruthy()

  nextResponse = () => json(401, { error: 'unauthenticated' })
  await clickWhenEnabled(user, within(row).getByRole('button', { name: '禁用' }))
  await waitFor(() => expect(page.onSessionExpired).toHaveBeenCalledTimes(1))

  // The realtime channel going down is reported by the page itself.
  cleanup()
  const offline = installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots })
    throw new Error('unexpected request ' + url)
  })
  const reconnecting = renderPage({ connection: 'reconnecting' })
  await screen.findByText('bot_ops')
  expect(screen.getByText('实时连接已断开，运行环境目录可能已过期；重连前无法校验新的目标。')).toBeTruthy()
  await user.click(within(screen.getByText('bot_ops').closest('li')!).getByRole('button', { name: '编辑' }))
  const offlineEditor = screen.getByRole('region', { name: '编辑 Bot' })
  expectDisabled(within(offlineEditor).getByRole('button', { name: '重新校验目标' }))
  reconnecting.rerender({ connection: 'connected' })
  expect(screen.queryByText('实时连接已断开，运行环境目录可能已过期；重连前无法校验新的目标。')).toBeNull()
  expectEnabled(within(offlineEditor).getByRole('button', { name: '重新校验目标' }))
  expect(offline.length).toBe(1)
})

test('bot_management_does_not_duplicate_submit', async () => {
  const user = userEvent.setup()
  let bots: Bot[] = [botRecord()]
  const createResponse = deferred<Response>()
  const disableResponse = deferred<Response>()
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    const target = targetApi(url, init)
    if (target) return target
    if (url === '/api/bots' && init?.method === 'POST') return createResponse.promise
    if (url === '/api/bots/bot_ops/disable') return disableResponse.promise
    throw new Error('unexpected request ' + url)
  })

  renderPage()
  await screen.findByText('bot_ops')
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  const editor = screen.getByRole('region', { name: '创建 Bot' })
  await user.type(within(editor).getByLabelText('名称'), '新助手')
  await selectTarget(user, '/work/ops')
  const submit = within(editor).getByRole('button', { name: '创建 Bot' })
  const form = within(editor).getByLabelText('名称').closest('form')!

  // Two submits in the same tick: the ref lock keeps the second one out.
  fireEvent.submit(form)
  fireEvent.submit(form)
  fireEvent.click(submit)
  const creates = () =>
    writes(calls).filter((call) => call.url === '/api/bots' && call.method === 'POST')
  await waitFor(() => expect(creates()).toHaveLength(1))
  expectDisabled(submit)
  expect(submit.getAttribute('aria-busy')).toBe('true')
  expectDisabled(within(editor).getByLabelText('名称'))
  expectDisabled(within(editor).getByRole('button', { name: '取消' }))
  expectDisabled(screen.getByRole('button', { name: '新建 Bot' }))

  await act(async () => {
    createResponse.resolve(
      json(201, {
        bot: botRecord({ id: 'bot_new', name: '新助手', prompt: '', version: 1 }),
      }),
    )
  })
  expect(await screen.findByText('已创建 Bot「新助手」。')).toBeTruthy()
  await waitFor(() => expect(isDisabled(screen.getByRole('button', { name: '新建 Bot' }))).toBe(false))

  // Double-clicking a lifecycle action sends exactly one request, and other
  // rows' write actions are disabled until it settles.
  const row = screen.getByText('bot_ops').closest('li')!
  const disable = within(row).getByRole('button', { name: '禁用' })
  fireEvent.click(disable)
  fireEvent.click(disable)
  await waitFor(() => expect(writes(calls).filter((call) => call.url.endsWith('/disable'))).toHaveLength(1))
  expect(within(row).getByRole('status')).toHaveProperty('textContent', '正在禁用…')
  expectDisabled(within(row).getByRole('button', { name: '编辑' }))
  expectDisabled(within(row).getByRole('button', { name: '删除' }))
  const otherRow = screen.getByText('bot_new').closest('li')!
  expectDisabled(within(otherRow).getByRole('button', { name: '禁用' }))
  expectDisabled(within(otherRow).getByRole('button', { name: '删除' }))
  expect(screen.getByText('正在提交，完成前暂不能执行其他修改。')).toBeTruthy()

  await act(async () => {
    disableResponse.resolve(json(200, { bot: botRecord({ status: 'disabled', version: 4 }) }))
  })
  expect(await screen.findByText('已禁用 Bot「运维助手」，不能再用于新会话；已有会话不受影响。')).toBeTruthy()
  await waitFor(() => expect(isDisabled(screen.getByRole('button', { name: '新建 Bot' }))).toBe(false))
  expect(screen.queryByText('正在提交，完成前暂不能执行其他修改。')).toBeNull()
  expectEnabled(within(otherRow).getByRole('button', { name: '删除' }))
})

test('bot_management_closes_editor_after_deleting_edited_bot_and_sends_no_patch', async () => {
  const user = userEvent.setup()
  let bots: Bot[] = [
    botRecord(),
    botRecord({ id: 'bot_other', name: '备用助手', version: 2 }),
    botRecord({ id: 'bot_third', name: '第三个助手', version: 5 }),
  ]
  const deleteResponse = deferred<Response>()
  let nextDisable: () => Response = () => json(500, { error: 'internal_error' })
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    const match = /^\/api\/bots\/([^/]+)(?:\/(disable|enable))?$/.exec(url)
    if (!match || !init) throw new Error('unexpected request ' + url)
    if (match[2]) return nextDisable()
    if (init.method !== 'DELETE') throw new Error('unexpected request ' + init.method + ' ' + url)
    const current = bots.find((bot) => bot.id === match[1])!
    expect(JSON.parse(String(init.body))).toStrictEqual({ expected_version: current.version })
    const next = botRecord({
      ...current,
      status: 'deleted',
      deleted_at: 1700000030,
      version: current.version + 1,
    })
    bots = bots.map((bot) => (bot.id === next.id ? next : bot))
    if (next.id === 'bot_ops') return deleteResponse.promise
    return json(200, { bot: next })
  })
  const row = (id: string) => screen.getByText(id).closest('li')!
  const botWrites = () =>
    writes(calls).filter((call) => call.url.startsWith('/api/bots'))
  const editor = () => screen.queryByRole('region', { name: '编辑 Bot' })

  renderPage()
  await screen.findByText('bot_ops')

  // Deleting a different bot keeps the open editor and its draft untouched.
  await user.click(within(row('bot_ops')).getByRole('button', { name: '编辑' }))
  await user.type(within(editor()!).getByLabelText('提示词'), 'X')
  await user.click(within(row('bot_other')).getByRole('button', { name: '删除' }))
  await user.click(await screen.findByRole('button', { name: '确认删除' }))
  expect(await screen.findByText('已删除 Bot「备用助手」；历史会话保留，名称继续占用。')).toBeTruthy()
  expect(within(editor()!).getByLabelText('提示词')).toHaveProperty('value', '先看日志再动手X')

  // Deleting the bot being edited: while the DELETE is in flight the editor
  // stays read-only (cancel disabled too); once it settles the editor closes.
  await user.click(within(row('bot_ops')).getByRole('button', { name: '删除' }))
  await user.click(await screen.findByRole('button', { name: '确认删除' }))
  await waitFor(() => expect(botWrites().map((call) => call.method)).toStrictEqual(['DELETE', 'DELETE']))
  expect(editor()).toBeTruthy()
  expectDisabled(within(editor()!).getByRole('button', { name: '保存修改' }))
  expectDisabled(within(editor()!).getByRole('button', { name: '取消' }))
  await act(async () => {
    deleteResponse.resolve(json(200, { bot: bots.find((bot) => bot.id === 'bot_ops')! }))
  })
  expect(await screen.findByText('已删除 Bot「运维助手」；历史会话保留，名称继续占用。')).toBeTruthy()
  await waitFor(() => expect(editor()).toBeNull())
  expect(document.getElementById('bot-editor-form')).toBeNull()
  expect(within(row('bot_ops')).getByText('已删除')).toBeTruthy()
  expect(within(row('bot_ops')).queryByRole('button')).toBeNull()
  expect(screen.getByRole('button', { name: '新建 Bot' })).toBeTruthy()

  // Rendering and submitting both refuse an editor that points at a deleted
  // bot: a list refresh that reports the edited bot as deleted closes it
  // without any PATCH going out.
  await user.click(within(row('bot_third')).getByRole('button', { name: '编辑' }))
  expect(within(editor()!).getByLabelText('名称')).toHaveProperty('value', '第三个助手')
  bots = bots.map((bot) =>
    bot.id === 'bot_third' ? botRecord({ ...bot, status: 'deleted', deleted_at: 1700000040 }) : bot,
  )
  nextDisable = () => json(409, { error: 'bot_version_conflict' })
  await user.click(within(row('bot_third')).getByRole('button', { name: '禁用' }))
  expect(await screen.findByText(/版本冲突/)).toBeTruthy()
  await waitFor(() => expect(editor()).toBeNull())
  expect(within(row('bot_third')).getByText('已删除')).toBeTruthy()
  expect(within(row('bot_third')).queryByRole('button')).toBeNull()
  expect(botWrites().map((call) => `${call.method} ${call.url}`)).toStrictEqual([
    'DELETE /api/bots/bot_other',
    'DELETE /api/bots/bot_ops',
    'POST /api/bots/bot_third/disable',
  ])
  expect(botWrites().some((call) => call.method === 'PATCH')).toBe(false)
})

function renderDraftPage() {
  const bots = [botRecord(), botRecord({ id: 'bot_other', name: '备用助手', prompt: '别的提示词', version: 2 })]
  const calls = installFetch((url, init) => {
    if (url === '/api/bots' && (init?.method ?? 'GET') === 'GET') return json(200, { bots })
    const target = targetApi(url, init)
    if (target) return target
    throw new Error('unexpected request ' + url)
  })
  renderPage()
  return calls
}

test('bot_management_guards_partial_create_target', async () => {
  const user = userEvent.setup()
  const calls = renderDraftPage()
  const create = () => screen.getByRole('button', { name: '新建 Bot' })
  const edit = () =>
    within(screen.getByText('bot_ops').closest('li')!).getByRole('button', { name: '编辑' })
  await screen.findByText('bot_ops')
  await user.click(create())
  await selectEnvironment(user)
  await user.click(edit())
  const dialog = screen.getByRole('alertdialog', { name: '放弃未保存的修改？' })
  await user.click(within(dialog).getByRole('button', { name: '取消' }))
  await enterDirectory(user, '/work/draft')

  await user.click(create())
  await user.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: '取消' }))
  expect(screen.getByLabelText('工作目录')).toHaveProperty('value', '/work/draft')
  expectDisabled(screen.getByRole('button', { name: '创建 Bot' }))

  await user.click(create())
  await user.click(screen.getByRole('button', { name: '放弃修改' }))
  expect(screen.queryByLabelText('工作目录')).toBeNull()
  await user.click(edit())
  expect(screen.getByLabelText('名称')).toHaveProperty('value', '运维助手')
  expect(writes(calls)).toStrictEqual([])
})

test('bot_management_guards_validated_target_without_text_and_after_directory_change', async () => {
  const user = userEvent.setup()
  const calls = renderDraftPage()
  await user.click(await screen.findByRole('button', { name: '新建 Bot' }))
  await selectTarget(user, '/work/ops')
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  await user.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: '取消' }))
  expect(screen.getByText('实际目录：「/real/work/ops」')).toBeTruthy()

  await user.type(screen.getByLabelText('工作目录'), '2')
  expect(screen.queryByText('实际目录：「/real/work/ops」')).toBeNull()
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  await user.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: '取消' }))
  expect(screen.getByLabelText('工作目录')).toHaveProperty('value', '/work/ops2')
  expect(writes(calls).map((call) => call.url)).toEqual(['/api/environments/env_laptop_alice/target/check'])
})

test('bot_management_guards_target_revalidation', async () => {
  const user = userEvent.setup()
  const calls = renderDraftPage()
  const edit = (id: string) =>
    within(screen.getByText(id).closest('li')!).getByRole('button', { name: '编辑' })
  await screen.findByText('bot_ops')
  await user.click(edit('bot_ops'))
  await user.click(screen.getByRole('button', { name: '重新校验目标' }))
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  await user.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: '取消' }))
  expectDisabled(screen.getByRole('button', { name: '保存修改' }))

  await selectEnvironment(user)
  await enterDirectory(user, '/work/partial')
  await user.click(edit('bot_other'))
  await user.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: '取消' }))
  expect(screen.getByLabelText('工作目录')).toHaveProperty('value', '/work/partial')
  expectDisabled(screen.getByRole('button', { name: '保存修改' }))

  await user.click(screen.getByRole('button', { name: '保留原目标' }))
  await user.click(edit('bot_other'))
  expect(screen.getByLabelText('名称')).toHaveProperty('value', '备用助手')
  expect(writes(calls)).toStrictEqual([])
})

test('bot_management_confirms_before_discarding_unsaved_draft', async () => {
  const user = userEvent.setup()
  const calls = renderDraftPage()
  const row = (id: string) => screen.getByText(id).closest('li')!
  const editor = () => screen.getByRole('region', { name: /Bot$/ })
  const discardDialog = () => screen.getByRole('alertdialog')
  const botWrites = () =>
    writes(calls).filter((call) => call.url.startsWith('/api/bots'))

  await screen.findByText('bot_ops')

  // A clean editor switches rows directly, without a confirmation.
  await user.click(within(row('bot_ops')).getByRole('button', { name: '编辑' }))
  expect(screen.queryByRole('alertdialog')).toBeNull()
  await user.click(within(row('bot_other')).getByRole('button', { name: '编辑' }))
  expect(within(editor()).getByLabelText('名称')).toHaveProperty('value', '备用助手')

  // With an unsaved edit draft, switching asks first; "取消" keeps the draft.
  await user.type(within(editor()).getByLabelText('提示词'), 'X')
  await user.click(within(row('bot_ops')).getByRole('button', { name: '编辑' }))
  expect(await within(discardDialog()).findByText('放弃未保存的修改？')).toBeTruthy()
  await user.click(within(discardDialog()).getByRole('button', { name: '取消' }))
  await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  expect(within(editor()).getByLabelText('名称')).toHaveProperty('value', '备用助手')
  expect(within(editor()).getByLabelText('提示词')).toHaveProperty('value', '别的提示词X')
  expect(screen.queryByText('放弃未保存的修改？')).toBeNull()

  // "放弃修改" drops the draft and loads the other bot.
  await user.click(within(row('bot_ops')).getByRole('button', { name: '编辑' }))
  await user.click(await screen.findByRole('button', { name: '放弃修改' }))
  await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  expect(within(editor()).getByLabelText('名称')).toHaveProperty('value', '运维助手')
  expect(within(editor()).getByLabelText('提示词')).toHaveProperty('value', '先看日志再动手')

  // A dirty edit draft also guards "新建 Bot"; the create form starts empty.
  await user.type(within(editor()).getByLabelText('名称'), '2')
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  await user.click(await screen.findByRole('button', { name: '放弃修改' }))
  const create = screen.getByRole('region', { name: '创建 Bot' })
  expect(within(create).getByLabelText('名称')).toHaveProperty('value', '')
  expect(within(create).getByLabelText('提示词')).toHaveProperty('value', '')
  expect(within(create).queryByRole('region', { name: '发送前目标选择' })).toBeTruthy()

  // A create draft with a validated target is guarded as well.
  await user.type(within(create).getByLabelText('名称'), '新助手')
  await selectTarget(user, '/work/ops')
  await user.click(within(row('bot_other')).getByRole('button', { name: '编辑' }))
  expect(await within(discardDialog()).findByText('放弃未保存的修改？')).toBeTruthy()
  await user.click(within(discardDialog()).getByRole('button', { name: '取消' }))
  await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  expect(within(create).getByLabelText('名称')).toHaveProperty('value', '新助手')
  expect(within(create).getByText('实际目录：「/real/work/ops」')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '新建 Bot' }))
  await user.click(await screen.findByRole('button', { name: '放弃修改' }))
  const reopened = screen.getByRole('region', { name: '创建 Bot' })
  expect(within(reopened).getByLabelText('名称')).toHaveProperty('value', '')
  expect(within(reopened).queryByText('实际目录：「/real/work/ops」')).toBeNull()

  // An empty create form is not a draft: switching back to a row is direct.
  await user.click(within(row('bot_ops')).getByRole('button', { name: '编辑' }))
  expect(screen.queryByRole('alertdialog')).toBeNull()
  expect(within(editor()).getByLabelText('名称')).toHaveProperty('value', '运维助手')
  expect(botWrites()).toStrictEqual([])
})

test.each([undefined, false, 'true', true])(
  'Bot 提示词只信任本次目录校验明确支持，返回值为 %j',
  async (supported) => {
    const user = userEvent.setup()
    installFetch(async (url, init) => {
      if (url === '/api/bots') return json(200, { bots: [] })
      const result = targetApi(url, init)
      if (result && url.endsWith('/target/check')) {
        return json(200, { ...(await result.json()), supports_bot_prompt: supported })
      }
      if (result) return result
      throw new Error('unexpected request ' + url)
    })
    renderPage()
    await user.click(await screen.findByRole('button', { name: '新建 Bot' }))
    await selectTarget(user, '/work/ops')
    expect(screen.queryByText(/当前目标不支持 Bot 职责说明/)).toBeNull()
    await user.type(screen.getByLabelText('提示词'), '只读')
    expect(Boolean(screen.queryByText(/当前目标不支持 Bot 职责说明/))).toBe(supported !== true)
    await user.type(screen.getByLabelText('工作目录'), '2')
    expect(screen.queryByText(/当前目标不支持 Bot 职责说明/)).toBeNull()
  },
)

test('Bot 记忆详情将实测依据与实例状态分开，提示词不能证明记忆生效', async () => {
  const user = userEvent.setup()
  const calls = installFetch(() => json(200, { bots: [botRecord()] }))
  const page = renderPage()
  await user.click(await screen.findByText('跨会话记忆 · 实际状态未知'))
  const details = screen.getByRole('group', { name: '跨会话记忆' })
  expect(details).toHaveProperty('open', true)
  expect(details.textContent).not.toMatch(/已关闭|已启用|已生效/)
  expect(details.textContent).toMatch(/模式选择.*暂不可选.*关闭.*原生.*外部.*混合/)
  expect(details.textContent).toMatch(/未知.*缺少当前实例的记忆能力证明.*未核实配置/)
  expect(details.textContent).toMatch(/受限.*由工具自行管理.*无法保证关闭.*按 Bot 隔离/)
  expect(details.textContent).toContain('Clowder 不提供外部记忆工具')
  expect(details.textContent).toContain('提示词不能证明记忆生效')
  expect(details.textContent).toMatch(/切换目标.*旧记忆可能不可用.*不会自动迁移记忆或删除历史/)
  expect(details.textContent).toMatch(/实验依据.*OpenCode v2\.5\.1.*已证明.*共用实例.*读取.*不代表当前实例/)
  expect(within(details).queryByRole('switch')).toBeNull()
  expect(within(details).queryByRole('button')).toBeNull()
  page.rerender({ environments: [{ ...environments[0]!, connection_generation: 2 }] })
  expect(details.textContent).toMatch(/实际状态未知.*连接代次 2.*连接已变化/)
  expect(details.textContent).not.toMatch(/连接代次 1|已生效/)
  page.rerender({ connection: 'reconnecting' })
  expect(details.textContent).toMatch(/实际状态未知.*连接代次未知/)
  expect(details.textContent).not.toMatch(/连接代次 [12]|已生效/)
  expect(calls).toMatchObject([{ method: 'GET', url: '/api/bots' }])
})

test('Bot 每日提醒只提交 UTC 时间、启停和版本，冲突时重新核对', async () => {
  const user = userEvent.setup()
  const plan = { hour: 0, minute: 5, enabled: true, next_at: 86700 }
  let stored = botRecord({ reminder: null })
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [stored, botRecord({ id: 'legacy' })] })
    if (url !== '/api/bots/bot_ops/reminder' || init?.method !== 'POST') throw Error('unexpected request')
    if (stored.version === 3) {
      stored = botRecord({ version: 4, reminder: plan })
      return json(200, { bot: stored })
    }
    stored = botRecord({ version: 5, reminder: { ...plan, enabled: false, next_at: null } })
    return json(409, { error: 'bot_version_conflict' })
  })
  renderPage()
  await user.click(await screen.findByText('每日提醒 · 未设置'))
  const time = screen.getByLabelText('提醒时间（UTC）')
  fireEvent.change(time, { target: { value: '00:05' } })
  await user.click(screen.getByRole('button', { name: '保存并启用提醒' }))
  expect(await screen.findByText(/下次 1970-01-02 00:05 UTC/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '暂停提醒' }))
  expect(await screen.findByText(/版本冲突/)).toBeTruthy()
  expect(await screen.findByText('每日提醒 · 00:05 UTC · 已暂停')).toBeTruthy()
  expect(screen.queryByText(/下次 1970/)).toBeNull()
  expect(writes(calls).map(({ init }) => JSON.parse(String(init?.body)))).toEqual([
    { hour: 0, minute: 5, enabled: true, expected_version: 3 },
    { hour: 0, minute: 5, enabled: false, expected_version: 4 },
  ])
  expect(new Headers(writes(calls)[0]!.init?.headers).get('X-CSRF-Token')).toBe(CSRF)
})

test('提醒冲突后再次保存提醒不会把较新的版本套到过期的 Bot 配置草稿上', async () => {
  const user = userEvent.setup()
  let stored = botRecord({ reminder: null })
  const calls = installFetch((url, init) => {
    if (url === '/api/bots') return json(200, { bots: [stored] })
    if (init?.method === 'PATCH') return json(409, { error: 'bot_version_conflict' })
    if (stored.version === 3) {
      stored = botRecord({ name: '另一端的新名称', version: 4, reminder: null })
      return json(409, { error: 'bot_version_conflict' })
    }
    return json(200, { bot: { ...stored, version: 5, reminder: { hour: 0, minute: 5, enabled: true, next_at: 86700 } } })
  })
  renderPage()
  await user.click(await screen.findByRole('button', { name: '编辑' }))
  await user.type(screen.getByLabelText('提示词'), '草稿')
  await user.click(screen.getByText('每日提醒 · 未设置'))
  for (const result of [/另一端的新名称/, /下次 1970-01-02/]) {
    fireEvent.change(screen.getByLabelText('提醒时间（UTC）'), { target: { value: '00:05' } })
    await user.click(screen.getByRole('button', { name: '保存并启用提醒' }))
    await screen.findByText(result)
  }
  await user.click(screen.getByRole('button', { name: '保存修改' }))
  expect(JSON.parse(String(writes(calls).at(-1)?.init?.body)).expected_version).toBe(3)
})

test('核验当前连接后才能保存 Bot 的记忆选择，不能据此确认会话实际状态', async () => {
  const user = userEvent.setup()
  const bot = botRecord({ instance_id: 'hermes', memory_mode: null })
  const calls = installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [bot] })
    if (url === '/api/bots/bot_ops/memory/check') return json(200, { supported: true })
    if (url === '/api/bots/bot_ops/memory') {
      return json(200, { bot: { ...bot, version: 4, memory_mode: 'native' } })
    }
    throw Error('unexpected request')
  })
  renderPage({ environments: [{ ...environments[0]!, connection_generation: 2 }] })
  await user.click(await screen.findByText('跨会话记忆 · 实际状态未知'))
  const details = screen.getByRole('group', { name: '跨会话记忆' })
  expect(screen.queryByRole('button', { name: '保存为原生记忆' })).toBeNull()
  await user.click(screen.getByRole('button', { name: '核验记忆能力' }))
  expect(await within(details).findByText(/当前实例通过核验.*仅影响此 Bot 的新会话/)).toBeTruthy()
  await user.click(await screen.findByRole('button', { name: '保存为原生记忆' }))
  expect(await within(details).findByText(/已选择「原生记忆」/)).toBeTruthy()
  expect(details.textContent).toMatch(/实际状态未知.*新会话.*旧会话.*文件工具/)
  expect(details.textContent).not.toMatch(/已生效|已启用/)
  expect(screen.queryByRole('button', { name: '保存为关闭' })).toBeNull()
  expect(writes(calls).map(({ method, init }) => [
    method, new Headers(init?.headers).get('X-CSRF-Token'), JSON.parse(String(init?.body)),
  ])).toEqual([
    ['POST', CSRF, { expected_version: 3, connection_generation: 2 }],
    ['POST', CSRF, { expected_version: 3, connection_generation: 2, mode: 'native' }],
  ])
})

test('断线丢弃在途记忆核验，证明过期或版本冲突时不显示保存成功', async () => {
  const user = userEvent.setup()
  const pending = deferred<Response>()
  let stored = botRecord({ instance_id: 'hermes', memory_mode: 'off' })
  let checks = 0
  let saves = 0
  const calls = installFetch((url) => {
    if (url === '/api/bots') return json(200, { bots: [stored] })
    if (url.endsWith('/memory/check')) {
      if (++checks === 1) return pending.promise
      if (checks === 2) return json(422, { error: 'capability_unsupported' })
      return json(200, { supported: true })
    }
    if (saves++ === 0) return json(422, { error: 'capability_unsupported' })
    stored = { ...stored, version: 4, memory_mode: 'native' }
    return json(409, { error: 'bot_version_conflict' })
  })
  const page = renderPage()
  await user.click(await screen.findByText('跨会话记忆 · 实际状态未知'))
  const check = () => screen.getByRole('button', { name: '核验记忆能力' })
  const save = () => screen.queryByRole('button', { name: '保存为关闭' })
  await user.click(check())
  expectDisabled(screen.getByRole('button', { name: '编辑' }))
  page.rerender({ connection: 'reconnecting' })
  expect(screen.queryByRole('button', { name: '核验记忆能力' })).toBeNull()
  page.rerender({ connection: 'connected' })
  await act(async () => pending.resolve(json(200, { supported: true })))
  expect(save()).toBeNull()
  await user.click(check())
  expect(await screen.findByRole('alert')).toHaveProperty('textContent', expect.stringContaining('记忆能力核验失败'))
  expect(save()).toBeNull()
  page.rerender({ environments: [{ ...environments[0]!, connection_generation: 3 }] })
  expect(screen.queryByRole('alert')).toBeNull()
  for (const reason of [/记忆能力.*不支持或证明已过期/, /版本冲突.*记忆选择未保存/]) {
    await user.click(check())
    await user.click(save()!)
    expect(await screen.findByRole('alert')).toHaveProperty('textContent', expect.stringMatching(reason))
    expect(save()).toBeNull()
    expect(screen.queryByText(/已保存.*记忆选择/)).toBeNull()
  }
  expect(JSON.parse(String(writes(calls).at(-1)?.init?.body))).toEqual({
    expected_version: 3, connection_generation: 3, mode: 'off',
  })
  expect(await screen.findByText(/已选择「原生记忆」/)).toBeTruthy()
})
