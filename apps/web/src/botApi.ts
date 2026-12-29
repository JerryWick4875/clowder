import type { ChatTarget, TargetEnvironment } from './TargetSelection'

export type BotStatus = 'enabled' | 'disabled' | 'deleted'

export interface BotModel {
  provider_id: string
  id: string
  variant: string
}

export interface ReminderInput {
  hour: number
  minute: number
  enabled: boolean
}

export type MemoryMode = 'native' | 'off'
export const MEMORY_LABEL: Record<MemoryMode, string> = { native: '原生记忆', off: '关闭' }

export interface Bot {
  memory_mode?: MemoryMode | null
  reminder?: (ReminderInput & { next_at: number | null }) | null
  id: string
  name: string
  environment_id: string
  instance_id: string
  directory: string
  canonical_directory: string
  connection_generation: number
  model: BotModel
  prompt: string
  status: BotStatus
  version: number
  deleted_at: number | null
  created_at: number
  updated_at: number
}

// The server applies deny_unknown_fields to Bot payloads, so only these keys
// may ever be sent for a Bot configuration.
export interface BotConfigPayload {
  name: string
  environment_id: string
  instance_id: string
  directory: string
  connection_generation: number
  model: BotModel
  prompt: string
}

export type LifecycleAction = 'disable' | 'enable' | 'delete'
export type MemoryCheckResult = { supported: true } | { supported: false; message: string }
export type RowChange =
  | { action: LifecycleAction }
  | { action: 'reminder'; input: ReminderInput }
  | { action: 'memory/check'; input: { connection_generation: number }; onResult: (result: MemoryCheckResult) => void }
  | { action: 'memory'; input: { connection_generation: number; mode: MemoryMode } }
export type RowAction = RowChange['action']
export type WriteAction = 'create' | 'update' | RowAction

export type EnvironmentState = 'loading' | 'online' | 'offline' | 'revoked' | 'unknown'
export type UnavailableEnvironment = Exclude<EnvironmentState, 'loading' | 'online'>

export interface WriteFailure {
  field?: 'name' | 'prompt'
  message: string
  reload?: boolean
  drop?: boolean
}

export const ENVIRONMENT_LABEL: Record<UnavailableEnvironment, string> = {
  offline: '运行环境离线',
  revoked: '运行环境已撤销',
  unknown: '运行环境不存在',
}

export const ENVIRONMENT_TONE: Record<UnavailableEnvironment, 'warning' | 'danger'> = {
  offline: 'warning',
  revoked: 'danger',
  unknown: 'danger',
}

export const ACTION_LABEL: Record<WriteAction, string> = {
  'memory/check': '核验记忆能力',
  memory: '保存记忆选择',
  reminder: '设置提醒',
  create: '创建',
  update: '保存',
  disable: '禁用',
  enable: '启用',
  delete: '删除',
}

export const SUCCESS_NOTICE: Record<LifecycleAction, (name: string) => string> = {
  disable: (name) => `已禁用 Bot「${name}」，不能再用于新会话；已有会话不受影响。`,
  enable: (name) => `已启用 Bot「${name}」，可以再次用于新会话。`,
  delete: (name) => `已删除 Bot「${name}」；历史会话保留，名称继续占用。`,
}

export const LIST_FAULT = '服务暂时不可用，无法加载 Bot 列表，请稍后重试。'
export const LIST_NETWORK_FAULT = '无法连接服务器，加载 Bot 列表失败，请检查网络后重试。'
export const LIST_FORBIDDEN = '当前账号没有权限管理 Bot，无法加载 Bot 列表。'
const FORBIDDEN = '当前账号没有权限管理 Bot，操作被拒绝。'
const NOT_FOUND_LIST = 'Bot 不存在或不属于当前账号，已刷新列表。'
const NOT_FOUND_FORM =
  'Bot 或运行环境不存在或不属于当前账号，已刷新列表；请重新选择目标后再试。'
const VERSION_CONFLICT =
  '版本冲突：该 Bot 已在其他页面被修改，本次未保存、未覆盖较新的配置；列表已刷新，请取消后重新打开。'
const BOT_DELETED = '该 Bot 已删除，不能再编辑、启用或删除；已刷新列表。'
const NAME_TAKEN = '名称已被其他 Bot 占用（已删除 Bot 的名称继续占用），请换一个名称。'
const INVALID_NAME = '名称无效：需为 1–128 个字符，首尾不能有空白，且不能包含控制字符。'
const INVALID_PROMPT = '提示词无效：不能包含空字符，且最多 4096 字节。'
const INVALID_REQUEST = '请求无效，请检查输入后重试。'
const CONFLICT = '操作冲突，已刷新列表，请核对后重试。'
const RATE_LIMITED = '操作过于频繁，请稍后重试。'
export const RESPONSE_UNREADABLE =
  'Bot 可能已在服务端更新，但响应无法解析；已刷新列表，请核对后重试。'

// Target-check failures keep the server's existing error codes.
const TARGET_ERRORS: Record<string, string> = {
  environment_offline: '运行环境已离线，无法校验 Bot 目标；恢复在线后再试。',
  environment_revoked: '运行环境已撤销，无法校验 Bot 目标，请重新选择。',
  environment_unavailable: '运行环境当前不可用或未完成配对，无法校验 Bot 目标，请稍后重试。',
  target_unavailable: '目标运行环境当前不可用或连接已断开，请稍后重试。',
  target_timeout: '目标校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。',
  target_generation_mismatch: '运行环境连接代次已变化，请重新校验目录后再保存。',
  target_mismatch: '返回结果与提交的目标不一致，已停止保存，请重新校验目录。',
  invalid_directory: '工作目录无效、不存在或不在该实例允许的范围内，请重新校验目录。',
  invalid_target: '目标配置无效，请重新选择实例、目录或模型。',
  model_unavailable: '所选模型或思考强度在该目录不可用，请重新校验并选择。',
  concurrency_limit_exceeded: '目标校验过于频繁，请稍后重试。',
}

export const MAX_PROMPT_BYTES = 4096

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

export function parseBotStatus(value: unknown): BotStatus | null {
  return value === 'enabled' || value === 'disabled' || value === 'deleted' ? value : null
}

export function parseBotModel(value: unknown): BotModel | null {
  if (!isRecord(value)) return null
  if (
    typeof value.provider_id !== 'string' ||
    typeof value.id !== 'string' ||
    typeof value.variant !== 'string'
  ) {
    return null
  }
  return { provider_id: value.provider_id, id: value.id, variant: value.variant }
}

function parseReminder(value: unknown): Bot['reminder'] {
  if (value === null) return null
  if (!isRecord(value)) return undefined
  const { hour, minute, enabled, next_at } = value
  if (
    typeof hour !== 'number' || !Number.isInteger(hour) || hour < 0 || hour > 23 ||
    typeof minute !== 'number' || !Number.isInteger(minute) || minute < 0 || minute > 59 ||
    typeof enabled !== 'boolean' ||
    (next_at !== null && (typeof next_at !== 'number' || !Number.isSafeInteger(next_at) ||
      next_at < 0 || next_at > 253402300799 || !enabled))
  ) return undefined
  return { hour, minute, enabled, next_at }
}

export function parseBot(value: unknown): Bot | null {
  if (!isRecord(value)) return null
  const status = parseBotStatus(value.status)
  const model = parseBotModel(value.model)
  if (!status || !model) return null
  if (
    typeof value.id !== 'string' ||
    typeof value.name !== 'string' ||
    typeof value.environment_id !== 'string' ||
    typeof value.instance_id !== 'string' ||
    typeof value.directory !== 'string' ||
    typeof value.canonical_directory !== 'string' ||
    typeof value.prompt !== 'string' ||
    typeof value.version !== 'number' ||
    typeof value.created_at !== 'number' ||
    typeof value.updated_at !== 'number'
  ) {
    return null
  }
  if (
    typeof value.connection_generation !== 'number' ||
    !Number.isSafeInteger(value.connection_generation) ||
    value.connection_generation <= 0
  ) {
    return null
  }
  if (value.deleted_at !== null && typeof value.deleted_at !== 'number') return null
  const mode = value.memory_mode
  if (mode !== undefined && mode !== null && mode !== 'native' && mode !== 'off') return null
  const reminder = parseReminder(value.reminder)
  if (value.reminder !== undefined && reminder === undefined) return null
  if (reminder && (reminder.next_at !== null) !== (status === 'enabled' && reminder.enabled)) return null
  return {
    id: value.id,
    ...(mode === undefined ? {} : { memory_mode: mode }),
    ...(reminder === undefined ? {} : { reminder }),
    name: value.name,
    environment_id: value.environment_id,
    instance_id: value.instance_id,
    directory: value.directory,
    canonical_directory: value.canonical_directory,
    connection_generation: value.connection_generation,
    model,
    prompt: value.prompt,
    status,
    version: value.version,
    deleted_at: value.deleted_at,
    created_at: value.created_at,
    updated_at: value.updated_at,
  }
}

export function parseBotList(value: unknown): Bot[] | null {
  if (!isRecord(value) || !Array.isArray(value.bots)) return null
  const bots: Bot[] = []
  for (const entry of value.bots) {
    const bot = parseBot(entry)
    if (!bot) return null
    bots.push(bot)
  }
  return bots
}

export function parseBotEnvelope(value: unknown): Bot | null {
  return isRecord(value) ? parseBot(value.bot) : null
}

// ChatTarget carries display-only fields (canonicalDirectory, deviceName,
// systemAccount, toolLabel) that the Bot API must never receive.
export function configFromTarget(target: ChatTarget, name: string, prompt: string): BotConfigPayload {
  return {
    name,
    environment_id: target.environmentId,
    instance_id: target.instanceId,
    directory: target.directory,
    connection_generation: target.connectionGeneration,
    model: {
      provider_id: target.model.provider_id,
      id: target.model.id,
      variant: target.model.variant,
    },
    prompt,
  }
}

export function configFromBot(bot: Bot, name: string, prompt: string): BotConfigPayload {
  return {
    name,
    environment_id: bot.environment_id,
    instance_id: bot.instance_id,
    directory: bot.directory,
    connection_generation: bot.connection_generation,
    model: { ...bot.model },
    prompt,
  }
}

export function environmentState(
  environments: TargetEnvironment[] | null,
  environmentId: string,
): EnvironmentState {
  if (!environments) return 'loading'
  const found = environments.find((item) => item.id === environmentId)
  return found ? found.status : 'unknown'
}

export function promptFormatError(prompt: string): string | null {
  if (prompt.includes('\0')) return INVALID_PROMPT
  if (new TextEncoder().encode(prompt).length > MAX_PROMPT_BYTES) return INVALID_PROMPT
  return null
}

export function formatTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '未知'
  return new Date(seconds * 1000).toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  })
}

export async function readErrorCode(response: Response): Promise<string | null> {
  try {
    const data: unknown = await response.json()
    return isRecord(data) && typeof data.error === 'string' ? data.error : null
  } catch {
    return null
  }
}

export async function readJson(response: Response): Promise<unknown> {
  try {
    return await response.json()
  } catch {
    return null
  }
}

export function classifyWriteError(
  status: number,
  code: string | null,
  action: WriteAction,
): WriteFailure {
  if (status === 403) return { message: FORBIDDEN }
  if (status === 404) {
    return {
      message: action === 'update' ? NOT_FOUND_FORM : NOT_FOUND_LIST,
      reload: true,
    }
  }
  if (action === 'memory' || action === 'memory/check') {
    if (code === 'capability_unsupported') {
      return { message: '记忆能力核验失败，当前实例不支持或证明已过期。请核对目标后重新核验。' }
    }
    if (code === 'target_generation_mismatch') {
      return { message: '运行环境连接代次已变化，请重新核验记忆能力。' }
    }
    if (code === 'bot_version_conflict') {
      return { message: '版本冲突，记忆选择未保存。请核对刷新后的设置并重新核验。', reload: true }
    }
  }
  // Bot-specific lifecycle and field codes win over the shared target-check
  // vocabulary, which keeps the server's existing statuses for the rest.
  switch (code) {
    case 'invalid_reminder':
      return { message: '请输入有效的 UTC 小时和分钟。' }
    case 'bot_version_conflict':
      if (action === 'reminder') {
        return { message: '版本冲突，提醒未保存。请核对刷新后的设置再试。', reload: true }
      }
      return { message: VERSION_CONFLICT, reload: true }
    case 'bot_deleted':
      return { message: BOT_DELETED, reload: true, drop: true }
    case 'name_taken':
      return { field: 'name', message: NAME_TAKEN }
    case 'invalid_name':
      return { field: 'name', message: INVALID_NAME }
    case 'invalid_prompt':
      return { field: 'prompt', message: INVALID_PROMPT }
    default:
      break
  }
  const targetError = code ? (TARGET_ERRORS[code] ?? null) : null
  if (targetError) return { message: targetError }
  if (status === 400) {
    return { message: code === 'invalid_bot' ? 'Bot 配置无效，请检查名称、目标与模型后重试。' : INVALID_REQUEST }
  }
  if (status === 409) return { message: CONFLICT, reload: true }
  if (status === 422) return { message: INVALID_REQUEST }
  if (status === 429) return { message: RATE_LIMITED }
  return { message: `服务暂时不可用，${ACTION_LABEL[action]} Bot 失败，请稍后重试。` }
}

export function writeBotRequest(
  path: string,
  method: 'POST' | 'PATCH' | 'DELETE',
  csrfToken: string,
  payload: unknown,
): Promise<Response> {
  return fetch(path, {
    method,
    credentials: 'same-origin',
    headers: {
      'Content-Type': 'application/json',
      'X-CSRF-Token': csrfToken,
    },
    body: JSON.stringify(payload),
  })
}
