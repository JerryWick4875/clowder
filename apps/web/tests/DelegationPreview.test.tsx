import { act, cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationPreview } from '../src/DelegationPreview'
import { Chat } from '../src/Chat'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

const environment = {
  id: 'remote', device_name: 'Lab', system_account: 'alice',
  status: 'online' as const, connection_generation: 7,
}
const binding = { environment_id: 'remote', instance_id: 'work', directory: '/work' }
const checked = { ...binding, canonical_directory: '/real/work', connection_generation: 7 }
const model = { provider_id: 'lab', model_id: 'review', variant: 'high' }
const spec = { ...binding, system_account: 'alice', ...model }
const supported = { state: 'supported', source: 'probe' }
const resolved = {
  ...checked, ...spec, status: 'online', supports_delegation: true,
  catalog_digest: 'a'.repeat(64), tool: 'opencode',
  capabilities: {
    tool_source: 'projection', interactions: { permission: supported, question: supported },
    supports_interrupt: supported, supports_history_replay: supported,
    supports_permission_reject_message: supported, supports_steer: supported,
    supports_tool_injection: supported, supports_config_options: supported,
  },
}
function result() {
  return { resolved_target: resolved, expires_at: Math.floor(Date.now() / 1000) + 120,
    target_handle: 'th_' + 'a'.repeat(43) }
}

async function setup(resolve = async () => Response.json(result())) {
  const user = userEvent.setup()
  const onPreviewChange = vi.fn()
  const props = {
    environments: [environment], csrfToken: 'test', connection: 'connected' as const,
    parentSessionId: 'root', onSessionExpired: vi.fn(), onPreviewChange,
  }
  const fetchMock = vi.fn(async (url: string, _init?: RequestInit) => {
    if (url.endsWith('/instances')) return Response.json({ environment, instances: [
      { id: 'work', tool: 'opencode', tool_label: 'OpenCode', status: 'available', system_account: 'alice' },
    ] })
    if (url.endsWith('/target/check')) return Response.json({ target: checked, models: [
      { provider_id: 'lab', id: 'review', name: 'Review', variants: ['low', 'high'], tools: true },
      { provider_id: 'lab', id: 'plain', name: 'Plain', variants: [], tools: true },
      { provider_id: 'lab', id: 'explicit', name: 'Explicit', variants: ['default', 'high'], tools: true },
    ] })
    if (url === '/api/delegations/target/resolve') return resolve()
    throw new Error('Unexpected request')
  })
  vi.stubGlobal('fetch', fetchMock)
  const view = render(<DelegationPreview {...props} />)
  const choose = async (name: string, option: RegExp) => {
    await user.click(await screen.findByRole('combobox', { name }))
    await user.click(await screen.findByRole('option', { name: option }))
  }
  await user.click(screen.getByRole('button', { name: '委派' }))
  await choose('运行环境', /Lab/)
  await choose('Agent 实例', /OpenCode/)
  await user.type(screen.getByLabelText('工作目录'), '/work')
  await user.click(screen.getByRole('button', { name: '校验目录' }))
  await choose('模型', /Review/)
  await choose('思考强度', /high/)
  return { user, view, props, choose, fetchMock, onPreviewChange,
    preview: () => user.click(screen.getByRole('button', { name: '核对目标' })) }
}

test('resolve_remote_target', async () => {
  const data = result()
  const { preview, fetchMock, onPreviewChange } = await setup(async () => Response.json(data))
  expect(fetchMock).toHaveBeenCalledTimes(2)
  await preview()
  await screen.findByText('委派目标已核对')
  expect(fetchMock.mock.calls.map(([url]) => url)).toEqual([
    '/api/environments/remote/instances', '/api/environments/remote/target/check',
    '/api/delegations/target/resolve',
  ])
  expect(fetchMock.mock.calls[2]?.[1]).toEqual({
    method: 'POST', credentials: 'same-origin', cache: 'no-store',
    headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': 'test' },
    body: JSON.stringify({ parent_session_id: 'root', target: spec }),
  })
  expect(onPreviewChange).toHaveBeenLastCalledWith({
    parentSessionId: 'root', targetHandle: data.target_handle,
    expiresAt: data.expires_at, resolvedTarget: resolved,
  })
  expect(document.body.innerHTML).not.toContain(data.target_handle)
  expect(screen.getByText(/支持.*主动停止/)).toBeTruthy()
  expect(screen.getByText(/Lab.*alice.*OpenCode.*work/)).toBeTruthy()
  expect(screen.getByText('/real/work')).toBeTruthy()
  expect(screen.getByText(/lab.*review.*high/)).toBeTruthy()
})

test.each([
  { modelId: 'plain', option: /Plain/, variant: '', mismatch: 'default' },
  { modelId: 'explicit', option: /Explicit/, variant: 'default', mismatch: '' },
])('resolve distinguishes the declared variants of $modelId', async ({ modelId, option, variant, mismatch }) => {
  const target = { ...resolved, model_id: modelId, variant }
  let reply = target
  const { preview, choose, fetchMock, onPreviewChange } = await setup(async () =>
    Response.json({ ...result(), resolved_target: reply }))
  await choose('模型', option)
  if (variant) await choose('思考强度', /default/)
  else expect(screen.queryByRole('combobox', { name: '思考强度' })).toBeNull()
  await preview()
  expect(JSON.parse(String(fetchMock.mock.calls[2]?.[1]?.body)).target).toEqual({
    ...spec, model_id: modelId, variant,
  })
  await screen.findByText('委派目标已核对')
  expect(screen.getByText(variant ? 'lab / explicit / default' : 'lab / plain')).toBeTruthy()
  expect(onPreviewChange).toHaveBeenLastCalledWith(expect.objectContaining({ resolvedTarget: target }))
  reply = { ...target, variant: mismatch }
  await preview()
  expect((await screen.findByRole('alert')).textContent).toContain('重新校验')
  expect(onPreviewChange).toHaveBeenLastCalledWith(null)
})

test('stale_resolution_ignored', async () => {
  let finish!: (response: Response) => void
  const first = new Promise<Response>((resolve) => { finish = resolve })
  const latest = result()
  let count = 0
  const { preview, choose, onPreviewChange, user } = await setup(
    async () => ++count === 1 ? first : Response.json(latest),
  )
  await preview()
  await choose('思考强度', /low/)
  await choose('思考强度', /high/)
  await preview()
  await screen.findByText('委派目标已核对')
  await act(async () => finish(Response.json({ ...latest, target_handle: 'th_' + 'b'.repeat(43) })))
  expect(onPreviewChange).toHaveBeenLastCalledWith(expect.objectContaining({ targetHandle: latest.target_handle }))
  await user.clear(screen.getByLabelText('工作目录'))
  expect(screen.queryByText('委派目标已核对')).toBeNull()
  expect(onPreviewChange).toHaveBeenLastCalledWith(null)
})

test('unsupported_target_disabled', async () => {
  const data = result()
  const responses = [
    Response.json({ error: 'capability_unsupported' }, { status: 422 }),
    ...[{ supports_delegation: false }, { connection_generation: 9 },
      { capabilities: { ...resolved.capabilities, supports_steer: null } }].map((extra) =>
      Response.json({ ...data, resolved_target: { ...resolved, ...extra } })),
  ]
  const { preview, onPreviewChange } = await setup(async () => responses.shift()!)
  for (let i = 0; i < 4; i++) {
    await preview()
    expect((await screen.findByRole('alert')).textContent).toMatch(/不支持委派|重新校验/)
    expect(screen.queryByText('委派目标已核对')).toBeNull()
    expect(onPreviewChange).not.toHaveBeenCalled()
  }
})

test('expired_preview', async () => {
  const { preview, onPreviewChange } = await setup()
  await preview()
  await screen.findByText('委派目标已核对')
  // Advance wall time on resume without replacing the open dialog's animation frames.
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 120_000)
  act(() => document.dispatchEvent(new Event('visibilitychange')))
  expect(screen.getByRole('alert').textContent).toContain('已过期')
  expect(onPreviewChange).toHaveBeenLastCalledWith(null)
})

test('only an explicitly identified root session offers delegation', async () => {
  const sessions = ['child', 'legacy', 'root', 'bot'].map((id) => ({
    id, first_message: id, environment_id: 'remote', device_name: 'Lab', system_account: 'alice',
    instance_id: 'work', directory: '/work', canonical_directory: '/real/work',
    ...model, created_at: 1, updated_at: 1, bot_id: id === 'bot' ? 'bot-1' : null,
  }))
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return Response.json({ sessions })
    const session = sessions.find((s) => url === '/api/sessions/' + s.id)
    return Response.json({
      session, requests: [], events: [], interactions: [], latest_seq: 0, last_seq: 0,
      is_delegation_child: session?.id === 'legacy' ? undefined : session?.id === 'child',
    })
  })
  const user = userEvent.setup()
  render(<Chat environments={[environment]} csrfToken="test" connection="connected" target={null}
    chatEvents={[]} chatResync={0} onSessionExpired={vi.fn()} />)
  const entry = { name: '委派' }
  expect(screen.queryByRole('button', entry)).toBeNull()
  for (const session of sessions) {
    await user.click(await screen.findByRole('button', { name: new RegExp(session.id) }))
    if (session.id === 'root' || session.id === 'bot') {
      expect(await screen.findByRole('button', entry)).toBeTruthy()
    } else {
      expect(screen.queryByRole('button', entry)).toBeNull()
    }
  }
})

test('retry_after_discards_previous_preview', async () => {
  let attempt = 0
  const { preview, onPreviewChange } = await setup(async () => ++attempt === 1
    ? Response.json(result())
    : Response.json({ error: 'limit_exceeded' }, { status: 429, headers: { 'Retry-After': '37' } }))
  await preview()
  await screen.findByText('委派目标已核对')
  await preview()
  expect((await screen.findByRole('alert')).textContent).toContain('37 秒')
  expect(screen.queryByText('委派目标已核对')).toBeNull()
  expect(onPreviewChange).toHaveBeenLastCalledWith(null)
})

test.each(['parent', 'generation', 'offline', 'reconnecting', 'close'] as const)(
  'invalidates the preview on %s', async (reason) => {
    const { props, view, preview, user, onPreviewChange } = await setup()
    await preview()
    await screen.findByText('委派目标已核对')
    if (reason === 'close') await user.click(screen.getByRole('button', { name: '关闭' }))
    else if (reason === 'offline') act(() => window.dispatchEvent(new Event('offline')))
    else view.rerender(<DelegationPreview {...props}
      parentSessionId={reason === 'parent' ? 'other' : 'root'}
      connection={reason === 'reconnecting' ? 'reconnecting' : 'connected'}
      environments={[{ ...environment, connection_generation: reason === 'generation' ? 8 : 7 }]}
    />)
    expect(screen.queryByText('委派目标已核对')).toBeNull()
    expect(onPreviewChange).toHaveBeenLastCalledWith(null)
  },
)
