import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { Chat, type ChatEventMessage } from '../src/Chat'
import {
  TargetCapabilityMatrix,
  isTargetCapabilitiesFailClosed,
  parseTargetCapabilities,
  validateConfigSubmission,
} from '../src/TargetCapabilityMatrix'
import {
  TargetSelection,
  type ChatTarget,
  type TargetEnvironment,
} from '../src/TargetSelection'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function entry(
  state: 'supported' | 'unsupported' | 'blocked' = 'supported',
  source: 'probe' | 'adapter_projection' | 'unknown' = state === 'blocked'
    ? 'unknown'
    : 'probe',
) {
  return { state, source }
}

function makeProjection(overrides: Record<string, unknown> = {}) {
  return {
    tool: 'opencode',
    instance_id: 'opencode-work',
    connection_generation: 7,
    interactions: {
      permission: entry('supported'),
      question: entry('supported'),
    },
    supports_interrupt: entry('supported'),
    supports_history_replay: entry('supported'),
    supports_permission_reject_message: entry('supported'),
    supports_steer: entry('supported'),
    supports_tool_injection: entry('supported'),
    supports_config_options: entry('unsupported', 'adapter_projection'),
    config_options: [],
    ...overrides,
  }
}

function makeTargetCaps(
  projectionOverrides: Record<string, unknown> = {},
  compatOverrides: Record<string, unknown> = {},
) {
  const capabilities = makeProjection(projectionOverrides)
  return {
    interactions: ['permission', 'question'],
    supports_interrupt: true,
    interrupt_capability: 'supported',
    capabilities,
    ...compatOverrides,
  }
}

function parsedCapabilities(projection = makeProjection()) {
  const parsed = parseTargetCapabilities(
    {
      interactions: ['permission', 'question'],
      supports_interrupt: true,
      interrupt_capability: 'supported',
      capabilities: projection,
    },
    {
      tool: projection.tool,
      instanceId: projection.instance_id,
      connectionGeneration: projection.connection_generation,
    },
  )
  if (!parsed || parsed.fatal) throw new Error('fixture projection is invalid')
  return parsed
}

function model(
  overrides: Partial<{
    tool: string
    providerId: string
    modelId: string
    variant: string
    name: string
    tools: boolean
    state: 'supported' | 'unsupported' | 'blocked'
  }> = {},
) {
  return {
    tool: 'opencode',
    providerId: 'litellm',
    modelId: 'glm--glm-5.4',
    variant: 'default',
    name: 'GLM 5.4',
    tools: true,
    state: 'supported' as const,
    ...overrides,
  }
}

test('capability_matrix_keeps_same_model_names_per_tool', async () => {
  const user = userEvent.setup()
  const onSelectModel = vi.fn()
  const opencap = parsedCapabilities(makeProjection())
  const codexcap = parsedCapabilities(
    makeProjection({
      tool: 'codex',
      instance_id: 'codex-work',
      supports_config_options: entry('unsupported', 'adapter_projection'),
    }),
  )
  render(
    <TargetCapabilityMatrix
      groups={[
        {
          tool: 'opencode',
          toolLabel: 'OpenCode',
          instanceId: 'opencode-work',
          connectionGeneration: 7,
          capabilities: opencap,
          models: [
            model({ tool: 'opencode', providerId: 'litellm', modelId: 'glm-5.4' }),
            model({
              tool: 'opencode',
              providerId: 'anthropic',
              modelId: 'claude-sonnet',
              variant: 'high',
            }),
          ],
          onSelectModel,
        },
        {
          tool: 'codex',
          toolLabel: 'Codex',
          instanceId: 'codex-work',
          connectionGeneration: 7,
          capabilities: codexcap,
          models: [
            model({
              tool: 'codex',
              providerId: 'codex',
              modelId: 'glm-5.4',
              variant: 'default',
            }),
          ],
          onSelectModel,
        },
      ]}
    />,
  )

  const openRegion = screen.getByRole('region', { name: 'OpenCode · opencode-work' })
  const codexRegion = screen.getByRole('region', { name: 'Codex · codex-work' })
  expect(within(openRegion).getAllByText('GLM 5.4')).toHaveLength(2)
  expect(within(codexRegion).getAllByText('GLM 5.4')).toHaveLength(1)

  const rows = document.querySelectorAll('[data-model-tuple]')
  expect(rows).toHaveLength(3)
  const tuples = new Set(Array.from(rows).map((row) => row.getAttribute('data-model-tuple')))
  expect(tuples.size).toBe(3)

  await user.click(
    within(codexRegion).getByRole('button', {
      name: '选择模型 GLM 5.4（codex / codex / glm-5.4 / default）',
    }),
  )
  expect(onSelectModel).toHaveBeenCalledTimes(1)
  expect(onSelectModel).toHaveBeenLastCalledWith(
    expect.objectContaining({
      tool: 'codex',
      providerId: 'codex',
      modelId: 'glm-5.4',
      variant: 'default',
      name: 'GLM 5.4',
    }),
  )
})

test('capability_matrix_hides_blocked_and_unsupported_controls', () => {
  const capabilities = parsedCapabilities(
    makeProjection({
      interactions: {
        permission: entry('supported'),
        question: entry('blocked', 'unknown'),
      },
      supports_interrupt: entry('unsupported', 'adapter_projection'),
      supports_history_replay: entry('blocked', 'unknown'),
      supports_permission_reject_message: entry('blocked', 'unknown'),
      supports_steer: entry('unsupported', 'adapter_projection'),
      supports_tool_injection: entry('supported'),
      supports_config_options: entry('unsupported', 'adapter_projection'),
    }),
  )
  const { container } = render(
    <TargetCapabilityMatrix
      groups={[
        {
          tool: 'opencode',
          toolLabel: 'OpenCode',
          instanceId: 'opencode-work',
          connectionGeneration: 7,
          capabilities,
          models: [
            model({ modelId: 'supported-model', name: 'Supported Model' }),
            model({
              modelId: 'unsupported-model',
              name: 'Unsupported Model',
              state: 'unsupported',
            }),
            model({
              modelId: 'blocked-model',
              name: 'Blocked Model',
              state: 'blocked',
            }),
          ],
          onSelectModel: vi.fn(),
        },
      ]}
    />,
  )

  const permissionRow = container.querySelector('[data-capability="permission"]')
  const questionRow = container.querySelector('[data-capability="question"]')
  const interruptRow = container.querySelector('[data-capability="supports_interrupt"]')
  expect(permissionRow?.getAttribute('data-state')).toBe('supported')
  expect(questionRow?.getAttribute('data-state')).toBe('blocked')
  expect(questionRow?.textContent).toContain('提问当前不可用：能力未知或尚未确认，已按不可用处理。')
  expect(interruptRow?.getAttribute('data-state')).toBe('unsupported')
  expect(interruptRow?.textContent).toContain('主动停止当前不可用：实例明确声明不支持。')

  expect(screen.getByRole('button', { name: /选择模型 Supported Model/ })).toBeTruthy()
  expect(screen.queryByRole('button', { name: /Unsupported Model/ })).toBeNull()
  expect(screen.queryByRole('button', { name: /Blocked Model/ })).toBeNull()
  expect(screen.getByText('该模型当前不可用：实例明确声明不支持。')).toBeTruthy()
  expect(
    screen.getByText('该模型当前不可用：能力未知或尚未确认，已隐藏选择控件。'),
  ).toBeTruthy()

  expect(screen.getByText('配置选项当前不可用：实例明确声明不支持。')).toBeTruthy()
  expect(screen.getByText('配置选项编辑控件已隐藏：实例明确声明不支持。')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '应用配置选项' })).toBeNull()
  expect(container.querySelectorAll('select')).toHaveLength(0)
})

test('capability_matrix_clears_on_generation_change', async () => {
  const user = userEvent.setup()
  let generation = 7
  const onTargetChange = vi.fn()
  const checkBodies: Array<{ connection_generation: number; directory: string }> = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/environments/env_laptop_alice/instances') {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: generation },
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
    if (url === '/api/environments/env_laptop_alice/target/check' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as {
        instance_id: string
        directory: string
        connection_generation: number
      }
      checkBodies.push(body)
      const current = body.connection_generation
      return json(200, {
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: `/real${body.directory}`,
          connection_generation: current,
        },
        models: [
          {
            provider_id: 'litellm',
            id: `glm-${current}`,
            name: `GLM ${current}`,
            variants: [],
            tools: true,
          },
        ],
        target_capabilities: makeTargetCaps({
          connection_generation: current,
          supports_config_options: entry('supported', 'probe'),
          config_options: [
            {
              id: 'effort',
              label: '推理强度',
              kind: 'select',
              current_value: 'low',
              choices: [
                { value: 'low', label: '低', description: '' },
                { value: 'high', label: '高', description: '' },
              ],
              source: 'native',
            },
          ],
        }),
      })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const props = {
    csrfToken: 'csrf-token-123',
    connection: 'connected' as const,
    onSessionExpired: vi.fn(),
    onTargetChange,
  }
  const view = render(
    <TargetSelection environments={environmentsAt(7)} {...props} />,
  )
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/gen')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/gen」')).toBeTruthy()
  await user.click(await target.findByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /GLM 7/ }))
  const select = target.getByLabelText('推理强度') as HTMLSelectElement
  expect(select.value).toBe('low')
  await user.selectOptions(select, 'high')
  expect(select.value).toBe('high')
  await user.click(target.getByRole('button', { name: '应用配置选项' }))
  expect(
    await target.findByText('配置选项已校验，仅限当前目标代次；不会随当前消息提交。'),
  ).toBeTruthy()

  generation = 8
  view.rerender(<TargetSelection environments={environmentsAt(8)} {...props} />)

  // Generation change invalidates the cached instance, validation result,
  // model, and config options immediately (before the new catalog loads).
  expect(target.queryByText('实际目录：「/real/work/gen」')).toBeNull()
  expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
  expect(target.queryByLabelText('推理强度')).toBeNull()
  expect(target.queryByRole('button', { name: '应用配置选项' })).toBeNull()

  await target.findByRole('list', { name: '实例核对' })
  expect(target.getByRole('combobox', { name: 'Agent 实例' }).textContent).toContain('请选择')
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/gen」')).toBeTruthy()
  expect(checkBodies.at(-1)?.connection_generation).toBe(8)
  expect((target.getByLabelText('推理强度') as HTMLSelectElement).value).toBe('low')
  expect(target.queryByText('配置选项已校验，仅限当前目标代次；不会随当前消息提交。')).toBeNull()
})

test('codex_projected_config_options_remain_absent', async () => {
  const user = userEvent.setup()
  const onSelectModel = vi.fn()
  const codexCaps = parsedCapabilities(
    makeProjection({
      tool: 'codex',
      instance_id: 'codex-work',
      supports_config_options: entry('unsupported', 'adapter_projection'),
      config_options: [],
    }),
  )
  const { container } = render(
    <TargetCapabilityMatrix
      groups={[
        {
          tool: 'codex',
          toolLabel: 'Codex',
          instanceId: 'codex-work',
          connectionGeneration: 7,
          capabilities: codexCaps,
          models: [
            model({
              tool: 'codex',
              providerId: 'codex',
              modelId: 'gpt-5.4',
              variant: 'high',
              name: 'GPT 5.4',
            }),
          ],
          onSelectModel,
        },
      ]}
    />,
  )
  expect(container.querySelectorAll('select')).toHaveLength(0)
  expect(screen.queryByRole('button', { name: '应用配置选项' })).toBeNull()
  expect(screen.queryByText(/配置项/)).toBeNull()
  expect(screen.getByText('配置选项当前不可用：实例明确声明不支持。')).toBeTruthy()
  expect(screen.getByText('配置选项编辑控件已隐藏：实例明确声明不支持。')).toBeTruthy()
  await user.click(
    screen.getByRole('button', {
      name: '选择模型 GPT 5.4（codex / codex / gpt-5.4 / high）',
    }),
  )
  expect(onSelectModel).toHaveBeenCalledWith(
    expect.objectContaining({
      tool: 'codex',
      providerId: 'codex',
      modelId: 'gpt-5.4',
      variant: 'high',
    }),
  )

  // A projection that claims config_options while unsupported is rejected.
  const invalid = parseTargetCapabilities(
    makeTargetCaps({
      tool: 'codex',
      instance_id: 'codex-work',
      supports_config_options: entry('unsupported', 'adapter_projection'),
      config_options: [
        {
          id: 'effort',
          label: '推理强度',
          kind: 'select',
          current_value: 'high',
          choices: [{ value: 'high', label: '高', description: '' }],
          source: 'native',
        },
      ],
    }),
  )
  expect(invalid?.fatal).toBe(true)
  expect(invalid?.blocked).toBe(true)
  expect(invalid?.projection).toBeNull()
})

test('capability_matrix_preserves_stop_unknown_disabled_behavior', async () => {
  const user = userEvent.setup()
  const session = chatSession('clw_ses_matrix_stop', '能力矩阵停止会话')
  const requestId = 'req_matrix_stop_0001'
  const request = chatRequest(requestId, session.id, '重连后确认停止能力')
  const running = { request_id: requestId, seq: 1, event: { kind: 'status', status: 'running' } }
  let detail: unknown = chatDetail(session, [request], [running], {
    targetCapabilities: makeTargetCaps({ connection_generation: 7 }),
    activeRequestId: requestId,
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url.startsWith(`/api/sessions/${session.id}/events`) && (!init?.method || init.method === 'GET')) {
      return json(200, {
        session_id: session.id,
        events: [],
        latest_seq: 1,
        last_seq: 1,
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const baseProps = {
    csrfToken: 'csrf-token-123',
    connection: 'connected' as const,
    target: {
      environmentId: 'env_laptop_alice',
      deviceName: 'laptop',
      systemAccount: 'alice',
      instanceId: 'opencode-work',
      toolLabel: 'OpenCode',
      directory: '/work/project',
      canonicalDirectory: '/work/project',
      connectionGeneration: 7,
      model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
    } satisfies ChatTarget,
    chatEvents: [] as ChatEventMessage[],
    chatResync: 0,
    onSessionExpired: vi.fn(),
  }
  const view = render(
    <Chat {...baseProps} environments={environmentsAt(7)} />,
  )
  await user.click(await screen.findByRole('button', { name: /能力矩阵停止会话/ }))
  expect(await screen.findByText('运行中')).toBeTruthy()
  expect(screen.getByRole('button', { name: '停止' }).hasAttribute('disabled')).toBe(false)

  detail = chatDetail(
    session,
    [request],
    [
      running,
      {
        request_id: requestId,
        seq: 2,
        event: { kind: 'text', message_id: 'msg_matrix_stop', text: '新代次能力未知已应用' },
      },
    ],
    {
      targetCapabilities: makeTargetCaps(
        {
          connection_generation: 8,
          supports_interrupt: entry('blocked', 'unknown'),
        },
        {
          supports_interrupt: false,
          interrupt_capability: 'unknown',
        },
      ),
      activeRequestId: requestId,
    },
  )
  view.rerender(<Chat {...baseProps} environments={environmentsAt(8)} chatResync={1} />)
  expect(await screen.findByText('新代次能力未知已应用')).toBeTruthy()
  const disabledStop = screen.getByRole('button', { name: '停止' })
  expect(disabledStop.hasAttribute('disabled')).toBe(true)
  const reason = screen.getByText('当前连接尚未确认实例是否支持主动停止，暂时无法停止。')
  expect(reason.id).toBeTruthy()
  expect(disabledStop.getAttribute('aria-describedby')).toBe(reason.id)
})

test('target_selection_props_remain_compatible', async () => {
  const user = userEvent.setup()
  const checkResponse = (body: { instance_id: string; directory: string }) => ({
    target: {
      environment_id: 'env_laptop_alice',
      instance_id: body.instance_id,
      directory: body.directory,
      canonical_directory: `/real${body.directory}`,
      connection_generation: 1,
    },
    models: [
      {
        provider_id: 'litellm',
        id: 'glm--glm-5.4',
        name: 'GLM 5.4',
        variants: [],
        tools: true,
      },
    ],
  })
  vi.stubGlobal(
    'fetch',
    targetServer({
      generation: () => 1,
      check: (body) => checkResponse(body),
    }),
  )
  const onTargetChange = vi.fn()
  render(
    <TargetSelection
      environments={environmentsAt(1)}
      csrfToken="csrf-token-123"
      connection="connected"
      onSessionExpired={vi.fn()}
      onTargetChange={onTargetChange}
    />,
  )
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await chooseTarget(user, target)
  await user.type(target.getByLabelText('工作目录'), '/work/a')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/a」')).toBeTruthy()
  // Older Server responses without target_capabilities keep the classic UI.
  expect(screen.queryByRole('region', { name: '多工具能力矩阵' })).toBeNull()
  await user.click(await target.findByRole('combobox', { name: '模型' }))
  await user.click(await screen.findByRole('option', { name: /GLM 5\.4/ }))
  await waitFor(() => expect(onTargetChange).toHaveBeenLastCalledWith(expect.objectContaining({
    environmentId: 'env_laptop_alice',
    instanceId: 'opencode-work',
    connectionGeneration: 1,
    model: { provider_id: 'litellm', id: 'glm--glm-5.4', variant: 'default' },
  })))
  expect(onTargetChange).toHaveBeenLastCalledWith(
    expect.objectContaining({
      deviceName: 'laptop',
      systemAccount: 'alice',
      toolLabel: 'OpenCode',
    }),
  )

  cleanup()
  vi.unstubAllGlobals()
  vi.stubGlobal(
    'fetch',
    targetServer({
      generation: () => 1,
      check: (body) => ({
        ...checkResponse(body),
        target_capabilities: {
          interactions: ['permission'],
          supports_interrupt: true,
          interrupt_capability: 'supported',
        },
      }),
    }),
  )
  render(
    <TargetSelection
      environments={environmentsAt(1)}
      csrfToken="csrf-token-123"
      connection="connected"
      onSessionExpired={vi.fn()}
    />,
  )
  const legacyTarget = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await chooseTarget(user, legacyTarget)
  await user.type(legacyTarget.getByLabelText('工作目录'), '/work/legacy')
  await user.click(legacyTarget.getByRole('button', { name: '校验目录' }))
  expect(await legacyTarget.findByText('实际目录：「/real/work/legacy」')).toBeTruthy()
  expect(await legacyTarget.findByRole('combobox', { name: '模型' })).toBeTruthy()
  expect(screen.queryByRole('region', { name: '多工具能力矩阵' })).toBeNull()
})

test('parse_target_capabilities_fails_closed_for_unknown_malformed_and_mismatched_projections', () => {
  const allBlocked = parseTargetCapabilities({
    interactions: [],
    supports_interrupt: false,
    interrupt_capability: 'unknown',
    capabilities: makeProjection({
      connection_generation: 1,
      interactions: { permission: entry('blocked'), question: entry('blocked') },
      supports_interrupt: entry('blocked'),
      supports_history_replay: entry('blocked'),
      supports_permission_reject_message: entry('blocked'),
      supports_steer: entry('blocked'),
      supports_tool_injection: entry('blocked'),
      supports_config_options: entry('blocked'),
    }),
  })
  expect(allBlocked?.projection).not.toBeNull()
  expect(allBlocked?.blocked).toBe(false)
  expect(allBlocked?.fatal).toBe(false)
  expect(allBlocked?.interactions).toEqual([])
  expect(allBlocked?.supportsInterrupt).toBe(false)
  expect(allBlocked?.interruptCapability).toBe('unknown')
  expect(isTargetCapabilitiesFailClosed(allBlocked)).toBe(true)

  expect(parseTargetCapabilities({ capabilities: null })?.blocked).toBe(true)
  expect(parseTargetCapabilities({ capabilities: null })?.fatal).toBe(false)
  expect(parseTargetCapabilities('bad')?.fatal).toBe(true)
  expect(parseTargetCapabilities(makeTargetCaps(), { instanceId: 'other' })?.fatal).toBe(true)
  expect(
    parseTargetCapabilities(makeTargetCaps(), { connectionGeneration: 8 })?.fatal,
  ).toBe(true)
  expect(
    parseTargetCapabilities(
      makeTargetCaps({
        supports_config_options: entry('unsupported', 'adapter_projection'),
        config_options: [
          {
            id: 'x',
            label: 'X',
            kind: 'select',
            current_value: 'a',
            choices: [{ value: 'a', label: 'A', description: '' }],
            source: 'native',
          },
        ],
      }),
    )?.fatal,
  ).toBe(true)
  expect(parseTargetCapabilities(makeTargetCaps({ tool: 'unknown-tool' }))?.fatal).toBe(true)

  for (const badEntry of [
    {},
    { state: 123, source: 'probe' },
    { state: 'supported' },
    { state: 'supported', source: '' },
    { state: 'supported', source: 42 },
    { state: 'supported', source: 'unknown' },
  ]) {
    expect(
      parseTargetCapabilities(makeTargetCaps({ supports_interrupt: badEntry }))?.fatal,
    ).toBe(true)
  }
  // Unknown legal string enums fold to blocked/unknown instead of becoming fatal.
  const folded = parseTargetCapabilities(
    makeTargetCaps({
      supports_interrupt: { state: 'future_state', source: 'probe' },
      supports_steer: { state: 'blocked', source: 'future_source' },
    }),
  )
  expect(folded?.fatal).toBe(false)
  expect(folded?.projection?.supportsInterrupt).toEqual({ state: 'blocked', source: 'unknown' })
  expect(folded?.projection?.supportsSteer).toEqual({ state: 'blocked', source: 'unknown' })

  // Legacy compat-only objects keep the pre-projection behavior.
  const legacy = parseTargetCapabilities({
    interactions: ['permission'],
    supports_interrupt: true,
    interrupt_capability: 'unknown',
  })
  expect(legacy?.projection).toBeNull()
  expect(legacy?.blocked).toBe(false)
  expect(legacy?.interactions).toEqual(['permission'])
  expect(legacy?.supportsInterrupt).toBe(false)
  expect(legacy?.interruptCapability).toBe('unknown')
})

test('capability_matrix_config_options_only_supported_and_rejects_out_of_catalog_values', async () => {
  const user = userEvent.setup()
  const onConfigSubmit = vi.fn()
  const capabilities = parsedCapabilities(
    makeProjection({
      supports_config_options: entry('supported', 'probe'),
      config_options: [
        {
          id: 'effort',
          label: '推理强度',
          kind: 'select',
          current_value: 'low',
          choices: [
            { value: 'low', label: '低', description: '较快' },
            { value: 'high', label: '高', description: '更深入' },
          ],
          source: 'native',
        },
        {
          id: 'mode',
          label: '执行模式',
          kind: 'select',
          current_value: null,
          choices: [
            { value: 'fast', label: '快速', description: '' },
            { value: 'safe', label: '安全', description: '' },
          ],
          source: 'adapter_projection',
        },
      ],
    }),
  )
  expect(
    validateConfigSubmission(capabilities, {
      effort: 'ultra',
      mode: 'fast',
    }),
  ).toEqual({
    ok: false,
    error: '配置项「推理强度」的值不在可用选项内，已拒绝提交。',
  })
  expect(
    validateConfigSubmission(capabilities, {
      effort: 'low',
      mode: 'fast',
      extra: 'out-of-catalog',
    }),
  ).toEqual({
    ok: false,
    error: '提交包含目录外的配置项，已拒绝。',
  })
  const emptyConfig = parsedCapabilities(
    makeProjection({
      supports_config_options: entry('supported', 'probe'),
      config_options: [],
    }),
  )
  expect(validateConfigSubmission(emptyConfig, {})).toEqual({
    ok: false,
    error: '当前实例未声明可编辑配置项，不能提交。',
  })

  const { container } = render(
    <TargetCapabilityMatrix
      groups={[
        {
          tool: 'opencode',
          toolLabel: 'OpenCode',
          instanceId: 'opencode-work',
          connectionGeneration: 7,
          capabilities,
          models: [],
          onSelectModel: vi.fn(),
        },
      ]}
      onConfigSubmit={onConfigSubmit}
    />,
  )
  const effort = screen.getByLabelText('推理强度') as HTMLSelectElement
  const mode = screen.getByLabelText('执行模式') as HTMLSelectElement
  expect(effort.value).toBe('low')
  expect(mode.value).toBe('')
  expect(Array.from(effort.options).map((option) => option.value)).toEqual(['', 'low', 'high'])
  expect(container.querySelectorAll('input')).toHaveLength(0)

  await user.click(screen.getByRole('button', { name: '应用配置选项' }))
  const errorAlert = await screen.findByRole('alert')
  expect(errorAlert.textContent).toContain(
    '配置项「执行模式」的值不在可用选项内，已拒绝提交。',
  )
  expect(errorAlert.id).toBeTruthy()
  for (const field of [effort, mode]) {
    const describedBy = field.getAttribute('aria-describedby')
    expect(describedBy).toBeTruthy()
    expect(describedBy).toBe(errorAlert.id)
    expect(document.getElementById(describedBy ?? '')).toBe(errorAlert)
  }
  expect(onConfigSubmit).not.toHaveBeenCalled()

  await user.selectOptions(effort, 'high')
  expect(effort.getAttribute('aria-describedby')).toBeNull()
  expect(mode.getAttribute('aria-describedby')).toBeNull()
  await user.selectOptions(mode, 'safe')
  await user.click(screen.getByRole('button', { name: '应用配置选项' }))
  expect(onConfigSubmit).toHaveBeenCalledTimes(1)
  expect(onConfigSubmit).toHaveBeenCalledWith({
    tool: 'opencode',
    instanceId: 'opencode-work',
    connectionGeneration: 7,
    values: { effort: 'high', mode: 'safe' },
  })
  expect(screen.getByText('配置选项已校验并应用，仅限当前目标代次。')).toBeTruthy()
})

test('target_selection_fails_closed_on_unknown_empty_and_malformed_projections', async () => {
  const user = userEvent.setup()
  const allBlocked = makeProjection({
    connection_generation: 1,
    interactions: { permission: entry('blocked'), question: entry('blocked') },
    supports_interrupt: entry('blocked'),
    supports_history_replay: entry('blocked'),
    supports_permission_reject_message: entry('blocked'),
    supports_steer: entry('blocked'),
    supports_tool_injection: entry('blocked'),
    supports_config_options: entry('blocked'),
  })
  const cases: Array<{
    name: string
    capabilities: (body: { instance_id: string; directory: string }) => unknown
    expectMatrix: boolean
    expectError: boolean
  }> = [
    {
      name: 'all-blocked',
      capabilities: (body) => ({
        ...checkResponseFor(body, 1),
        target_capabilities: {
          interactions: [],
          supports_interrupt: false,
          interrupt_capability: 'unknown',
          capabilities: allBlocked,
        },
      }),
      expectMatrix: true,
      expectError: false,
    },
    {
      name: 'explicit-null-field',
      capabilities: (body) => ({
        ...checkResponseFor(body, 1),
        target_capabilities: null,
      }),
      expectMatrix: true,
      expectError: false,
    },
    {
      name: 'mismatched-generation',
      capabilities: (body) => ({
        ...checkResponseFor(body, 1),
        target_capabilities: makeTargetCaps({ connection_generation: 99 }),
      }),
      expectMatrix: false,
      expectError: true,
    },
  ]

  for (const item of cases) {
    const onTargetChange = vi.fn()
    vi.stubGlobal(
      'fetch',
      targetServer({
        generation: () => 1,
        check: (body) => ({
          target: {
            environment_id: 'env_laptop_alice',
            instance_id: body.instance_id,
            directory: body.directory,
            canonical_directory: `/real${body.directory}`,
            connection_generation: 1,
          },
          models: [
            {
              provider_id: 'litellm',
              id: 'glm--glm-5.4',
              name: 'GLM 5.4',
              variants: [],
              tools: true,
            },
          ],
          ...(item.capabilities(body) as Record<string, unknown>),
        }),
      }),
    )
    render(
      <TargetSelection
        environments={environmentsAt(1)}
        csrfToken="csrf-token-123"
        connection="connected"
        onSessionExpired={vi.fn()}
        onTargetChange={onTargetChange}
      />,
    )
    const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
    await chooseTarget(user, target)
    await user.type(target.getByLabelText('工作目录'), '/work/blocked')
    await user.click(target.getByRole('button', { name: '校验目录' }))
    if (item.expectError) {
      expect(
        await target.findByText('查询失败：返回的目标与当前选择不一致。'),
      ).toBeTruthy()
      expect(screen.queryByRole('region', { name: '多工具能力矩阵' })).toBeNull()
    } else {
      expect(await target.findByText('实际目录：「/real/work/blocked」')).toBeTruthy()
      expect(screen.getByRole('region', { name: '多工具能力矩阵' })).toBeTruthy()
      expect(target.getByText(/当前能力未知或尚未确认/)).toBeTruthy()
    }
    expect(target.queryByRole('combobox', { name: '模型' })).toBeNull()
    expect(screen.queryByRole('button', { name: /选择模型/ })).toBeNull()
    expect(onTargetChange).toHaveBeenLastCalledWith(null)
    cleanup()
    vi.unstubAllGlobals()
  }
})

test('target_selection_matrix_selects_exact_full_model_tuple', async () => {
  const user = userEvent.setup()
  const onTargetChange = vi.fn()
  vi.stubGlobal(
    'fetch',
    targetServer({
      generation: () => 1,
      check: (body) => ({
        target: {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: `/real${body.directory}`,
          connection_generation: 1,
        },
        models: [
          { provider_id: 'a/b', id: 'c', name: 'Same Model', variants: [], tools: true },
          {
            provider_id: 'a',
            id: 'b/c',
            name: 'Same Model',
            variants: ['low', 'high'],
            tools: false,
          },
        ],
        target_capabilities: makeTargetCaps({ connection_generation: 1 }),
      }),
    }),
  )
  render(
    <TargetSelection
      environments={environmentsAt(1)}
      csrfToken="csrf-token-123"
      connection="connected"
      onSessionExpired={vi.fn()}
      onTargetChange={onTargetChange}
    />,
  )
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await chooseTarget(user, target)
  await user.type(target.getByLabelText('工作目录'), '/work/tuple')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/tuple」')).toBeTruthy()
  const button = await screen.findByRole('button', {
    name: '选择模型 Same Model（opencode / a / b/c / high）',
  })
  await user.click(button)
  await waitFor(() =>
    expect(onTargetChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        model: { provider_id: 'a', id: 'b/c', variant: 'high' },
      }),
    ),
  )
  expect(screen.queryByRole('button', { name: /\/ max/ })).toBeNull()
  await user.click(await target.findByRole('combobox', { name: '思考强度' }))
  expect(screen.queryByRole('option', { name: 'max' })).toBeNull()
})

test('target_selection_loads_multi_tool_instances_and_renders_capability_matrix', async () => {
  const user = userEvent.setup()
  const onTargetChange = vi.fn()
  const checkedInstances: string[] = []
  vi.stubGlobal(
    'fetch',
    targetServer({
      generation: () => 1,
      instances: [
        {
          id: 'opencode-work',
          tool: 'opencode',
          tool_label: 'OpenCode',
          system_account: 'alice',
          status: 'available',
        },
        {
          id: 'codex-work',
          tool: 'codex',
          tool_label: 'Codex',
          system_account: 'alice',
          status: 'available',
        },
        {
          id: 'hermes-work',
          tool: 'hermes',
          tool_label: 'Hermes',
          system_account: 'alice',
          status: 'available',
        },
      ],
      check: (body) => {
        checkedInstances.push(body.instance_id)
        const targetPayload = {
          environment_id: 'env_laptop_alice',
          instance_id: body.instance_id,
          directory: body.directory,
          canonical_directory: `/real${body.directory}`,
          connection_generation: 1,
        }
        if (body.instance_id === 'codex-work') {
          return {
            target: targetPayload,
            models: [
              {
                provider_id: 'codex',
                id: 'gpt-5.4',
                name: 'GPT 5.4',
                variants: ['high'],
                tools: true,
              },
            ],
            target_capabilities: makeTargetCaps({
              tool: 'codex',
              instance_id: 'codex-work',
              connection_generation: 1,
              supports_config_options: entry('unsupported', 'adapter_projection'),
              config_options: [],
            }),
          }
        }
        if (body.instance_id === 'hermes-work') {
          return {
            target: targetPayload,
            models: [
              {
                provider_id: 'anthropic',
                id: 'claude-sonnet',
                name: 'Claude Sonnet',
                variants: [],
                tools: true,
              },
            ],
            target_capabilities: makeTargetCaps({
              tool: 'hermes',
              instance_id: 'hermes-work',
              connection_generation: 1,
              supports_config_options: entry('supported', 'probe'),
              config_options: [
                {
                  id: 'effort',
                  label: '推理强度',
                  kind: 'select',
                  current_value: 'low',
                  choices: [
                    { value: 'low', label: '低', description: '' },
                    { value: 'high', label: '高', description: '' },
                  ],
                  source: 'native',
                },
              ],
            }),
          }
        }
        throw new Error('unexpected target/check instance ' + body.instance_id)
      },
    }),
  )
  render(
    <TargetSelection
      environments={environmentsAt(1)}
      csrfToken="csrf-token-123"
      connection="connected"
      onSessionExpired={vi.fn()}
      onTargetChange={onTargetChange}
    />,
  )
  const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
  const instanceList = await target.findByRole('list', { name: '实例核对' })
  expect(within(instanceList).getByText('OpenCode · opencode-work')).toBeTruthy()
  expect(within(instanceList).getByText('Codex · codex-work')).toBeTruthy()
  expect(within(instanceList).getByText('Hermes · hermes-work')).toBeTruthy()
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  expect(await screen.findByRole('option', { name: /OpenCode · opencode-work/ })).toBeTruthy()
  expect(screen.getByRole('option', { name: /Codex · codex-work/ })).toBeTruthy()
  expect(screen.getByRole('option', { name: /Hermes · hermes-work/ })).toBeTruthy()
  await user.click(screen.getByRole('option', { name: /Codex · codex-work/ }))
  await user.type(target.getByLabelText('工作目录'), '/work/multi')
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/multi」')).toBeTruthy()
  const codexRegion = await screen.findByRole('region', { name: 'Codex · codex-work' })
  expect(
    within(codexRegion).getByText('配置选项编辑控件已隐藏：实例明确声明不支持。'),
  ).toBeTruthy()
  expect(within(codexRegion).queryByRole('button', { name: '应用配置选项' })).toBeNull()
  expect(codexRegion.querySelectorAll('select')).toHaveLength(0)
  await user.click(
    within(codexRegion).getByRole('button', {
      name: '选择模型 GPT 5.4（codex / codex / gpt-5.4 / high）',
    }),
  )
  await waitFor(() =>
    expect(onTargetChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        instanceId: 'codex-work',
        toolLabel: 'Codex',
        model: { provider_id: 'codex', id: 'gpt-5.4', variant: 'high' },
      }),
    ),
  )

  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /Hermes · hermes-work/ }))
  await user.click(target.getByRole('button', { name: '校验目录' }))
  expect(await target.findByText('实际目录：「/real/work/multi」')).toBeTruthy()
  const hermesRegion = await screen.findByRole('region', { name: 'Hermes · hermes-work' })
  const effort = within(hermesRegion).getByLabelText('推理强度') as HTMLSelectElement
  expect(effort.value).toBe('low')
  await user.selectOptions(effort, 'high')
  await user.click(within(hermesRegion).getByRole('button', { name: '应用配置选项' }))
  expect(
    await within(hermesRegion).findByText(
      '配置选项已校验，仅限当前目标代次；不会随当前消息提交。',
    ),
  ).toBeTruthy()
  await user.click(
    within(hermesRegion).getByRole('button', {
      name: '选择模型 Claude Sonnet（hermes / anthropic / claude-sonnet / default）',
    }),
  )
  await waitFor(() =>
    expect(onTargetChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        instanceId: 'hermes-work',
        toolLabel: 'Hermes',
        model: { provider_id: 'anthropic', id: 'claude-sonnet', variant: 'default' },
      }),
    ),
  )
  expect(checkedInstances).toEqual(['codex-work', 'hermes-work'])
})

test('target_selection_rejects_mismatched_tool_labels_and_duplicate_instance_ids', async () => {
  const user = userEvent.setup()
  const base = {
    id: 'opencode-work',
    tool: 'opencode',
    tool_label: 'OpenCode',
    system_account: 'alice',
    status: 'available',
  }
  const invalidCatalogs: Array<{ name: string; instances: unknown[] }> = [
    {
      name: 'codex + OpenCode',
      instances: [{ ...base, id: 'codex-work', tool: 'codex', tool_label: 'OpenCode' }],
    },
    {
      name: 'codex + Hermes',
      instances: [{ ...base, id: 'codex-work', tool: 'codex', tool_label: 'Hermes' }],
    },
    {
      name: 'hermes + OpenCode',
      instances: [{ ...base, id: 'hermes-work', tool: 'hermes', tool_label: 'OpenCode' }],
    },
    {
      name: 'opencode + Codex',
      instances: [{ ...base, tool_label: 'Codex' }],
    },
    {
      name: 'unknown tool',
      instances: [{ ...base, tool: 'shell', tool_label: 'OpenCode' }],
    },
    {
      name: 'missing tool_label',
      instances: [{ ...base, tool_label: undefined }],
    },
    {
      name: 'empty tool_label',
      instances: [{ ...base, tool_label: '' }],
    },
    {
      name: 'invalid instance id',
      instances: [{ ...base, id: 'bad id' }],
    },
    {
      name: 'duplicate instance id',
      instances: [
        base,
        { ...base, tool: 'codex', tool_label: 'Codex' },
      ],
    },
  ]

  for (const item of invalidCatalogs) {
    vi.stubGlobal(
      'fetch',
      targetServer({
        generation: () => 1,
        instances: item.instances,
        check: () => {
          throw new Error(`unexpected target/check for ${item.name}`)
        },
      }),
    )
    render(
      <TargetSelection
        environments={environmentsAt(1)}
        csrfToken="csrf-token-123"
        connection="connected"
        onSessionExpired={vi.fn()}
      />,
    )
    const target = within(screen.getByRole('region', { name: '发送前目标选择' }))
    await user.click(await target.findByRole('combobox', { name: '运行环境' }))
    await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
    expect(
      await target.findByText('查询失败：实例目录响应不属于当前运行环境。'),
    ).toBeTruthy()
    expect(target.queryByRole('list', { name: '实例核对' })).toBeNull()
    expect(target.queryByRole('combobox', { name: 'Agent 实例' })).toBeNull()
    cleanup()
    vi.unstubAllGlobals()
  }
})

test('chat_projection_narrows_interaction_capabilities_and_fails_closed_when_stale', async () => {
  const user = userEvent.setup()
  const session = chatSession('clw_ses_projection_interaction', '投影交互能力会话')
  const request = chatRequest('req_projection_interaction_1', session.id, '等待权限审批')
  const running = {
    request_id: request.request_id,
    seq: 1,
    event: { kind: 'status', status: 'running' },
  }
  const permission = {
    interaction_id: 'permission:per_projection',
    request_id: request.request_id,
    environment_id: 'env_laptop_alice',
    connection_generation: 7,
    kind: 'permission',
    item_id: 'per_projection',
    state: 'pending',
    spec: {
      kind: 'permission',
      permission_id: 'per_projection',
      action: 'write',
      resources: [
        { raw: 'notes.txt', resolved: '/work/project/notes.txt', outside_workspace: false },
      ],
      message: '写入 notes.txt',
      source_tool: 'call_projection',
      working_directory: '/work/project',
      options: ['once', 'reject'],
    },
    decision: null,
    answer_summary: null,
    outcome: null,
    created_at: 1,
    updated_at: 1,
  }
  let detail: unknown = chatDetail(session, [request], [running], {
    interactions: [permission],
    targetCapabilities: makeTargetCaps(
      {
        tool: 'opencode',
        instance_id: 'opencode-work',
        connection_generation: 7,
        interactions: {
          permission: entry('blocked', 'unknown'),
          question: entry('supported'),
        },
      },
      { interactions: ['permission', 'question'] },
    ),
  })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions' && (!init?.method || init.method === 'GET')) {
      return json(200, { sessions: [session] })
    }
    if (url.startsWith(`/api/sessions/${session.id}/events`) && (!init?.method || init.method === 'GET')) {
      return json(200, {
        session_id: session.id,
        events: [],
        latest_seq: 2,
        last_seq: 2,
        has_more: false,
        next_cursor: null,
      })
    }
    if (url === `/api/sessions/${session.id}` && (!init?.method || init.method === 'GET')) {
      return json(200, detail)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const baseProps = {
    csrfToken: 'csrf-token-123',
    connection: 'connected' as const,
    target: null,
    chatEvents: [] as ChatEventMessage[],
    chatResync: 0,
    onSessionExpired: vi.fn(),
  }
  const view = render(<Chat {...baseProps} environments={environmentsAt(7)} />)
  await user.click(await screen.findByRole('button', { name: /投影交互能力会话/ }))
  expect(await screen.findByText('权限审批')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
  expect(screen.queryByRole('button', { name: '拒绝' })).toBeNull()
  expect(
    screen.getAllByText('当前运行环境未声明支持处理此待办，无法提交。').length,
  ).toBeGreaterThan(0)

  detail = chatDetail(
    session,
    [request],
    [
      running,
      {
        request_id: request.request_id,
        seq: 2,
        event: { kind: 'text', message_id: 'msg_projection_supported', text: '投影权限恢复支持' },
      },
    ],
    {
      interactions: [permission],
      targetCapabilities: makeTargetCaps(
        {
          tool: 'opencode',
          instance_id: 'opencode-work',
          connection_generation: 7,
        },
        { interactions: ['permission', 'question'] },
      ),
    },
  )
  view.rerender(<Chat {...baseProps} environments={environmentsAt(7)} chatResync={1} />)
  expect(await screen.findByText('投影权限恢复支持')).toBeTruthy()
  expect(await screen.findByRole('button', { name: '仅允许这一次' })).toBeTruthy()

  // A projection bound to a stale generation fails closed even if the legacy
  // compat list still claims permission support.
  detail = chatDetail(
    session,
    [request],
    [
      running,
      {
        request_id: request.request_id,
        seq: 2,
        event: { kind: 'text', message_id: 'msg_projection_supported', text: '投影权限恢复支持' },
      },
      {
        request_id: request.request_id,
        seq: 3,
        event: { kind: 'text', message_id: 'msg_projection_stale', text: '旧代次投影已失效' },
      },
    ],
    {
      interactions: [permission],
      targetCapabilities: makeTargetCaps(
        {
          tool: 'opencode',
          instance_id: 'opencode-work',
          connection_generation: 7,
        },
        { interactions: ['permission', 'question'] },
      ),
    },
  )
  view.rerender(<Chat {...baseProps} environments={environmentsAt(8)} chatResync={2} />)
  expect(await screen.findByText('旧代次投影已失效')).toBeTruthy()
  await waitFor(() => expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull())
  expect(
    screen.getAllByText('未获取到运行环境能力，暂不能提交。').length,
  ).toBeGreaterThan(0)
})

function environmentsAt(generation: number): TargetEnvironment[] {
  return [
    {
      id: 'env_laptop_alice',
      device_name: 'laptop',
      system_account: 'alice',
      status: 'online',
      connection_generation: generation,
    },
  ]
}

function checkResponseFor(
  body: { instance_id: string; directory: string },
  generation: number,
) {
  return {
    target: {
      environment_id: 'env_laptop_alice',
      instance_id: body.instance_id,
      directory: body.directory,
      canonical_directory: `/real${body.directory}`,
      connection_generation: generation,
    },
    models: [
      {
        provider_id: 'litellm',
        id: 'glm--glm-5.4',
        name: 'GLM 5.4',
        variants: [],
        tools: true,
      },
    ],
  }
}

function targetServer(options: {
  generation: () => number
  check: (body: {
    instance_id: string
    directory: string
    connection_generation: number
  }) => unknown
  instances?: unknown[]
}) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/environments/env_laptop_alice/instances') {
      return json(200, {
        environment: { id: 'env_laptop_alice', connection_generation: options.generation() },
        instances: options.instances ?? [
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
    if (url === '/api/environments/env_laptop_alice/target/check' && init?.method === 'POST') {
      const body = JSON.parse(String(init.body)) as {
        instance_id: string
        directory: string
        connection_generation: number
      }
      const result = options.check(body)
      return result instanceof Response ? result : json(200, result)
    }
    throw new Error('unexpected request ' + url)
  })
}

async function chooseTarget(
  user: ReturnType<typeof userEvent.setup>,
  target: ReturnType<typeof within>,
) {
  await user.click(await target.findByRole('combobox', { name: '运行环境' }))
  await user.click(await screen.findByRole('option', { name: /laptop · alice/ }))
  await target.findByRole('list', { name: '实例核对' })
  await user.click(target.getByRole('combobox', { name: 'Agent 实例' }))
  await user.click(await screen.findByRole('option', { name: /OpenCode · opencode-work/ }))
}

function chatSession(id: string, first: string) {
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
    updated_at: 10,
    first_message: first,
  }
}

function chatRequest(id: string, sessionId: string, text: string) {
  return {
    request_id: id,
    session_id: sessionId,
    text,
    state: 'accepted',
    error: null,
    created_at: 1,
    updated_at: 10,
  }
}

function chatDetail(
  session: ReturnType<typeof chatSession>,
  requests: ReturnType<typeof chatRequest>[],
  events: unknown[],
  options: {
    interactions?: unknown[]
    targetCapabilities?: unknown
    activeRequestId?: string | null
  } = {},
) {
  const interactions = options.interactions ?? []
  return {
    session,
    requests,
    events,
    interactions,
    latest_seq: events.reduce<number>(
      (max, item) => Math.max(max, Number((item as { seq?: number }).seq ?? 0)),
      0,
    ),
    pending_interaction_count: interactions.length,
    target_capabilities: options.targetCapabilities ?? null,
    active_request_id: options.activeRequestId ?? null,
    stop_pending: false,
  }
}
