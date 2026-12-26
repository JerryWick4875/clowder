import { afterEach, expect, test, vi } from 'vitest'
import type { ChatTarget, TargetEnvironment } from '../src/TargetSelection'
import {
  MAX_PROMPT_BYTES,
  classifyWriteError,
  configFromBot,
  configFromTarget,
  environmentState,
  formatTime,
  parseBot,
  parseBotEnvelope,
  parseBotList,
  parseBotModel,
  parseBotStatus,
  promptFormatError,
  readErrorCode,
  readJson,
  writeBotRequest,
  type Bot,
  type WriteAction,
} from '../src/botApi'

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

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

function botRecordInput(): Record<string, unknown> {
  return { ...botRecord() }
}

function withoutKey(record: Record<string, unknown>, key: string): Record<string, unknown> {
  const next = { ...record }
  delete next[key]
  return next
}

function environment(
  id: string,
  status: TargetEnvironment['status'],
): TargetEnvironment {
  return {
    id,
    device_name: 'laptop',
    system_account: 'alice',
    status,
    connection_generation: 1,
  }
}

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

test('parseBotStatus accepts only known statuses', () => {
  expect(parseBotStatus('enabled')).toBe('enabled')
  expect(parseBotStatus('disabled')).toBe('disabled')
  expect(parseBotStatus('deleted')).toBe('deleted')
  for (const value of ['active', '', null, undefined, 1, {}, [], true]) {
    expect(parseBotStatus(value)).toBeNull()
  }
})

test('parseBotModel validates fields and strips extra keys', () => {
  const parsed = parseBotModel({
    provider_id: 'litellm',
    id: 'glm--glm-5.4',
    variant: 'default',
    extra: 'ignored',
  })
  expect(parsed).toStrictEqual({
    provider_id: 'litellm',
    id: 'glm--glm-5.4',
    variant: 'default',
  })
  expect(Object.keys(parsed!).sort()).toStrictEqual(['id', 'provider_id', 'variant'])

  for (const value of [null, undefined, 'model', 1, [], true]) {
    expect(parseBotModel(value)).toBeNull()
  }
  for (const field of ['provider_id', 'id', 'variant']) {
    expect(parseBotModel({ ...botRecord().model, [field]: 1 })).toBeNull()
    const missing: Record<string, unknown> = { ...botRecord().model }
    delete missing[field]
    expect(parseBotModel(missing)).toBeNull()
  }
})

test('parseBot validates all fourteen fields and strips extra keys', () => {
  const input = { ...botRecordInput(), extra: 'ignored' }
  const parsed = parseBot(input)
  expect(parsed).toStrictEqual(botRecord())
  expect(Object.keys(parsed!).sort()).toStrictEqual(
    [
      'canonical_directory',
      'connection_generation',
      'created_at',
      'deleted_at',
      'directory',
      'environment_id',
      'id',
      'instance_id',
      'model',
      'name',
      'prompt',
      'status',
      'updated_at',
      'version',
    ].sort(),
  )
  expect(parsed).not.toHaveProperty('extra')

  const deleted = botRecord({ deleted_at: 1700000005, status: 'deleted' })
  expect(parseBot(deleted)).toStrictEqual(deleted)

  const requiredFields = [
    'id',
    'name',
    'environment_id',
    'instance_id',
    'directory',
    'canonical_directory',
    'connection_generation',
    'model',
    'prompt',
    'status',
    'version',
    'deleted_at',
    'created_at',
    'updated_at',
  ]
  for (const field of requiredFields) {
    expect(parseBot(withoutKey(botRecordInput(), field))).toBeNull()
  }

  for (const field of [
    'id',
    'name',
    'environment_id',
    'instance_id',
    'directory',
    'canonical_directory',
    'prompt',
  ]) {
    expect(parseBot({ ...botRecordInput(), [field]: 1 })).toBeNull()
  }
  for (const field of ['version', 'created_at', 'updated_at']) {
    expect(parseBot({ ...botRecordInput(), [field]: '1' })).toBeNull()
  }
  expect(parseBot({ ...botRecordInput(), status: 'active' })).toBeNull()
  expect(parseBot({ ...botRecordInput(), model: { id: 'x' } })).toBeNull()
  expect(parseBot(null)).toBeNull()
  expect(parseBot([])).toBeNull()

  for (const generation of [0, -1, 1.5, Number.NaN, Number.MAX_SAFE_INTEGER + 1, '1', null]) {
    expect(parseBot({ ...botRecordInput(), connection_generation: generation })).toBeNull()
  }
  for (const deletedAt of ['1700000005', true, undefined, {}]) {
    expect(parseBot({ ...botRecordInput(), deleted_at: deletedAt })).toBeNull()
  }
})

test('parseBotList fails closed when any entry is malformed', () => {
  const first = botRecord()
  const second = botRecord({ id: 'bot_other', name: '备用助手', version: 2 })
  expect(parseBotList({ bots: [] })).toStrictEqual([])
  expect(parseBotList({ bots: [first, second] })).toStrictEqual([first, second])
  expect(parseBotList({ bots: [first, { id: 'broken' }] })).toBeNull()
  expect(parseBotList({ bots: [null] })).toBeNull()
  expect(parseBotList({ bots: 'not-an-array' })).toBeNull()
  expect(parseBotList({})).toBeNull()
  expect(parseBotList([])).toBeNull()
  expect(parseBotList(null)).toBeNull()
})

test('parseBotEnvelope parses the nested bot value only', () => {
  const bot = botRecord()
  expect(parseBotEnvelope({ bot })).toStrictEqual(bot)
  expect(parseBotEnvelope({ bot: { id: 'broken' } })).toBeNull()
  expect(parseBotEnvelope({})).toBeNull()
  expect(parseBotEnvelope(null)).toBeNull()
  expect(parseBotEnvelope([])).toBeNull()
  expect(parseBotEnvelope('bot')).toBeNull()
})

test('configFromTarget keeps exactly the seven whitelisted payload keys', () => {
  const target: ChatTarget = {
    environmentId: 'env_laptop_alice',
    deviceName: 'laptop',
    systemAccount: 'alice',
    instanceId: 'opencode-work',
    toolLabel: 'OpenCode',
    directory: '/work/ops',
    canonicalDirectory: '/real/work/ops',
    connectionGeneration: 2,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
  }
  const targetWithExtra: ChatTarget & { expected_version: number } = {
    ...target,
    expected_version: 9,
  }
  const payload = configFromTarget(targetWithExtra, '运维助手', '先看日志再动手')
  expect(Object.keys(payload).sort()).toStrictEqual([
    'connection_generation',
    'directory',
    'environment_id',
    'instance_id',
    'model',
    'name',
    'prompt',
  ])
  expect(Object.keys(payload.model).sort()).toStrictEqual(['id', 'provider_id', 'variant'])
  expect(payload).toStrictEqual({
    name: '运维助手',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    connection_generation: 2,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '先看日志再动手',
  })
  expect(payload.model).not.toBe(targetWithExtra.model)
  for (const key of [
    'canonicalDirectory',
    'canonical_directory',
    'deviceName',
    'systemAccount',
    'toolLabel',
    'expected_version',
  ]) {
    expect(payload).not.toHaveProperty(key)
  }
})

test('configFromBot keeps exactly the seven whitelisted payload keys and empty prompt', () => {
  const bot = botRecord()
  const payload = configFromBot(bot, '新名称', '')
  expect(Object.keys(payload).sort()).toStrictEqual([
    'connection_generation',
    'directory',
    'environment_id',
    'instance_id',
    'model',
    'name',
    'prompt',
  ])
  expect(Object.keys(payload.model).sort()).toStrictEqual(['id', 'provider_id', 'variant'])
  expect(payload).toStrictEqual({
    name: '新名称',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    connection_generation: 1,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    prompt: '',
  })
  expect(payload.prompt).toBe('')
  expect(payload.model).not.toBe(bot.model)
  expect(payload.model).toStrictEqual(bot.model)
  for (const key of [
    'id',
    'canonical_directory',
    'status',
    'version',
    'deleted_at',
    'created_at',
    'updated_at',
  ]) {
    expect(payload).not.toHaveProperty(key)
  }
})

test('environmentState reports loading, matched statuses and unknown', () => {
  const environments = [
    environment('env_online', 'online'),
    environment('env_offline', 'offline'),
    environment('env_revoked', 'revoked'),
  ]
  expect(environmentState(null, 'env_online')).toBe('loading')
  expect(environmentState(environments, 'env_online')).toBe('online')
  expect(environmentState(environments, 'env_offline')).toBe('offline')
  expect(environmentState(environments, 'env_revoked')).toBe('revoked')
  expect(environmentState(environments, 'env_missing')).toBe('unknown')
  expect(environmentState([], 'env_online')).toBe('unknown')
})

test('promptFormatError enforces NUL rejection and the 4096 UTF-8 byte limit', () => {
  const invalidPrompt = '提示词无效：不能包含空字符，且最多 4096 字节。'
  expect(promptFormatError('')).toBeNull()
  expect(promptFormatError('plain ascii prompt')).toBeNull()
  expect(promptFormatError('a'.repeat(MAX_PROMPT_BYTES))).toBeNull()
  expect(promptFormatError(`${'汉'.repeat(1365)}a`)).toBeNull()
  expect(promptFormatError('a'.repeat(MAX_PROMPT_BYTES + 1))).toBe(invalidPrompt)
  expect(promptFormatError('汉'.repeat(1366))).toBe(invalidPrompt)
  expect(promptFormatError('before\0after')).toBe(invalidPrompt)
  expect(new TextEncoder().encode(`${'汉'.repeat(1365)}a`).length).toBe(MAX_PROMPT_BYTES)
  expect(new TextEncoder().encode('汉'.repeat(1366)).length).toBeGreaterThan(MAX_PROMPT_BYTES)
})

test('formatTime rejects non-positive and non-finite seconds', () => {
  for (const seconds of [0, -1, -100, Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
    expect(formatTime(seconds)).toBe('未知')
  }
  const formatted = formatTime(1700000000)
  expect(formatted.length).toBeGreaterThan(0)
  expect(formatted).not.toBe('未知')
})

test('classifyWriteError prioritizes 403 and scopes 404 by action', () => {
  expect(classifyWriteError(403, 'forbidden', 'create')).toStrictEqual({
    message: '当前账号没有权限管理 Bot，操作被拒绝。',
  })
  expect(classifyWriteError(403, 'bot_deleted', 'update')).toStrictEqual({
    message: '当前账号没有权限管理 Bot，操作被拒绝。',
  })
  expect(classifyWriteError(404, 'not_found', 'update')).toStrictEqual({
    message:
      'Bot 或运行环境不存在或不属于当前账号，已刷新列表；请重新选择目标后再试。',
    reload: true,
  })
  const listActions: WriteAction[] = ['create', 'disable', 'enable', 'delete']
  for (const action of listActions) {
    expect(classifyWriteError(404, 'not_found', action)).toStrictEqual({
      message: 'Bot 不存在或不属于当前账号，已刷新列表。',
      reload: true,
    })
  }
})

test('classifyWriteError maps Bot-specific codes before shared status rules', () => {
  expect(classifyWriteError(409, 'bot_version_conflict', 'update')).toStrictEqual({
    message:
      '版本冲突：该 Bot 已在其他页面被修改，本次未保存、未覆盖较新的配置；列表已刷新，请取消后重新打开。',
    reload: true,
  })
  expect(classifyWriteError(409, 'bot_deleted', 'update')).toStrictEqual({
    message: '该 Bot 已删除，不能再编辑、启用或删除；已刷新列表。',
    reload: true,
    drop: true,
  })
  expect(classifyWriteError(409, 'name_taken', 'create')).toStrictEqual({
    field: 'name',
    message: '名称已被其他 Bot 占用（已删除 Bot 的名称继续占用），请换一个名称。',
  })
  expect(classifyWriteError(422, 'invalid_name', 'create')).toStrictEqual({
    field: 'name',
    message: '名称无效：需为 1–128 个字符，首尾不能有空白，且不能包含控制字符。',
  })
  expect(classifyWriteError(422, 'invalid_prompt', 'create')).toStrictEqual({
    field: 'prompt',
    message: '提示词无效：不能包含空字符，且最多 4096 字节。',
  })
})

test('classifyWriteError maps every target-check error code', () => {
  const targetCases: Array<[string, string]> = [
    ['environment_offline', '运行环境已离线，无法校验 Bot 目标；恢复在线后再试。'],
    ['environment_revoked', '运行环境已撤销，无法校验 Bot 目标，请重新选择。'],
    [
      'environment_unavailable',
      '运行环境当前不可用或未完成配对，无法校验 Bot 目标，请稍后重试。',
    ],
    ['target_unavailable', '目标运行环境当前不可用或连接已断开，请稍后重试。'],
    [
      'target_timeout',
      '目标校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。',
    ],
    ['target_generation_mismatch', '运行环境连接代次已变化，请重新校验目录后再保存。'],
    ['target_mismatch', '返回结果与提交的目标不一致，已停止保存，请重新校验目录。'],
    ['invalid_directory', '工作目录无效、不存在或不在该实例允许的范围内，请重新校验目录。'],
    ['invalid_target', '目标配置无效，请重新选择实例、目录或模型。'],
    ['model_unavailable', '所选模型或思考强度在该目录不可用，请重新校验并选择。'],
    ['concurrency_limit_exceeded', '目标校验过于频繁，请稍后重试。'],
  ]
  for (const [code, message] of targetCases) {
    expect(classifyWriteError(409, code, 'update')).toStrictEqual({ message })
  }
})

test('classifyWriteError maps status fallbacks and action-specific 5xx messages', () => {
  expect(classifyWriteError(400, 'invalid_bot', 'create')).toStrictEqual({
    message: 'Bot 配置无效，请检查名称、目标与模型后重试。',
  })
  expect(classifyWriteError(400, 'unknown_code', 'create')).toStrictEqual({
    message: '请求无效，请检查输入后重试。',
  })
  expect(classifyWriteError(400, null, 'create')).toStrictEqual({
    message: '请求无效，请检查输入后重试。',
  })
  expect(classifyWriteError(409, 'internal_error', 'update')).toStrictEqual({
    message: '操作冲突，已刷新列表，请核对后重试。',
    reload: true,
  })
  expect(classifyWriteError(422, null, 'create')).toStrictEqual({
    message: '请求无效，请检查输入后重试。',
  })
  expect(classifyWriteError(429, 'rate_limited', 'delete')).toStrictEqual({
    message: '操作过于频繁，请稍后重试。',
  })
  const actions: Array<[WriteAction, string]> = [
    ['create', '创建'],
    ['update', '保存'],
    ['disable', '禁用'],
    ['enable', '启用'],
    ['delete', '删除'],
  ]
  for (const [action, label] of actions) {
    expect(classifyWriteError(500, 'internal_error', action)).toStrictEqual({
      message: `服务暂时不可用，${label} Bot 失败，请稍后重试。`,
    })
  }
  expect(classifyWriteError(503, null, 'create')).toStrictEqual({
    message: '服务暂时不可用，创建 Bot 失败，请稍后重试。',
  })
})

test('readJson returns parsed JSON or null without throwing', async () => {
  await expect(readJson(json(200, { bots: [] }))).resolves.toStrictEqual({ bots: [] })
  await expect(readJson(json(200, [1, 2]))).resolves.toStrictEqual([1, 2])
  await expect(readJson(new Response('not-json', { status: 200 }))).resolves.toBeNull()
  await expect(readJson(new Response('', { status: 500 }))).resolves.toBeNull()
})

test('readErrorCode returns only string error codes and fails closed', async () => {
  await expect(readErrorCode(json(409, { error: 'bot_deleted' }))).resolves.toBe('bot_deleted')
  await expect(readErrorCode(json(400, { error: 123 }))).resolves.toBeNull()
  await expect(readErrorCode(json(400, { error: ['name_taken'] }))).resolves.toBeNull()
  await expect(readErrorCode(json(400, {}))).resolves.toBeNull()
  await expect(readErrorCode(json(400, []))).resolves.toBeNull()
  await expect(readErrorCode(new Response('{bad', { status: 500 }))).resolves.toBeNull()
})

test('writeBotRequest sends the JSON write directly through fetch', async () => {
  const response = json(201, { ok: true })
  const fetchPromise = Promise.resolve(response)
  const fetchMock = vi.fn().mockReturnValue(fetchPromise)
  vi.stubGlobal('fetch', fetchMock)

  const payload = { expected_version: 3, name: '运维助手' }
  const result = writeBotRequest('/api/bots/bot_ops', 'PATCH', 'csrf-token-123', payload)

  expect(result).toBe(fetchPromise)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(fetchMock).toHaveBeenCalledWith('/api/bots/bot_ops', {
    method: 'PATCH',
    credentials: 'same-origin',
    headers: {
      'Content-Type': 'application/json',
      'X-CSRF-Token': 'csrf-token-123',
    },
    body: JSON.stringify(payload),
  })
  await expect(result).resolves.toBe(response)
})

test('writeBotRequest preserves each write method on the fetch call', async () => {
  const response = json(200, { bot: botRecord() })
  const methods = ['POST', 'PATCH', 'DELETE'] as const
  for (const method of methods) {
    const fetchMock = vi.fn().mockResolvedValue(response)
    vi.stubGlobal('fetch', fetchMock)
    await writeBotRequest('/api/bots', method, 'csrf', { method })
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(fetchMock).toHaveBeenCalledWith('/api/bots', {
      method,
      credentials: 'same-origin',
      headers: {
        'Content-Type': 'application/json',
        'X-CSRF-Token': 'csrf',
      },
      body: JSON.stringify({ method }),
    })
  }
})
