import type { Bot as BotRecord, BotStatus, MemoryMode } from './botApi'
import type { TargetEnvironment } from './TargetSelection'

/**
 * Flat Bot session snapshot persisted by the Server when a Bot session is
 * created. It is deliberately not the Bot DTO: `bot_json` nests the model as
 * `{provider_id, id, variant}` while the snapshot stores `provider_id`,
 * `model_id` and `variant` at the top level, so the two need separate parsers.
 */
export interface BotSessionSnapshot {
  memory_mode?: MemoryMode
  bot_id: string
  version: number
  environment_id: string
  instance_id: string
  directory: string
  canonical_directory: string
  connection_generation: number
  provider_id: string
  model_id: string
  variant: string
  prompt: string
}

export interface DueReminder {
  bot_id: string
  name: string
  environment_id: string
  status: 'enabled' | 'disabled'
  revision: number
  due_at: number
}

export type BotSessionChoice = 'new_session' | 'recent_session'

/** The explicit choice a Bot entry submits with the first message. */
export type BotChatSelection =
  | { botId: string; choice: 'new_session' }
  | { botId: string; choice: 'recent_session'; sessionId: string }

/**
 * Bot entry state owned by the App and mounted into the chat composer:
 * `normal` shows the regular target selection, `picking` shows the Bot
 * session picker without a complete choice yet, `ready` carries the explicit
 * choice the next first message is submitted with.
 */
export type BotChatEntry =
  | { mode: 'normal' }
  | { mode: 'picking' }
  | { mode: 'ready'; selection: BotChatSelection; reminder?: DueReminder }

/** The exact first-message body a Bot entry submits. */
export type BotChatSubmitBody =
  | { request_id: string; bot_id: string; choice: 'new_session'; text: string }
  | {
      request_id: string
      bot_id: string
      choice: 'recent_session'
      session_id: string
      text: string
    }

export type BotChatErrorCode =
  | 'choice_required'
  | 'invalid_choice'
  | 'choice_requires_bot'
  | 'no_session'
  | 'choice_conflict'
  | 'capability_unsupported'
  | 'bot_disabled'
  | 'bot_deleted'
  | 'not_found'

// The picker only reads the Bot fields it shows; the lifecycle DTO itself is
// owned by BotManagement and the Server.
export type PickerBot = Pick<
  BotRecord,
  'id' | 'name' | 'status' | 'environment_id' | 'instance_id' | 'directory' | 'model'
>

export type BlockedStatus = Exclude<BotStatus, 'enabled'>

export type EnvironmentState = 'loading' | 'online' | 'offline' | 'revoked' | 'unknown'
export type UnavailableEnvironment = Exclude<EnvironmentState, 'loading' | 'online'>

/**
 * History list failures split by what the user can do next: `transient`
 * keeps the retry, `forbidden` only explains, `not_found` offers to pick
 * the Bot again. Mirrors the Bot list, where 403 has no retry either.
 */
export type SessionsFailure =
  | { kind: 'transient'; message: string }
  | { kind: 'forbidden'; message: string }
  | { kind: 'not_found'; message: string }

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

export function parseBotSnapshot(value: unknown): BotSessionSnapshot | null {
  if (!isRecord(value)) return null
  // Only the flat persisted shape is accepted. A Bot DTO object (whose model
  // lives under a nested `model` key) fails these checks and stays null.
  const strings = [
    'bot_id',
    'environment_id',
    'instance_id',
    'directory',
    'canonical_directory',
    'provider_id',
    'model_id',
    'variant',
    'prompt',
  ]
  if (strings.some((key) => typeof value[key] !== 'string')) return null
  if (
    typeof value.version !== 'number' ||
    !Number.isSafeInteger(value.version) ||
    value.version <= 0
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
  return {
    ...(value.memory_mode === 'native' || value.memory_mode === 'off' ? { memory_mode: value.memory_mode } : {}),
    bot_id: value.bot_id as string,
    version: value.version,
    environment_id: value.environment_id as string,
    instance_id: value.instance_id as string,
    directory: value.directory as string,
    canonical_directory: value.canonical_directory as string,
    connection_generation: value.connection_generation,
    provider_id: value.provider_id as string,
    model_id: value.model_id as string,
    variant: value.variant as string,
    prompt: value.prompt as string,
  }
}

export function parsePickerBot(value: unknown): PickerBot | null {
  if (!isRecord(value)) return null
  if (value.status !== 'enabled' && value.status !== 'disabled' && value.status !== 'deleted') {
    return null
  }
  const model = isRecord(value.model) ? value.model : null
  if (
    !model ||
    typeof model.provider_id !== 'string' ||
    typeof model.id !== 'string' ||
    typeof model.variant !== 'string'
  ) {
    return null
  }
  if (
    typeof value.id !== 'string' ||
    typeof value.name !== 'string' ||
    typeof value.environment_id !== 'string' ||
    typeof value.instance_id !== 'string' ||
    typeof value.directory !== 'string'
  ) {
    return null
  }
  return {
    id: value.id,
    name: value.name,
    status: value.status,
    environment_id: value.environment_id,
    instance_id: value.instance_id,
    directory: value.directory,
    model: { provider_id: model.provider_id, id: model.id, variant: model.variant },
  }
}

export function parseBotList(value: unknown): PickerBot[] | null {
  if (!isRecord(value) || !Array.isArray(value.bots)) return null
  const bots: PickerBot[] = []
  for (const entry of value.bots) {
    const bot = parsePickerBot(entry)
    if (!bot) return null
    bots.push(bot)
  }
  return bots
}

export function parseBotSessionList<T>(
  value: unknown,
  parseItem: (entry: unknown) => T | null,
): T[] | null {
  if (!isRecord(value) || !Array.isArray(value.sessions)) return null
  const sessions: T[] = []
  for (const entry of value.sessions) {
    // The Bot session list reuses the chat session DTO, including the flat
    // `bot_snapshot`; a session that does not parse is a fault, not an empty list.
    const session = parseItem(entry)
    if (!session) return null
    sessions.push(session)
  }
  return sessions
}

export function environmentState(
  environments: TargetEnvironment[] | null,
  environmentId: string,
): EnvironmentState {
  if (!environments) return 'loading'
  const found = environments.find((item) => item.id === environmentId)
  return found ? found.status : 'unknown'
}

// A body that is not JSON is a malformed response (a service-side fault),
// not a transport failure; the callers' parsers already reject `null`.
export async function readJsonBody(response: Response): Promise<unknown> {
  try {
    return await response.json()
  } catch {
    return null
  }
}

export function sessionTitle(
  session: { first_message: string | null; organization?: { title: string | null } },
  fallback = '尚无消息',
): string {
  return session.organization?.title || session.first_message?.trim() || fallback
}

// A Bot choice is its own composer binding: drafts survive switching between
// Bots or choices, while submit feedback and retry records stay attached to
// the exact Bot/choice/session they were produced for.
export function botSelectionBindingKey(selection: BotChatSelection): string {
  return JSON.stringify({
    botId: selection.botId,
    choice: selection.choice,
    sessionId: selection.choice === 'recent_session' ? selection.sessionId : null,
  })
}

export function buildBotChatSubmitBody(
  requestId: string,
  selection: BotChatSelection,
  text: string,
): BotChatSubmitBody {
  if (selection.choice === 'recent_session') {
    return {
      request_id: requestId,
      bot_id: selection.botId,
      choice: 'recent_session',
      session_id: selection.sessionId,
      text,
    }
  }
  return {
    request_id: requestId,
    bot_id: selection.botId,
    choice: 'new_session',
    text,
  }
}

// Bot entry: the Server reports these with `state: "failed"`; the Web maps
// the error code, never the HTTP status (choice_required is 400 without a
// choice and 409 when recent_session cannot pick a session).
export function botChatErrorReason(code: string): string | null {
  switch (code) {
    case 'choice_required':
      return '请明确选择新建会话或继续最近的会话；有多个历史会话时不会自动选择。'
    case 'invalid_choice':
      return '会话选择无效，只能选择新建会话或继续最近会话。'
    case 'choice_requires_bot':
      return '会话选择需要同时指定 Bot。'
    case 'no_session':
      return '该 Bot 没有可继续的历史会话，请改为新建会话。'
    case 'choice_conflict':
      return '新建会话不能再指定历史会话，请重新选择。'
    case 'capability_unsupported':
      return '当前目标不支持 Bot 职责说明，或记忆能力未通过核验。请检查目标与提示词，如已选择记忆模式，请在 Bot 管理中重新核验并保存后新建会话。'
    case 'bot_disabled':
      return '该 Bot 已禁用，不能用于新会话；请先在 Bot 管理中启用。'
    case 'bot_deleted':
      return '该 Bot 已删除，不能用于新会话；历史会话仍可查看。'
    case 'not_found':
      return 'Bot 或会话不存在，或不属于当前账号。'
    default:
      return null
  }
}
