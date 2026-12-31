import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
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

async function setup(resolve = async () => Response.json(result()), dispatch?: (url: string) => Promise<Response>) {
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
    if (dispatch) {
      const sessions = ['root', 'other'].map(id => ({
        id, ...checked, ...spec, first_message: id, device_name: 'Lab', created_at: 1, updated_at: 1,
      }))
      if (url === '/api/sessions') return Response.json({ sessions })
      const session = sessions.find(s => url === '/api/sessions/' + s.id)
      if (session) return Response.json({
        session, requests: [], events: [], interactions: [], latest_seq: 0, last_seq: 0, is_delegation_child: false,
      })
      if (url === create || url === create + '/lookup') return dispatch(url)
      if (url === '/api/session-activity') return Response.json({ items: [] })
    }
    throw new Error('Unexpected request')
  })
  vi.stubGlobal('fetch', fetchMock)
  const view = render(dispatch
    ? <Chat {...props} target={null} chatEvents={[]} chatResync={0} />
    : <DelegationPreview {...props} />)
  if (dispatch) {
    await user.click(await screen.findByRole('button', { name: /root/ }))
    await screen.findByRole('button', { name: '委派' })
    fireEvent.change(screen.getByLabelText('消息'), { target: { value: '父草稿' } })
  }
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
  const sessions = ['child', 'legacy', 'root', 'bot', 'trial'].map((id) => ({
    id, first_message: id, environment_id: 'remote', device_name: 'Lab', system_account: 'alice',
    instance_id: 'work', directory: '/work', canonical_directory: '/real/work',
    ...model, created_at: 1, updated_at: 1, bot_id: id === 'bot' ? 'bot-1' : null,
  }))
  vi.stubGlobal('fetch', async (url: string) => {
    if (url === '/api/sessions') return Response.json({ sessions })
    const session = sessions.find((s) => url === '/api/sessions/' + s.id)
    return Response.json({
      session, requests: [], events: [], interactions: [], latest_seq: 0, last_seq: 0,
      delegation_dispatch_allowed: session?.id === 'trial' ? false : undefined,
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

const create = '/api/delegations'
const lookupReceipt = { delegation_id: 'dlg_confirmed_123456', state: 'running' }
const receipt = {
  ...lookupReceipt, root_delegation_id: lookupReceipt.delegation_id, depth: 1,
  parent_session_id: 'root', parent_delegation_id: null, caller_kind: 'http_browser',
}

async function prepare(dispatch: (url: string) => Promise<Response>) {
  const { user, preview, fetchMock } = await setup(undefined, dispatch)
  await preview()
  const input = await screen.findByLabelText('委派任务')
  const edit = (value: string) => fireEvent.change(input, { target: { value } })
  const confirm = screen.getByRole('button', { name: '确认派发' })
  const requests = () => fetchMock.mock.calls.filter(([url]) => url === create || url === create + '/lookup')
  return { user, edit, input, confirm, requests }
}

test('double_click_one_child', async () => {
  const { user, edit, input, confirm, requests } = await prepare(async () =>
    Response.json(receipt, { status: 202 }))
  expect((input as HTMLTextAreaElement).value).toBe('')
  for (const invalid of ['   ', '委'.repeat(2000) + 'x']) {
    edit(invalid)
    fireEvent.click(confirm)
    expect(requests()).toHaveLength(0)
  }
  const task = '委'.repeat(2000)
  edit(task)
  await user.dblClick(confirm)
  await screen.findByText(/派发时.*运行中/)
  expect(requests()).toHaveLength(1)
  const [url, init] = requests()[0]!
  expect(url).toBe(create)
  expect(init?.method).toBe('POST')
  expect(init?.headers).toEqual({
    'Content-Type': 'application/json', 'X-CSRF-Token': 'test', 'Idempotency-Key': expect.stringMatching(/^[a-z0-9-]{32,36}$/i),
  })
  expect(JSON.parse(String(init?.body))).toEqual({
    parent_session_id: 'root', target_handle: result().target_handle, task_text: task, wait_timeout_secs: 0,
  })
  expect(screen.getByDisplayValue('父草稿')).toBeTruthy()
})

test.each(['lost_response_lookup_only', 'delegation_without_random_uuid'])('%s', async scenario => {
  if (scenario === 'delegation_without_random_uuid') {
    vi.spyOn(crypto, 'getRandomValues').mockImplementation(value => {
      if (value instanceof Uint8Array) value.fill(0xab)
      return value
    })
    vi.stubGlobal('crypto', { getRandomValues: crypto.getRandomValues })
  }
  const { user, edit, confirm, requests } = await prepare(async url => {
    if (url === create) throw new TypeError('response lost')
    return Response.json(lookupReceipt)
  })
  edit('review')
  await user.click(confirm)
  await user.click(await screen.findByRole('button', { name: '核对派发结果' }))
  await screen.findByRole('button', { name: '定位本次委派' })
  expect(requests().map(([url]) => url)).toEqual([create, create + '/lookup'])
  const lookup = requests()[1]![1]
  if (scenario === 'delegation_without_random_uuid') {
    expect(new Headers(lookup?.headers).get('Idempotency-Key')).toBe('ab'.repeat(16))
  }
  expect(lookup).toMatchObject({
    method: 'POST', cache: 'no-store', credentials: 'same-origin',
    body: JSON.stringify({ parent_session_id: 'root' }),
  })
  expect(lookup?.headers).toEqual(requests()[0]![1]?.headers)
})

test.each([
  { depth: 2 }, { parent_delegation_id: 'dlg_another_123456' },
  { root_delegation_id: 'dlg_another_123456' }, { root_delegation_id: undefined },
])('inconsistent root receipt %o only allows lookup by original key', async extra => {
  const { user, edit, confirm, requests } = await prepare(async url => url === create
    ? Response.json({ ...receipt, ...extra }, { status: 202 }) : Response.json(lookupReceipt))
  edit('check root')
  await user.click(confirm)
  expect(screen.queryByRole('button', { name: '定位本次委派' })).toBeNull()
  await user.click(await screen.findByRole('button', { name: '核对派发结果' }))
  await screen.findByRole('button', { name: '定位本次委派' })
  expect(requests().map(([url]) => url)).toEqual([create, create + '/lookup'])
  expect(requests()[1]![1]?.headers).toEqual(requests()[0]![1]?.headers)
})

test('a known first turn is checked by original key until the same delegation returns a terminal', async () => {
  let attempt = 0
  const { user, edit, confirm, requests } = await prepare(async url => url === create
    ? Response.json({ ...receipt, state: 'uncertain' }, { status: 202 })
    : Response.json({ ...lookupReceipt, state: 'cancelled', ...(attempt++ === 0 ? { delegation_id: 'dlg_other_0123456789' } : {}) }))
  edit('recover')
  await user.click(confirm)
  await screen.findByText(/派发时状态.*待核对/)
  await user.click(screen.getByRole('button', { name: '核对派发结果' }))
  await screen.findByText(/派发结果待核对/)
  expect(screen.queryByText(/已取消/)).toBeNull()
  await user.click(screen.getByRole('button', { name: '核对派发结果' }))
  await screen.findByText(/核对时状态.*已取消/)
  expect(requests().map(([url]) => url)).toEqual([create, create + '/lookup', create + '/lookup'])
  for (const [, query] of requests().slice(1)) expect(query?.headers).toEqual(requests()[0]![1]?.headers)
  expect(screen.queryByText('核对派发结果')).toBeNull()
})

test('missing_lookup_stays_uncertain', async () => {
  const { user, edit, confirm, requests } = await prepare(async url => url === create
    ? Response.json({ error: 'internal_error' }, { status: 500 })
    : Response.json({ error: 'not_found' }, { status: 404 }))
  edit('check')
  await user.click(confirm)
  for (let count = 1; count <= 2; count++) {
    await user.click(await screen.findByRole('button', { name: '核对派发结果' }))
    await screen.findByText(/暂未查到.*待核对/)
    expect(screen.queryByRole('button', { name: '委派' })).toBeNull()
    expect(requests().filter(([url]) => url === create)).toHaveLength(1)
    expect(requests()).toHaveLength(count + 1)
    expect(requests()[count]![1]?.headers).toEqual(requests()[0]![1]?.headers)
  }
})

test('switch_parent_before_ack', async () => {
  let resolve!: (response: Response) => void
  const pending = new Promise<Response>(finish => { resolve = finish })
  const { user, edit, confirm, requests } = await prepare(async () => pending)
  edit('original')
  await user.click(confirm)
  const select = async (name: RegExp) => user.click(await screen.findByRole('button', { name }))
  await select(/other/)
  await screen.findByRole('button', { name: '委派' })
  await select(/root/)
  await screen.findByText('正在派发…')
  expect(screen.queryByRole('button', { name: '委派' })).toBeNull()
  await select(/other/)
  await act(async () => resolve(Response.json({ ...receipt, state: 'failed' })))
  expect(screen.queryByText(/派发时/)).toBeNull()
  await select(/root/)
  await screen.findByText(/派发时.*失败/)
  expect(requests()).toHaveLength(1)
  expect(JSON.parse(String(requests()[0]![1]?.body))).toMatchObject({ parent_session_id: 'root', task_text: 'original' })
})

test.each([{}, receipt])('key_conflict_never_adopts_other_delegation %o', async extra => {
  const { user, edit, confirm, requests } = await prepare(async url => url === create
    ? Response.json({ ...extra, error: 'idempotency_conflict' }, { status: 409 }) : Response.json(lookupReceipt))
  edit('new intent')
  await user.click(confirm)
  await screen.findByText(/幂等键冲突/)
  expect(screen.queryByRole('button', { name: '核对派发结果' })).toBeNull()
  expect(screen.queryByRole('button', { name: '定位本次委派' })).toBeNull()
  await user.click(screen.getByRole('button', { name: '委派' }))
  expect(screen.queryByRole('button', { name: '确认派发' })).toBeNull()
  expect(requests()).toHaveLength(1)
})

test.each([
  [200, receipt], [202, { ...receipt, state: 'failed' }],
  [202, { state: 'running' }], [202, { ...receipt, parent_session_id: 'other' }],
  [409, { error: 'target_handle_used' }], [409, { error: 'target_handle_redeeming' }],
  [500, { error: 'target_handle_expired' }],
  [409, { error: 'unexpected' }], [202, { ...receipt, delegation_id: '..' }],
] as const)('ambiguous create %s %o allows only lookup', async (status, body) => {
  const { user, edit, confirm, requests } = await prepare(async () => Response.json(body, { status }))
  edit('check')
  await user.click(confirm)
  await screen.findByRole('button', { name: '核对派发结果' })
  expect(screen.queryByRole('button', { name: '委派' })).toBeNull()
  expect(requests()).toHaveLength(1)
})

test.each([
  [409, 'target_handle_expired', /预览已过期/],
  [409, 'generation_mismatch', /环境.*连接代次.*重新核对/],
  [422, 'capability_unsupported', /不支持委派/],
  [429, 'limit_exceeded', /37 秒/],
] as const)('recheck target after %s %s', async (status, error, message) => {
  const { user, edit, confirm, requests } = await prepare(async () =>
    Response.json({ error }, { status, headers: { 'Retry-After': '37' } }))
  edit('check')
  await user.click(confirm)
  await screen.findByText(message)
  expect(screen.getByRole('button', { name: '委派' })).toBeTruthy()
  expect(screen.queryByRole('button', { name: '确认派发' })).toBeNull()
  expect(requests()).toHaveLength(1)
})

test('check expiry again when confirming without a timer tick', async () => {
  const { edit, confirm, requests } = await prepare(async () => Response.json(receipt, { status: 202 }))
  edit('check')
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 120_000)
  fireEvent.click(confirm)
  expect(requests()).toHaveLength(0)
  expect(screen.getByText(/预览已过期/)).toBeTruthy()
})
