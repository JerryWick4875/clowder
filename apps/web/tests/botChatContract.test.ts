import { describe, expect, test } from 'vitest'
import {
  botChatErrorReason,
  botSelectionBindingKey,
  buildBotChatSubmitBody,
  environmentState,
  parseBotList,
  parseBotSessionList,
  parseBotSnapshot,
  parsePickerBot,
  readJsonBody,
  sessionTitle,
  type BotChatSelection,
} from '../src/botChatContract'
import { parseSession } from '../src/Chat'
import type { TargetEnvironment } from '../src/TargetSelection'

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

function pickerBot(overrides: Record<string, unknown> = {}) {
  return {
    id: 'bot_ops',
    name: '运维助手',
    status: 'enabled',
    environment_id: 'env_laptop_alice',
    instance_id: 'opencode-work',
    directory: '/work/ops',
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    ...overrides,
  }
}

function chatSession(id: string, overrides: Record<string, unknown> = {}) {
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
    first_message: '会话消息',
    bot_id: 'bot_ops',
    bot_snapshot: snapshot(),
    ...overrides,
  }
}

describe('parseBotSnapshot', () => {
  test('accepts a complete flat snapshot and rejects malformed shapes', () => {
    expect(parseBotSnapshot(snapshot())).toStrictEqual(snapshot())

    for (const key of [
      'bot_id',
      'environment_id',
      'instance_id',
      'directory',
      'canonical_directory',
      'provider_id',
      'model_id',
      'variant',
      'prompt',
    ]) {
      expect(parseBotSnapshot(snapshot({ [key]: undefined }))).toBeNull()
    }
    expect(parseBotSnapshot(snapshot({ variant: 7 }))).toBeNull()

    // A Bot DTO stores the model under a nested `model` key, never as the
    // flat snapshot shape.
    expect(
      parseBotSnapshot({
        bot_id: 'bot_ops',
        version: 2,
        model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
      }),
    ).toBeNull()

    for (const version of [0, -1, 1.5, Number.NaN, Number.MAX_SAFE_INTEGER + 1, '2']) {
      expect(parseBotSnapshot(snapshot({ version }))).toBeNull()
    }
    for (const generation of [0, -1, 1.5, Number.NaN, Number.MAX_SAFE_INTEGER + 1, '6']) {
      expect(parseBotSnapshot(snapshot({ connection_generation: generation }))).toBeNull()
    }
    for (const value of [null, undefined, [], 'snapshot']) {
      expect(parseBotSnapshot(value)).toBeNull()
    }
  })
})

describe('parsePickerBot and parseBotList', () => {
  test('accept the three known statuses and reject malformed entries', () => {
    for (const status of ['enabled', 'disabled', 'deleted']) {
      expect(parsePickerBot(pickerBot({ status }))).toStrictEqual(pickerBot({ status }))
    }
    expect(parsePickerBot(pickerBot({ status: 'archived' }))).toBeNull()
    expect(parsePickerBot(pickerBot({ model: 'litellm' }))).toBeNull()
    expect(parsePickerBot(pickerBot({ model: { provider_id: 'litellm', id: 'm' } }))).toBeNull()
    expect(parsePickerBot(pickerBot({ model: { provider_id: 1, id: 'm', variant: 'v' } }))).toBeNull()
    expect(parsePickerBot(pickerBot({ id: 42 }))).toBeNull()
    expect(parsePickerBot(null)).toBeNull()

    expect(parseBotList({ bots: [] })).toStrictEqual([])
    expect(
      parseBotList({
        bots: [
          pickerBot({ status: 'enabled' }),
          pickerBot({ id: 'bot_off', status: 'disabled' }),
          pickerBot({ id: 'bot_gone', status: 'deleted' }),
        ],
      }),
    ).toStrictEqual([
      pickerBot({ status: 'enabled' }),
      pickerBot({ id: 'bot_off', status: 'disabled' }),
      pickerBot({ id: 'bot_gone', status: 'deleted' }),
    ])

    expect(parseBotList({})).toBeNull()
    expect(parseBotList({ bots: {} })).toBeNull()
    expect(parseBotList(null)).toBeNull()
    expect(parseBotList({ bots: [pickerBot(), pickerBot({ id: 42 })] })).toBeNull()
  })
})

describe('parseBotSessionList', () => {
  test('uses the injected parser and fails closed on any malformed entry', () => {
    expect(parseBotSessionList({ sessions: [] }, parseSession)).toStrictEqual([])
    expect(
      parseBotSessionList(
        { sessions: [chatSession('clw_ses_a'), chatSession('clw_ses_b')] },
        parseSession,
      ),
    ).toStrictEqual([parseSession(chatSession('clw_ses_a')), parseSession(chatSession('clw_ses_b'))])

    expect(parseBotSessionList({}, parseSession)).toBeNull()
    expect(parseBotSessionList({ sessions: 'nope' }, parseSession)).toBeNull()
    expect(parseBotSessionList(null, parseSession)).toBeNull()
    expect(
      parseBotSessionList({ sessions: [chatSession('clw_ses_a'), { id: 'invalid' }] }, parseSession),
    ).toBeNull()
  })
})

describe('buildBotChatSubmitBody', () => {
  test('builds exact four-key new_session and five-key recent_session bodies', () => {
    const newSelection: BotChatSelection = { botId: 'bot_ops', choice: 'new_session' }
    const newBody = buildBotChatSubmitBody('req-new', newSelection, '帮我看看日志')
    expect(newBody).toStrictEqual({
      request_id: 'req-new',
      bot_id: 'bot_ops',
      choice: 'new_session',
      text: '帮我看看日志',
    })
    expect(Object.keys(newBody).sort()).toStrictEqual(['bot_id', 'choice', 'request_id', 'text'])
    expect(newBody).not.toHaveProperty('session_id')
    for (const key of [
      'environment_id',
      'instance_id',
      'directory',
      'canonical_directory',
      'connection_generation',
      'model',
      'references',
    ]) {
      expect(newBody).not.toHaveProperty(key)
    }

    const recentSelection: BotChatSelection = {
      botId: 'bot_ops',
      choice: 'recent_session',
      sessionId: 'clw_ses_b',
    }
    const recentBody = buildBotChatSubmitBody('req-recent', recentSelection, '继续乙')
    expect(recentBody).toStrictEqual({
      request_id: 'req-recent',
      bot_id: 'bot_ops',
      choice: 'recent_session',
      session_id: 'clw_ses_b',
      text: '继续乙',
    })
    expect(Object.keys(recentBody).sort()).toStrictEqual([
      'bot_id',
      'choice',
      'request_id',
      'session_id',
      'text',
    ])
  })
})

describe('botSelectionBindingKey', () => {
  test('isolates exact bot, choice and session bindings', () => {
    const newA: BotChatSelection = { botId: 'bot_ops', choice: 'new_session' }
    const newARepeat: BotChatSelection = { botId: 'bot_ops', choice: 'new_session' }
    const newOtherBot: BotChatSelection = { botId: 'bot_dev', choice: 'new_session' }
    const recentA: BotChatSelection = {
      botId: 'bot_ops',
      choice: 'recent_session',
      sessionId: 'clw_ses_a',
    }
    const recentA2: BotChatSelection = {
      botId: 'bot_ops',
      choice: 'recent_session',
      sessionId: 'clw_ses_a',
    }
    const recentB: BotChatSelection = {
      botId: 'bot_ops',
      choice: 'recent_session',
      sessionId: 'clw_ses_b',
    }

    expect(botSelectionBindingKey(newA)).toBe(botSelectionBindingKey(newARepeat))
    expect(botSelectionBindingKey(recentA)).toBe(botSelectionBindingKey(recentA2))
    expect(botSelectionBindingKey(newA)).toBe(
      JSON.stringify({ botId: 'bot_ops', choice: 'new_session', sessionId: null }),
    )
    expect(JSON.parse(botSelectionBindingKey(recentA))).toStrictEqual({
      botId: 'bot_ops',
      choice: 'recent_session',
      sessionId: 'clw_ses_a',
    })

    expect(botSelectionBindingKey(newA)).not.toBe(botSelectionBindingKey(newOtherBot))
    expect(botSelectionBindingKey(newA)).not.toBe(botSelectionBindingKey(recentA))
    expect(botSelectionBindingKey(recentA)).not.toBe(botSelectionBindingKey(recentB))
  })
})

describe('botChatErrorReason', () => {
  test('maps the nine Bot error codes verbatim and ignores unknown or prototype keys', () => {
    const expected: Record<string, string> = {
      choice_required: '请明确选择新建会话或继续最近的会话；有多个历史会话时不会自动选择。',
      invalid_choice: '会话选择无效，只能选择新建会话或继续最近会话。',
      choice_requires_bot: '会话选择需要同时指定 Bot。',
      no_session: '该 Bot 没有可继续的历史会话，请改为新建会话。',
      choice_conflict: '新建会话不能再指定历史会话，请重新选择。',
      capability_unsupported:
        '当前目标不支持 Bot 职责说明，或记忆能力未通过核验。请检查目标与提示词，如已选择记忆模式，请在 Bot 管理中重新核验并保存后新建会话。',
      bot_disabled: '该 Bot 已禁用，不能用于新会话；请先在 Bot 管理中启用。',
      bot_deleted: '该 Bot 已删除，不能用于新会话；历史会话仍可查看。',
      not_found: 'Bot 或会话不存在，或不属于当前账号。',
    }
    for (const [code, reason] of Object.entries(expected)) {
      expect(botChatErrorReason(code)).toBe(reason)
    }
    for (const code of ['unknown_code', 'toString', 'constructor', '__proto__', '']) {
      expect(botChatErrorReason(code)).toBeNull()
    }
  })
})

describe('environmentState, sessionTitle and readJsonBody', () => {
  test('project environment states, titles and JSON bodies', async () => {
    const environments: TargetEnvironment[] = [
      {
        id: 'env_online',
        device_name: 'laptop',
        system_account: 'alice',
        status: 'online',
        connection_generation: 7,
      },
      {
        id: 'env_offline',
        device_name: 'laptop',
        system_account: 'bob',
        status: 'offline',
        connection_generation: null,
      },
      {
        id: 'env_revoked',
        device_name: 'remote',
        system_account: 'carol',
        status: 'revoked',
        connection_generation: null,
      },
    ]
    expect(environmentState(null, 'env_online')).toBe('loading')
    expect(environmentState(environments, 'env_online')).toBe('online')
    expect(environmentState(environments, 'env_offline')).toBe('offline')
    expect(environmentState(environments, 'env_revoked')).toBe('revoked')
    expect(environmentState(environments, 'env_missing')).toBe('unknown')

    expect(sessionTitle({ first_message: null })).toBe('尚无消息')
    expect(sessionTitle({ first_message: '' })).toBe('尚无消息')
    expect(sessionTitle({ first_message: '   ' })).toBe('尚无消息')
    expect(sessionTitle({ first_message: '  会话消息  ' })).toBe('会话消息')

    expect(
      await readJsonBody(
        new Response(JSON.stringify({ ok: true }), {
          headers: { 'Content-Type': 'application/json' },
        }),
      ),
    ).toStrictEqual({ ok: true })
    expect(await readJsonBody(new Response('not json'))).toBeNull()
  })
})
