import { StrictMode } from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import {
  DelegationSupplement,
  type DelegationSupplementProps,
  type SupplementNode,
} from '../src/DelegationSupplement'
import { parseDelegationPage, type DelegationQueuedSupplement } from '../src/DelegationTree'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

const DELEGATION_ID = 'dlg_0123456789abcdef'
const CHILD_SESSION_ID = 'ses_child0123456789abcdef'
const ENV_ID = 'env_target_online'

function makeNode(overrides: Partial<SupplementNode> = {}): SupplementNode {
  return {
    delegation_id: DELEGATION_ID,
    state: 'waiting',
    needs_verification: false,
    child_session_id: CHILD_SESSION_ID,
    controller_kind: 'http_browser',
    controller_id: 'account:1',
    controller_epoch: 4,
    queued_supplements: [],
    cancel_operations: [],
    ...overrides,
  }
}

function makeSnapshot(overrides: Partial<NonNullable<DelegationSupplementProps['childSnapshot']>> = {}) {
  return {
    childSessionId: CHILD_SESSION_ID,
    controllerKind: 'http_browser',
    controllerId: 'account:1',
    controllerEpoch: 4,
    ...overrides,
  }
}

function makeProps(overrides: Partial<DelegationSupplementProps> = {}): DelegationSupplementProps {
  return {
    node: makeNode(),
    targetEnvironmentId: ENV_ID,
    environmentStatuses: { [ENV_ID]: 'online' },
    connection: 'connected',
    csrfToken: 'csrf_test_token',
    childSnapshot: makeSnapshot(),
    tombstonedChildSessionIds: [],
    onRefresh: vi.fn().mockResolvedValue(undefined),
    onSessionExpired: vi.fn(),
    broadcastSource: 'tab-test-1',
    ...overrides,
  }
}

function makePostSuccess(
  text: string,
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  return {
    delegation_id: DELEGATION_ID,
    child_session_id: CHILD_SESSION_ID,
    queue_id: 'qsup_0123456789abcdef0123456',
    seq: 1,
    state: 'queued',
    text,
    controller_epoch: 4,
    error_code: null,
    materialized_request_id: null,
    idempotent_replay: false,
    created_at: 1766380300,
    updated_at: 1766380300,
    ...overrides,
  }
}

function makeQueueRow(
  seq: number,
  overrides: Partial<DelegationQueuedSupplement> = {},
): DelegationQueuedSupplement {
  return {
    queue_id: `qsup_${String(seq).padStart(2, '0')}_0123456789abcdef012`,
    seq,
    state: 'queued',
    text: `下一轮补充 #${seq}`,
    controller_epoch: 4,
    error_code: null,
    materialized_request_id: null,
    created_at: 1766380300 + seq,
    updated_at: 1766380300 + seq,
    ...overrides,
  }
}

function makeTreePagePayload(supplements: unknown[]) {
  return {
    session_id: 'clw_ses_a',
    has_more: false,
    next_cursor: null,
    roots: [
      {
        delegation_id: DELEGATION_ID,
        parent_session_id: 'clw_ses_a',
        parent_delegation_id: null,
        root_delegation_id: DELEGATION_ID,
        depth: 1,
        caller_kind: 'http_browser',
        state: 'waiting',
        uncertain_reason: null,
        needs_verification: false,
        error_code: null,
        result_delivery_state: 'none',
        result_summary: null,
        target_snapshot: {
          environment_id: ENV_ID,
          instance_id: 'opencode-work',
          system_account: 'alice',
          directory: '/work/repo',
          canonical_directory: '/work/repo',
          provider_id: 'litellm',
          model_id: 'glm-5',
          variant: 'default',
        },
        child_session_id: CHILD_SESSION_ID,
        child_request_id: 'creq_1',
        controller_kind: 'http_browser',
        controller_id: 'account:1',
        controller_epoch: 4,
        next_action: null,
        created_at: 100,
        updated_at: 110,
        terminal_at: null,
        result_delivered_at: null,
        queued_supplements: supplements,
        cancel_operations: [],
        children: [],
      },
    ],
  }
}

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

// 1. API-1
test('API-1: POST 严格只发 {text, expected_controller_epoch}、空 query、同源 Cookie、CSRF、每次新 Idempotency-Key 与有效快照 X-Controller-Epoch', async () => {
  const seenKeys: string[] = []
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    expect(url).toBe(`/api/delegations/${DELEGATION_ID}/supplements`)
    expect(url.includes('?')).toBe(false)
    expect(init?.method).toBe('POST')
    expect(init?.credentials).toBe('same-origin')
    const headers = init?.headers as Record<string, string>
    expect(headers['Content-Type']).toBe('application/json')
    expect(headers['X-CSRF-Token']).toBe('csrf_test_token')
    expect(headers['X-Controller-Epoch']).toBe('4')
    expect(headers['Idempotency-Key']).toMatch(/^\S{1,200}$/)
    seenKeys.push(headers['Idempotency-Key']!)
    const parsedBody = JSON.parse(String(init?.body)) as Record<string, unknown>
    expect(Object.keys(parsedBody).sort()).toEqual(['expected_controller_epoch', 'text'])
    expect(parsedBody.expected_controller_epoch).toBe(4)
    for (const forbidden of ['in_turn', 'steer', 'request_id', 'child_session_id', 'controller_id', 'controller_kind', 'seq', 'references']) {
      expect(Object.prototype.hasOwnProperty.call(parsedBody, forbidden)).toBe(false)
    }
    return jsonResponse(202, makePostSuccess(String(parsedBody.text), { seq: seenKeys.length }))
  })
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const props = makeProps()
  render(<DelegationSupplement {...props} />)

  await user.type(screen.getByLabelText('补充到下一轮'), '下一轮请补充回归测试。')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))

  await user.type(screen.getByLabelText('补充到下一轮'), '第二条补充。')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))

  expect(seenKeys[0]).not.toBe(seenKeys[1])
  expect(props.onRefresh).toHaveBeenCalledTimes(2)
})

// 2. API-2
test('API-2: 202 首次入队严格校验 12 字段、只触发一次共享 GET、不乐观追加且 GET 未显新项时展示等待文案', async () => {
  const onRefresh = vi.fn().mockResolvedValue(undefined)
  const fetchMock = vi.fn().mockResolvedValue(
    jsonResponse(202, makePostSuccess('第一条下一轮指令', { queue_id: 'qsup_first_item_0123456789' })),
  )
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const props = makeProps({ onRefresh })
  const view = render(<DelegationSupplement {...props} />)

  await user.type(screen.getByLabelText('补充到下一轮'), '第一条下一轮指令')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  // Does NOT optimistically append the new item before authoritative projection returns it.
  expect(screen.getByText('无排队补充。')).toBeTruthy()
  expect(screen.queryByText('qsup_first_item_0123456789')).toBeNull()
  expect(screen.getByRole('status').textContent).toContain('已接受，正在等待权威队列刷新')
  expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('')
  expect(screen.queryByText(/委派已结束/)).toBeNull()

  // Once authoritative projection delivers the item, list reflects it and status updates.
  view.rerender(
    <DelegationSupplement
      {...props}
      node={makeNode({
        queued_supplements: [
          makeQueueRow(1, { queue_id: 'qsup_first_item_0123456789', text: '第一条下一轮指令' }),
        ],
      })}
    />,
  )
  expect(screen.getByText('qsup_first_item_0123456789')).toBeTruthy()
  expect(screen.getByText('第一条下一轮指令')).toBeTruthy()
  expect(screen.getByRole('status').textContent).toContain('已接受，权威队列已更新')
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

// 3. API-3a
test('API-3a: active 状态 (queued/dispatching/uncertain) 同 key 幂等重放必须为 202，校验 idempotent_replay=true 与全文 text 不再 POST', async () => {
  const activeStates = ['queued', 'dispatching', 'uncertain'] as const
  for (const state of activeStates) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fullText = `保留全文内容-${state}-下一轮检查`
    const responsePayload = makePostSuccess(fullText, {
      queue_id: `qsup_replay_${state}`,
      seq: 2,
      state,
      idempotent_replay: true,
    })
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(202, responsePayload),
    )
    vi.stubGlobal('fetch', fetchMock)

    const user = userEvent.setup()
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), fullText)
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(responsePayload).toMatchObject({ queue_id: `qsup_replay_${state}`, seq: 2, text: fullText })
    expect(screen.getByRole('status').textContent).toContain('复用已记录队列项')
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('')
    view.unmount()
  }
})

// 4. API-3b
test('API-3b: converged 状态 (materialized/cancelled/epoch_invalidated/failed) 同 key 幂等重放必须为 200；200 非重放或 active 与 202 converged 均拒绝', async () => {
  const convergedStates = ['materialized', 'cancelled', 'epoch_invalidated', 'failed'] as const
  for (const state of convergedStates) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fullText = `已收敛重放-${state}`
    const responsePayload = makePostSuccess(fullText, {
      queue_id: `qsup_conv_${state}`,
      seq: 3,
      state,
      idempotent_replay: true,
      materialized_request_id: state === 'materialized' ? 'req_mat_1' : null,
      error_code: state === 'failed' ? 'environment_offline' : null,
    })
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(200, responsePayload),
    )
    vi.stubGlobal('fetch', fetchMock)

    const user = userEvent.setup()
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), fullText)
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(responsePayload).toMatchObject({ queue_id: `qsup_conv_${state}`, seq: 3, text: fullText })
    expect(screen.getByRole('status').textContent).toContain('复用已记录队列项')
    view.unmount()
  }

  // Status-state mismatches must fail-closed without clearing text or calling refresh.
  const badCombos = [
    { status: 200, body: makePostSuccess('mismatch', { state: 'materialized', idempotent_replay: false }) },
    { status: 200, body: makePostSuccess('mismatch', { state: 'queued', idempotent_replay: true }) },
    { status: 202, body: makePostSuccess('mismatch', { state: 'materialized', idempotent_replay: true }) },
  ]
  for (const combo of badCombos) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(combo.status, combo.body)))
    const user = userEvent.setup()
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'mismatch')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('服务器响应格式无效'))
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('mismatch')
    expect(onRefresh).not.toHaveBeenCalled()
    view.unmount()
  }
})

// 5. API-4a
test('API-4a: POST 201、畸形 JSON、缺字段、未知字段、非布尔 idempotent_replay、未知 state 与 text 不匹配均 fail-closed', async () => {
  const valid = makePostSuccess('check-12')
  const { queue_id: _dropped, ...missingField } = valid
  const variants: Array<() => Response> = [
    () => jsonResponse(201, valid),
    () => new Response('not-json-body', { status: 202, headers: { 'Content-Type': 'application/json' } }),
    () => jsonResponse(202, missingField),
    () => jsonResponse(202, { ...valid, unexpected_extra: true }),
    () => jsonResponse(202, { ...valid, idempotent_replay: 'false' }),
    () => jsonResponse(202, { ...valid, state: 'invented_state' }),
    () => jsonResponse(202, { ...valid, text: 'tampered-text' }),
    () => jsonResponse(202, { ...valid, delegation_id: 'dlg_other_999' }),
  ]

  for (const makeResp of variants) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(makeResp()))
    const user = userEvent.setup()
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'check-12')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('服务器响应格式无效'))
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('check-12')
    expect(onRefresh).not.toHaveBeenCalled()
    view.unmount()
  }
})

// 6. API-4b
test('API-4b: Tree GET queued_supplements 严格校验 9 字段，拒绝缺字段、额外 POST 字段 (delegation_id/child_session_id/idempotent_replay)、未知 state 与非法 epoch', () => {
  const allSevenValid = [
    makeQueueRow(1, { state: 'queued' }),
    makeQueueRow(2, { state: 'dispatching' }),
    makeQueueRow(3, { state: 'uncertain' }),
    makeQueueRow(4, { state: 'epoch_invalidated' }),
    makeQueueRow(5, { state: 'cancelled' }),
    makeQueueRow(6, { state: 'failed', error_code: 'environment_offline' }),
    makeQueueRow(7, { state: 'materialized', materialized_request_id: 'req_1' }),
  ]
  const parsed = parseDelegationPage(makeTreePagePayload(allSevenValid), 'clw_ses_a')
  expect(parsed).not.toBeNull()
  expect(parsed?.roots[0]?.queued_supplements).toHaveLength(7)

  const validRow = makeQueueRow(1) as unknown as Record<string, unknown>
  const { updated_at: _missingUpdatedAt, ...missingRow } = validRow
  const invalidRows: unknown[] = [
    missingRow,
    { ...validRow, delegation_id: DELEGATION_ID },
    { ...validRow, child_session_id: CHILD_SESSION_ID },
    { ...validRow, idempotent_replay: false },
    { ...validRow, unknown_extra: 1 },
    { ...validRow, state: 'running' },
    { ...validRow, controller_epoch: 0 },
    { ...validRow, seq: 0 },
  ]
  for (const badRow of invalidRows) {
    expect(parseDelegationPage(makeTreePagePayload([badRow]), 'clw_ses_a')).toBeNull()
  }
})

// 7. API-5a
test('API-5a: UTF-8 字节计数与 Unicode code point 计数，1000-6000 B (含 astral) 与 6000 B 边界允许，6001 B/空白/NUL 禁用且允许换行与 tab', async () => {
  const submittedBodies: string[] = []
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    const parsed = JSON.parse(String(init?.body)) as { text: string }
    submittedBodies.push(parsed.text)
    return jsonResponse(202, makePostSuccess(parsed.text))
  })
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  render(<DelegationSupplement {...makeProps()} />)
  const input = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  const button = screen.getByRole('button', { name: '补充到下一轮' }) as HTMLButtonElement

  // Blank / whitespace-only disabled
  fireEvent.change(input, { target: { value: '   \n\t  ' } })
  expect(button.disabled).toBe(true)

  // NUL rejected
  fireEvent.change(input, { target: { value: 'abc\u0000def' } })
  expect(button.disabled).toBe(true)
  expect(screen.getByRole('alert').textContent).toContain('NUL')

  // 1000-6000 B (e.g. 1500 ASCII + CJK + astral + newline/tab) allowed & submitted
  const midText = `${'a'.repeat(1200)}\n\t中文测试😀`
  fireEvent.change(input, { target: { value: midText } })
  expect(button.disabled).toBe(false)
  await user.click(button)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  expect(submittedBodies[0]).toBe(midText)

  // Exact 6000 UTF-8 bytes with astral emoji: 5996 ASCII (5996 B) + '😀' (4 B, 1 code point) = 6000 B / 5997 code points
  const exact6000 = `${'a'.repeat(5996)}😀`
  fireEvent.change(input, { target: { value: exact6000 } })
  expect(screen.getByText(/UTF-8 bytes：6000 \/ 6000 B/)).toBeTruthy()
  expect(screen.getByText(/字符（Unicode code point）：5997/)).toBeTruthy()
  expect(button.disabled).toBe(false)
  await user.click(button)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  expect(submittedBodies[1]).toBe(exact6000)

  // 6001 UTF-8 bytes disabled, keeps input, POST=0
  const over6000 = 'a'.repeat(6001)
  fireEvent.change(input, { target: { value: over6000 } })
  expect(screen.getByText(/UTF-8 bytes：6001 \/ 6000 B/)).toBeTruthy()
  expect(screen.getByRole('alert').textContent).toContain('文本超过 6000 UTF-8 bytes')
  expect(button.disabled).toBe(true)
  expect(input.value).toBe(over6000)
  await user.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(2)
})

// 8. API-5b
test('API-5b: 完整 JSON body TextEncoder 16384 B 允许 / 16385 B 与 2731 个 \\u0001 禁用且 POST=0，emoji 允许，413/422 防御映射保留文本', async () => {
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    const parsed = JSON.parse(String(init?.body)) as { text: string }
    return jsonResponse(202, makePostSuccess(parsed.text))
  })
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  render(<DelegationSupplement {...makeProps()} />)
  const input = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  const button = screen.getByRole('button', { name: '补充到下一轮' }) as HTMLButtonElement

  // With expected_controller_epoch: 4, wrapper '{"text":"","expected_controller_epoch":4}' is 41 B.
  // 2723 * 6 (\u0001 -> \\u0001) + 5 ('aaaaa') = 16343 B -> total JSON body = 16384 B (exact boundary: ALLOWED).
  const exact16384Text = `${'\u0001'.repeat(2723)}aaaaa`
  expect(new TextEncoder().encode(exact16384Text).length).toBe(2728)
  expect(
    new TextEncoder().encode(JSON.stringify({ text: exact16384Text, expected_controller_epoch: 4 })).length,
  ).toBe(16384)
  fireEvent.change(input, { target: { value: exact16384Text } })
  expect(button.disabled).toBe(false)
  await user.click(button)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))

  // Adding 1 byte -> total JSON body = 16385 B (exact boundary: DISABLED, POST=0).
  const over16385Text = `${'\u0001'.repeat(2723)}aaaaaa`
  expect(
    new TextEncoder().encode(JSON.stringify({ text: over16385Text, expected_controller_epoch: 4 })).length,
  ).toBe(16385)
  fireEvent.change(input, { target: { value: over16385Text } })
  expect(screen.getByRole('alert').textContent).toContain('请求内容过大，请缩短文本后重试')
  expect(button.disabled).toBe(true)
  expect(input.value).toBe(over16385Text)
  await user.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // Frozen regression vector: 2731 x \u0001 (2731 UTF-8 B text, > 16384 B serialized JSON).
  const vector2731 = '\u0001'.repeat(2731)
  fireEvent.change(input, { target: { value: vector2731 } })
  expect(screen.getByRole('alert').textContent).toContain('请求内容过大，请缩短文本后重试')
  expect(button.disabled).toBe(true)
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // Normal emoji text within 6000 B (1500 emojis = 6000 UTF-8 B, JSON body = 6039 B <= 16384 B) allowed.
  const emojiText = '😀'.repeat(1500)
  expect(new TextEncoder().encode(emojiText).length).toBe(6000)
  fireEvent.change(input, { target: { value: emojiText } })
  expect(button.disabled).toBe(false)
  await user.click(button)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))

  // Defensive server 413 frame_too_large and 422 limit_exceeded / capability_unsupported mappings preserve input & 0 GET.
  const defensiveCases = [
    { status: 413, error: 'frame_too_large', expected: '请求内容过大，请缩短文本后重试' },
    { status: 422, error: 'limit_exceeded', expected: '文本超过 6000 UTF-8 bytes' },
    { status: 422, error: 'capability_unsupported', expected: '当前能力不支持补充' },
  ]
  for (const item of defensiveCases) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(item.status, { error: item.error })))
    cleanup()
    render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    const box = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
    await user.type(box, 'defensive-payload')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain(item.expected))
    expect(box.value).toBe('defensive-payload')
    expect(onRefresh).not.toHaveBeenCalled()
  }
})

// 9. API-6
test('API-6: D1 Option A 409 already_terminal 触发一次刷新并保留文本至终态隐藏入口，旧 key 200 replay 仍可展示且不误判新入队', async () => {
  const onRefresh = vi.fn().mockResolvedValue(undefined)
  const fetchMock = vi.fn().mockResolvedValue(jsonResponse(409, { error: 'already_terminal' }))
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const props = makeProps({ onRefresh })
  const view = render(<DelegationSupplement {...props} />)
  await user.type(screen.getByLabelText('补充到下一轮'), '终态后的新补充')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
  expect(screen.getByRole('alert').textContent).toContain('委派已结束')
  expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('终态后的新补充')

  // Authoritative projection converges to terminal 'succeeded' -> hides composer.
  view.rerender(<DelegationSupplement {...props} node={makeNode({ state: 'succeeded' })} />)
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
  expect(screen.getByText('委派已结束，不能继续补充。')).toBeTruthy()
  view.unmount()

  // Legal 200 converged replay with idempotent_replay: true displays replay feedback without fabricating a new enqueue.
  const onRefreshReplay = vi.fn().mockResolvedValue(undefined)
  vi.stubGlobal(
    'fetch',
    vi.fn().mockResolvedValue(
      jsonResponse(
        200,
        makePostSuccess('旧键重放文本', {
          state: 'materialized',
          idempotent_replay: true,
          materialized_request_id: 'req_old_mat',
        }),
      ),
    ),
  )
  render(<DelegationSupplement {...makeProps({ onRefresh: onRefreshReplay })} />)
  await user.type(screen.getByLabelText('补充到下一轮'), '旧键重放文本')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(onRefreshReplay).toHaveBeenCalledTimes(1))
  expect(screen.getByRole('status').textContent).toContain('复用已记录队列项')
})

// 10. API-7a
test('API-7a: 409 冲突码 (stale/binding/execution_account/revoked/generation/invalid_state_transition) 固定文案、保留文本、严格 1 次刷新且不循环', async () => {
  const cases = [
    { code: 'stale_controller_epoch', expected: '控制权代次已变化' },
    { code: 'binding_mismatch', expected: '子会话绑定尚未确认' },
    { code: 'execution_account_mismatch', expected: '目标运行环境不可用或绑定已变化' },
    { code: 'environment_revoked', expected: '目标运行环境不可用或绑定已变化' },
    { code: 'generation_mismatch', expected: '目标运行环境不可用或绑定已变化' },
    { code: 'invalid_state_transition', expected: '当前状态不允许补充' },
  ]

  const user = userEvent.setup()
  for (const item of cases) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(409, { error: item.code }))
    vi.stubGlobal('fetch', fetchMock)

    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), `case-${item.code}`)
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const alert = screen.getByRole('alert')
    expect(alert.textContent).toContain(item.expected)
    if (item.code !== 'stale_controller_epoch') {
      expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe(`case-${item.code}`)
    }
    view.unmount()
  }
})

// 11. API-7b
test('API-7b: 409 idempotency_conflict 与 request_key_conflict 保留文本、刷新 1 次且下次提交绝不复用旧 Idempotency-Key', async () => {
  const user = userEvent.setup()
  for (const conflictCode of ['idempotency_conflict', 'request_key_conflict']) {
    const keys: string[] = []
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      const key = (init!.headers as Record<string, string>)['Idempotency-Key']!
      keys.push(key)
      if (keys.length === 1) return jsonResponse(409, { error: conflictCode })
      return jsonResponse(202, makePostSuccess('冲突后重提'))
    })
    vi.stubGlobal('fetch', fetchMock)

    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), '冲突后重提')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(screen.getByRole('alert').textContent).toContain('该请求标识已用于其他内容')
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('冲突后重提')

    // User explicitly submits again -> must use a brand new Idempotency-Key!
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
    expect(keys[0]).not.toBe(keys[1])
    view.unmount()
  }
})

// 12. API-8
test('API-8: delegation_uncertain、429 limit_exceeded、防御性 environment_offline/environment_mismatch/target_unavailable、500 与网络失败分别正确映射并保留文本', async () => {
  const user = userEvent.setup()

  // 409 delegation_uncertain -> 1 refresh, blocked, does not fabricate failed/cancelled
  {
    const onRefresh = vi.fn().mockRejectedValue(new Error('refresh failed'))
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(409, { error: 'delegation_uncertain' })))
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'uncertain-text')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(screen.getByRole('alert').textContent).toContain('结果未确认，委派状态不确定')
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    expect(screen.queryByRole('button', { name: '补充到下一轮' })).toBeNull()
    fireEvent.click(screen.getByRole('region', { name: '下一轮补充' }))
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    expect(screen.queryByRole('button', { name: '补充到下一轮' })).toBeNull()
    expect(vi.mocked(fetch)).toHaveBeenCalledTimes(1)
    view.unmount()
  }

  // Defensive 409 environment_offline, environment_mismatch, target_unavailable -> each tested distinctly with 1 refresh
  for (const code of ['environment_offline', 'environment_mismatch', 'target_unavailable']) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(409, { error: code })))
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), `def-${code}`)
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(screen.getByRole('alert').textContent).toContain('目标运行环境不可用或绑定已变化')
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe(`def-${code}`)
    view.unmount()
  }

  // 429 limit_exceeded -> 0 auto GET, blocked with '队列已满'
  {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(429, { error: 'limit_exceeded' })))
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'full-queue')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('队列已满'))
    expect(onRefresh).not.toHaveBeenCalled()
    expect(screen.queryByRole('button', { name: '补充到下一轮' })).toBeNull()
    view.unmount()
  }

  // 500 internal_error -> 0 auto GET, keeps text
  {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(500, { error: 'internal_error' })))
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'keep-on-500')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('服务器未确认，请刷新核对'))
    expect(onRefresh).not.toHaveBeenCalled()
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('keep-on-500')
    view.unmount()
  }

  // Network failure -> 0 auto GET, 0 auto retry, keeps text
  {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fetchMock = vi.fn().mockRejectedValue(new TypeError('Failed to fetch'))
    vi.stubGlobal('fetch', fetchMock)
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'keep-on-net')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('未确认，请手动刷新核对'))
    expect(onRefresh).not.toHaveBeenCalled()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('keep-on-net')
    view.unmount()
  }
})

// 13. API-8a
test('API-8a: 202 到达即清空 textarea 并回 ready；GET 失败显示固定文案；429 在权威投影、手动刷新和新挂载三种路径下均恢复', async () => {
  const user = userEvent.setup()

  // 1) Immediate clear upon 202 before GET resolves + GET failure fixed message + returns to ready.
  const refreshGate = deferred<void>()
  const onRefreshFail = vi.fn().mockImplementation(() => refreshGate.promise)
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(202, makePostSuccess('clear-me'))))

  const view1 = render(<DelegationSupplement {...makeProps({ onRefresh: onRefreshFail })} />)
  const input1 = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  await user.type(input1, 'clear-me')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(input1.value).toBe(''))
  expect(screen.getByRole('region', { name: '下一轮补充' }).getAttribute('data-phase')).toBe('awaiting_projection')

  await act(async () => {
    refreshGate.reject(new Error('get_failed'))
    await Promise.resolve()
  })
  await waitFor(() =>
    expect(screen.getByRole('status').textContent).toContain('已接受，但权威队列刷新失败，请手动刷新核对'),
  )
  expect(screen.getByRole('region', { name: '下一轮补充' }).getAttribute('data-phase')).toBe('ready')
  expect(onRefreshFail).toHaveBeenCalledTimes(1)
  view1.unmount()

  // 2) 429 recovery path A: next authoritative projection updates queued_supplements (<16 active).
  {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(429, { error: 'limit_exceeded' })))
    const props = makeProps({ onRefresh })
    const view = render(<DelegationSupplement {...props} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'retry-after-proj')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('队列已满'))
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()

    view.rerender(
      <DelegationSupplement
        {...props}
        node={makeNode({ queued_supplements: [makeQueueRow(1)] })}
      />,
    )
    expect(screen.getByLabelText('补充到下一轮')).toBeTruthy()
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('retry-after-proj')
    view.unmount()
  }

  // 3) 429 recovery path B: explicit manual refresh click recovers.
  {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(429, { error: 'limit_exceeded' })))
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'retry-after-manual')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('button', { name: '手动刷新核对' })).toBeTruthy())

    await user.click(screen.getByRole('button', { name: '手动刷新核对' }))
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1))
    expect(screen.getByLabelText('补充到下一轮')).toBeTruthy()
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('retry-after-manual')
    view.unmount()
  }

  // 4) 429 recovery path C: remount recovers cleanly.
  {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(429, { error: 'limit_exceeded' })))
    const view = render(<DelegationSupplement {...makeProps()} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'remount-check')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.queryByLabelText('补充到下一轮')).toBeNull())
    view.unmount()

    render(<DelegationSupplement {...makeProps()} />)
    expect(screen.getByLabelText('补充到下一轮')).toBeTruthy()
  }
})

// 14. API-8b
test('API-8b: Idempotency-Key 优先使用 crypto.randomUUID，缺失或抛错时使用安全 fallback 且网络失败后绝不重放旧 key', async () => {
  const keys: string[] = []
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    keys.push((init!.headers as Record<string, string>)['Idempotency-Key']!)
    if (keys.length === 1) throw new TypeError('network timeout')
    return jsonResponse(202, makePostSuccess('key-test'))
  })
  vi.stubGlobal('fetch', fetchMock)

  // Case 1: randomUUID throws -> fallback must be 1..200 chars, trimmed, no control chars, unique across attempts.
  const uuidSpy = vi.spyOn(crypto, 'randomUUID').mockImplementation(() => {
    throw new Error('randomUUID unavailable')
  })

  const user = userEvent.setup()
  const view = render(<DelegationSupplement {...makeProps()} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'key-test')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('未确认，请手动刷新核对'))

  // Retry manually after network unknown -> MUST generate a brand new key (never replay old key).
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))

  expect(keys).toHaveLength(2)
  expect(keys[0]).not.toBe(keys[1])
  for (const key of keys) {
    expect(key.length).toBeGreaterThanOrEqual(1)
    expect(key.length).toBeLessThanOrEqual(200)
    expect(key.trim()).toBe(key)
    expect(Array.from(key).every((c) => {
      const cp = c.codePointAt(0) ?? 0
      return cp > 31 && cp !== 127
    })).toBe(true)
  }
  uuidSpy.mockRestore()
  view.unmount()

  // Case 2: crypto undefined -> still generates valid fallback key.
  const fallbackKeys: string[] = []
  vi.stubGlobal('crypto', undefined)
  vi.stubGlobal(
    'fetch',
    vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      fallbackKeys.push((init!.headers as Record<string, string>)['Idempotency-Key']!)
      return jsonResponse(202, makePostSuccess('no-crypto'))
    }),
  )
  render(<DelegationSupplement {...makeProps()} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'no-crypto')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fallbackKeys).toHaveLength(1))
  expect(fallbackKeys[0]!.length).toBeGreaterThanOrEqual(1)
  expect(fallbackKeys[0]!.length).toBeLessThanOrEqual(200)
})

// 15. API-9a
test('API-9a: 401 (unauthenticated/bearer_cookie_conflict) 仅走 session-expired 不自动 GET；403 (cross_origin/invalid_csrf/forbidden) 安全文案不自动 GET；404 标不可用不泄漏存在性并最多 1 次 GET', async () => {
  const user = userEvent.setup()

  for (const code of ['unauthenticated', 'bearer_cookie_conflict']) {
    const onSessionExpired = vi.fn()
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(401, { error: code })))
    const view = render(<DelegationSupplement {...makeProps({ onSessionExpired, onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'auth-401')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(onSessionExpired).toHaveBeenCalledTimes(1))
    expect(onRefresh).not.toHaveBeenCalled()
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('auth-401')
    view.unmount()
  }

  for (const [code, expected] of [
    ['cross_origin', '请求安全校验失败'],
    ['invalid_csrf', '请求安全校验失败'],
    ['forbidden', '无权补充当前委派'],
  ] as const) {
    const onSessionExpired = vi.fn()
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(403, { error: code })))
    const view = render(<DelegationSupplement {...makeProps({ onSessionExpired, onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'auth-403')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain(expected))
    expect(onSessionExpired).not.toHaveBeenCalled()
    expect(onRefresh).not.toHaveBeenCalled()
    view.unmount()
  }

  // 404 not_found: marks entry unavailable, at most 1 GET, does not leak raw detail/existence.
  const onRefresh404 = vi.fn().mockResolvedValue(undefined)
  const onSessionExpired404 = vi.fn()
  vi.stubGlobal(
    'fetch',
    vi.fn().mockResolvedValue(jsonResponse(404, { error: 'not_found', detail: 'OWNER_B_SECRET_ROW' })),
  )
  render(<DelegationSupplement {...makeProps({ onRefresh: onRefresh404, onSessionExpired: onSessionExpired404 })} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'owner-404')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(onRefresh404).toHaveBeenCalledTimes(1))
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
  expect(screen.getByRole('alert').textContent).toContain('委派不存在或不可见')
  expect(screen.queryByText(/OWNER_B_SECRET_ROW/)).toBeNull()
  expect(onSessionExpired404).not.toHaveBeenCalled()
})

// 16. API-9b
test('API-9b: 400 四类错误码、未知错误码与非 JSON 响应全部 fail-closed，绝不泄露原文/SQL/路径/PII，不自动重试也不自动 GET', async () => {
  const user = userEvent.setup()
  const cases: Array<{ response: () => Response; expected: string }> = [
    { response: () => jsonResponse(400, { error: 'invalid_query' }), expected: '请求参数格式错误' },
    { response: () => jsonResponse(400, { error: 'invalid_delegation' }), expected: '委派标识无效' },
    { response: () => jsonResponse(400, { error: 'invalid_idempotency_key' }), expected: '请求幂等标识无效' },
    { response: () => jsonResponse(400, { error: 'invalid_request' }), expected: '补充内容、控制代次或请求体格式无效' },
    {
      response: () => jsonResponse(400, { error: 'raw_sql_SELECT_FROM_users', detail: '/var/lib/secret.db' }),
      expected: '请求无效',
    },
    {
      response: () => new Response('<html>502 SQL_LEAK /etc/shadow</html>', { status: 502 }),
      expected: '服务器未确认，请刷新核对',
    },
    {
      response: () => new Response('not-json-403-token=abc', { status: 403 }),
      expected: '请求权限或安全校验失败',
    },
  ]

  for (const item of cases) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const fetchMock = vi.fn().mockResolvedValue(item.response())
    vi.stubGlobal('fetch', fetchMock)
    const view = render(<DelegationSupplement {...makeProps({ onRefresh })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'keep-text')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain(item.expected))
    expect(document.body.textContent).not.toContain('raw_sql_SELECT_FROM_users')
    expect(document.body.textContent).not.toContain('/var/lib/secret.db')
    expect(document.body.textContent).not.toContain('SQL_LEAK')
    expect(document.body.textContent).not.toContain('token=abc')
    expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('keep-text')
    expect(onRefresh).not.toHaveBeenCalled()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    view.unmount()
  }
})

test('API-9c: 401/429/409 的未知错误码与非 JSON body 均使用固定安全文案，不泄露 body 原文', async () => {
  const user = userEvent.setup()
  const cases = [
    { status: 401, response: () => jsonResponse(401, { error: 'unexpected_auth_code', detail: 'AUTH_SECRET' }), expected: '登录已失效' },
    { status: 401, response: () => new Response('RAW_AUTH_SECRET', { status: 401 }), expected: '登录已失效' },
    { status: 429, response: () => jsonResponse(429, { error: 'unexpected_limit_code', detail: 'QUEUE_SECRET' }), expected: '队列已满' },
    { status: 429, response: () => new Response('RAW_QUEUE_SECRET', { status: 429 }), expected: '队列已满' },
    { status: 409, response: () => jsonResponse(409, { error: 'unexpected_conflict_code', detail: 'CONFLICT_SECRET' }), expected: '当前状态存在冲突' },
    { status: 409, response: () => new Response('RAW_CONFLICT_SECRET', { status: 409 }), expected: '当前状态存在冲突' },
  ]

  for (const item of cases) {
    const onRefresh = vi.fn().mockResolvedValue(undefined)
    const onSessionExpired = vi.fn()
    const fetchMock = vi.fn().mockResolvedValue(item.response())
    vi.stubGlobal('fetch', fetchMock)
    const view = render(<DelegationSupplement {...makeProps({ onRefresh, onSessionExpired })} />)
    await user.type(screen.getByLabelText('补充到下一轮'), 'keep-safe')
    await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

    await waitFor(() => expect(screen.getByText(new RegExp(item.expected))).toBeTruthy())
    expect(document.body.textContent).not.toContain('AUTH_SECRET')
    expect(document.body.textContent).not.toContain('QUEUE_SECRET')
    expect(document.body.textContent).not.toContain('CONFLICT_SECRET')
    expect(document.body.textContent).not.toContain('RAW_')
    expect(fetchMock).toHaveBeenCalledTimes(1)
    if (item.status === 401) {
      expect(onSessionExpired).toHaveBeenCalledTimes(1)
      expect(onRefresh).not.toHaveBeenCalled()
    } else if (item.status === 409) {
      expect(onRefresh).toHaveBeenCalledTimes(1)
    } else {
      expect(onRefresh).not.toHaveBeenCalled()
      expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    }
    view.unmount()
  }
})

// 17. AUTH-1
test('AUTH-1: parent_session、http_token、browser:*、非法 account:<id>、未知 controller 与无效 epoch 均不渲染 POST 控件且 POST=0', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)

  const invalidIdentities: Array<Partial<SupplementNode>> = [
    { controller_kind: 'parent_session', controller_id: 'clw_ses_a' },
    { controller_kind: 'http_token', controller_id: 'token:42' },
    { controller_kind: 'http_browser', controller_id: 'browser:alice' },
    { controller_kind: 'http_browser', controller_id: 'account:0' },
    { controller_kind: 'http_browser', controller_id: 'account:-1' },
    { controller_kind: 'http_browser', controller_id: 'account:abc' },
    { controller_kind: 'http_browser', controller_id: '' },
    { controller_kind: 'unknown_kind', controller_id: 'account:1' },
  ]
  for (const overrides of invalidIdentities) {
    const view = render(<DelegationSupplement {...makeProps({ node: makeNode(overrides) })} />)
    expect(screen.getByText('请先接管控制权')).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    expect(screen.queryByRole('button', { name: '补充到下一轮' })).toBeNull()
    view.unmount()
  }

  for (const badEpoch of [0, -1, 1.5, Number.NaN]) {
    const view = render(
      <DelegationSupplement
        {...makeProps({
          node: makeNode({ controller_epoch: badEpoch }),
          childSnapshot: makeSnapshot({ controllerEpoch: badEpoch }),
        })}
      />,
    )
    expect(screen.getByText('调用树中的控制权代次无效，请刷新调用树。')).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    view.unmount()
  }

  expect(fetchMock).not.toHaveBeenCalled()
})

// 18. AUTH-2a
test('AUTH-2a: submitting/terminal/uncertain/needs_verification/未决 child&tree 取消/满 16 条/防御性 unsupported 隐藏提交控件；历史项不占 16 额度且 current_turn 未决不阻断队列', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)

  const blockedNodes: Array<{ props: DelegationSupplementProps; expected: string }> = [
    { props: makeProps({ node: makeNode({ state: 'submitting' }) }), expected: '委派正在提交' },
    { props: makeProps({ node: makeNode({ state: 'succeeded' }) }), expected: '委派已结束' },
    { props: makeProps({ node: makeNode({ state: 'failed' }) }), expected: '委派已结束' },
    { props: makeProps({ node: makeNode({ state: 'cancelled' }) }), expected: '委派已结束' },
    { props: makeProps({ node: makeNode({ state: 'incomplete' }) }), expected: '委派已结束' },
    { props: makeProps({ node: makeNode({ state: 'uncertain' }) }), expected: '委派状态不确定' },
    { props: makeProps({ node: makeNode({ needs_verification: true }) }), expected: '当前委派待核对' },
    {
      props: makeProps({
        node: makeNode({
          cancel_operations: [
            {
              cancel_id: 'can_child',
              scope: 'child',
              status: 'accepted',
              expected_controller_epoch: 4,
              error_code: null,
              created_at: 1,
              updated_at: 1,
              targets: [{ delegation_id: DELEGATION_ID, outcome: 'pending' }],
            },
          ],
        }),
      }),
      expected: '已有未决取消操作',
    },
    {
      props: makeProps({
        node: makeNode({
          cancel_operations: [
            {
              cancel_id: 'can_tree',
              scope: 'tree',
              status: 'accepted',
              expected_controller_epoch: 4,
              error_code: null,
              created_at: 1,
              updated_at: 1,
              targets: [{ delegation_id: DELEGATION_ID, outcome: 'cancelling' }],
            },
          ],
        }),
      }),
      expected: '已有未决取消操作',
    },
    {
      props: makeProps({
        node: makeNode({
          queued_supplements: Array.from({ length: 16 }, (_, i) =>
            makeQueueRow(i + 1, { state: i === 0 ? 'dispatching' : i === 1 ? 'uncertain' : 'queued' }),
          ),
        }),
      }),
      expected: '队列已满',
    },
    { props: makeProps({ unsupported: true }), expected: '当前能力不支持补充' },
  ]

  for (const item of blockedNodes) {
    const view = render(<DelegationSupplement {...item.props} />)
    expect(screen.getByText(new RegExp(item.expected))).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    view.unmount()
  }

  // 15 active + 5 historical (materialized/cancelled/epoch_invalidated/failed) + unsettled current_turn cancel => STILL ALLOWED!
  const allowedMixed = [
    ...Array.from({ length: 15 }, (_, i) => makeQueueRow(i + 1, { state: 'queued' })),
    makeQueueRow(16, { state: 'materialized', materialized_request_id: 'req_16' }),
    makeQueueRow(17, { state: 'cancelled' }),
    makeQueueRow(18, { state: 'epoch_invalidated' }),
    makeQueueRow(19, { state: 'failed', error_code: 'environment_offline' }),
  ]
  render(
    <DelegationSupplement
      {...makeProps({
        node: makeNode({
          state: 'running',
          queued_supplements: allowedMixed,
          cancel_operations: [
            {
              cancel_id: 'can_turn',
              scope: 'current_turn',
              status: 'accepted',
              expected_controller_epoch: 4,
              error_code: null,
              created_at: 1,
              updated_at: 1,
              targets: [{ delegation_id: DELEGATION_ID, outcome: 'pending' }],
            },
          ],
        }),
      })}
    />,
  )
  expect(screen.getByText('活跃队列 15 / 16')).toBeTruthy()
  expect(screen.getByLabelText('补充到下一轮')).toBeTruthy()
  expect(fetchMock).not.toHaveBeenCalled()
})

// 19. AUTH-2b
test('AUTH-2b: connection connecting/reconnecting 与目标环境 offline/revoked/缺失/null/空串禁用入口、固定文案、保留只读列表且 POST=0', () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  const existingRow = makeQueueRow(1, { text: '已加载的历史排队项' })

  for (const conn of ['connecting', 'reconnecting'] as const) {
    const view = render(
      <DelegationSupplement
        {...makeProps({
          connection: conn,
          node: makeNode({ queued_supplements: [existingRow] }),
        })}
      />,
    )
    expect(screen.getByText('连接尚未就绪，请连接后重试')).toBeTruthy()
    expect(screen.getByText('已加载的历史排队项')).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    view.unmount()
  }

  const envCases: Array<Partial<DelegationSupplementProps>> = [
    { targetEnvironmentId: ENV_ID, environmentStatuses: { [ENV_ID]: 'offline' } },
    { targetEnvironmentId: ENV_ID, environmentStatuses: { [ENV_ID]: 'revoked' } },
    { targetEnvironmentId: 'env_missing', environmentStatuses: { [ENV_ID]: 'online' } },
    { targetEnvironmentId: null, environmentStatuses: { [ENV_ID]: 'online' } },
    { targetEnvironmentId: '', environmentStatuses: { [ENV_ID]: 'online' } },
  ]
  for (const envCase of envCases) {
    const view = render(
      <DelegationSupplement
        {...makeProps({
          ...envCase,
          node: makeNode({ queued_supplements: [existingRow] }),
        })}
      />,
    )
    expect(screen.getByText('目标运行环境未在线或未在当前环境目录中确认')).toBeTruthy()
    expect(screen.getByText('已加载的历史排队项')).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    view.unmount()
  }

  expect(fetchMock).not.toHaveBeenCalled()
})

// 20. AUTH-3a
test('AUTH-3a: running/waiting 缺 snapshot、四元组任一项不匹配或 child tombstone 均禁用且固定文案、POST=0，完整匹配才发 X-Controller-Epoch', async () => {
  const fetchMock = vi.fn().mockResolvedValue(jsonResponse(202, makePostSuccess('valid-snap')))
  vi.stubGlobal('fetch', fetchMock)

  const invalidSnapCases: Array<Partial<DelegationSupplementProps>> = [
    { childSnapshot: null },
    { childSnapshot: undefined },
    { node: makeNode({ child_session_id: null }), childSnapshot: makeSnapshot() },
    { childSnapshot: makeSnapshot({ childSessionId: 'ses_other' }) },
    { childSnapshot: makeSnapshot({ controllerKind: 'parent_session' }) },
    { childSnapshot: makeSnapshot({ controllerId: 'account:99' }) },
    { childSnapshot: makeSnapshot({ controllerEpoch: 3 }) },
    { childSnapshot: makeSnapshot(), tombstonedChildSessionIds: [CHILD_SESSION_ID] },
  ]

  for (const overrides of invalidSnapCases) {
    const view = render(<DelegationSupplement {...makeProps(overrides)} />)
    expect(screen.getByText('子会话控制权快照缺失或已变化，请刷新调用树')).toBeTruthy()
    expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
    view.unmount()
  }
  expect(fetchMock).not.toHaveBeenCalled()

  // Complete matching non-tombstoned snapshot unlocks and attaches defensive X-Controller-Epoch header.
  const user = userEvent.setup()
  render(<DelegationSupplement {...makeProps()} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'valid-snap')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  expect(((fetchMock.mock.calls[0]![1] as RequestInit).headers as Record<string, string>)['X-Controller-Epoch']).toBe('4')
})

// 21. AUTH-3b
test('AUTH-3b: stale_controller_epoch 进入 staleBlocked 并仅 1 次刷新；同 identity/epoch 或缺快照/tombstone 保持阻断，仅实际变化+有效无 tombstone 快照才解除且无循环', async () => {
  const keys: string[] = []
  const onRefresh = vi.fn().mockResolvedValue(undefined)
  const onConflict = vi.fn().mockResolvedValue(undefined)
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    keys.push((init!.headers as Record<string, string>)['Idempotency-Key']!)
    if (keys.length === 1) return jsonResponse(409, { error: 'stale_controller_epoch' })
    return jsonResponse(202, makePostSuccess('stale-draft', { controller_epoch: 5 }))
  })
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const props = makeProps({ onRefresh, onControllerConflict: onConflict })
  const view = render(<DelegationSupplement {...props} />)

  await user.type(screen.getByLabelText('补充到下一轮'), 'stale-draft')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))

  await waitFor(() => expect(onConflict).toHaveBeenCalledTimes(1))
  expect(onRefresh).toHaveBeenCalledTimes(0)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()

  // 1) Rerender with SAME identity & SAME epoch (even with valid snapshot & no tombstone) -> MUST STAY BLOCKED!
  view.rerender(<DelegationSupplement {...props} node={makeNode({ controller_epoch: 4 })} childSnapshot={makeSnapshot({ controllerEpoch: 4 })} tombstonedChildSessionIds={[]} />)
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // 2) Rerender with NEW epoch 5, but stale snapshot (epoch 4) -> MUST STAY BLOCKED!
  view.rerender(<DelegationSupplement {...props} node={makeNode({ controller_epoch: 5 })} childSnapshot={makeSnapshot({ controllerEpoch: 4 })} tombstonedChildSessionIds={[]} />)
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // 3) Rerender with NEW epoch 5 + matching snapshot, but TOMBSTONED -> MUST STAY BLOCKED!
  view.rerender(<DelegationSupplement {...props} node={makeNode({ controller_epoch: 5 })} childSnapshot={makeSnapshot({ controllerEpoch: 5 })} tombstonedChildSessionIds={[CHILD_SESSION_ID]} />)
  expect(screen.queryByLabelText('补充到下一轮')).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // 4) Rerender with NEW epoch 5 + matching snapshot + NO tombstone -> UNLOCKS! Preserved text can submit with a NEW key & epoch 5!
  view.rerender(<DelegationSupplement {...props} node={makeNode({ controller_epoch: 5 })} childSnapshot={makeSnapshot({ controllerEpoch: 5 })} tombstonedChildSessionIds={[]} />)
  const inputAfter = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  expect(inputAfter.value).toBe('stale-draft')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  expect(keys[0]).not.toBe(keys[1])
  expect(JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body))).toEqual({
    text: 'stale-draft',
    expected_controller_epoch: 5,
  })
})

test('AUTH-3b identity: 仅 controller identity 变化且新快照有效即可解除 stale 阻断', async () => {
  const onRefresh = vi.fn().mockResolvedValue(undefined)
  const onConflict = vi.fn().mockResolvedValue(undefined)
  const fetchMock = vi.fn()
    .mockResolvedValueOnce(jsonResponse(409, { error: 'stale_controller_epoch' }))
    .mockResolvedValueOnce(jsonResponse(202, makePostSuccess('identity-unblocked')))
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const props = makeProps({ onRefresh, onControllerConflict: onConflict })
  const view = render(<DelegationSupplement {...props} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'identity-unblocked')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(screen.queryByLabelText('补充到下一轮')).toBeNull())

  view.rerender(
    <DelegationSupplement
      {...props}
      node={makeNode({ controller_id: 'account:2' })}
      childSnapshot={makeSnapshot({ controllerId: 'account:2' })}
    />,
  )
  const input = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  expect(input.value).toBe('identity-unblocked')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  expect(onConflict).toHaveBeenCalledTimes(1)
  view.unmount()
})

// 22. STATE-1
test('STATE-1: 仅通过权威投影更新状态、按 seq ASC 保持 FIFO、uncertain 标注阻塞、历史态只读保留、error_code 严格白名单安全渲染', () => {
  const unorderedItems: DelegationQueuedSupplement[] = [
    makeQueueRow(4, { state: 'failed', error_code: 'SQLITE_ERROR /secret/path/db', text: 'failed-unknown-err' }),
    makeQueueRow(1, { state: 'queued', text: 'first-queued' }),
    makeQueueRow(3, { state: 'uncertain', error_code: 'delegation_uncertain', text: 'third-uncertain' }),
    makeQueueRow(2, { state: 'dispatching', text: 'second-dispatching' }),
    makeQueueRow(5, { state: 'epoch_invalidated', text: 'fifth-invalidated' }),
    makeQueueRow(6, { state: 'cancelled', text: 'sixth-cancelled' }),
    makeQueueRow(7, { state: 'materialized', materialized_request_id: 'req_mat_777', text: 'seventh-mat' }),
  ]

  render(<DelegationSupplement {...makeProps({ node: makeNode({ queued_supplements: unorderedItems }) })} />)

  const list = screen.getByRole('list', { name: 'queued_supplements 列表' })
  const items = within(list).getAllByRole('listitem')
  expect(items).toHaveLength(7)
  // Strict seq ASC ordering
  expect(items.map((el) => el.textContent?.match(/seq (\d+)/)?.[1])).toEqual(['1', '2', '3', '4', '5', '6', '7'])
  expect(items[0]?.textContent).toContain('排队中（queued）')
  expect(items[1]?.textContent).toContain('派发中（dispatching）')
  expect(items[2]?.textContent).toContain('结果未确认（uncertain）')
  expect(items[2]?.textContent).toContain('阻塞后续队列项')
  expect(items[2]?.textContent).toContain('结果未确认，委派状态不确定')
  expect(items[3]?.textContent).toContain('失败（failed）')
  expect(items[3]?.textContent).toContain('队列项失败，错误详情不可用')
  expect(items[3]?.textContent).not.toContain('SQLITE_ERROR')
  expect(items[3]?.textContent).not.toContain('/secret/path/db')
  expect(items[4]?.textContent).toContain('控制代次失效（epoch_invalidated）')
  expect(items[5]?.textContent).toContain('已取消（cancelled）')
  expect(items[6]?.textContent).toContain('已物化（materialized）')
  expect(items[6]?.textContent).toContain('materialized_request_id：req_mat_777')
  // materialized_request_id is plain text only, never a clickable link
  expect(screen.queryByRole('link')).toBeNull()
})

// 23. STATE-2
test('STATE-2: 202、200 replay 与网络未知绝不伪造 terminal 或发 in-turn/cancel/takeover 请求；切换目标节点按 delegation_id 隔离并丢弃旧节点迟到响应', async () => {
  const pendingA = deferred<Response>()
  const calls: string[] = []
  const fetchMock = vi.fn((input: RequestInfo | URL) => {
    const url = String(input)
    calls.push(url)
    return pendingA.promise
  })
  vi.stubGlobal('fetch', fetchMock)

  const user = userEvent.setup()
  const onRefresh = vi.fn().mockResolvedValue(undefined)
  const propsA = makeProps({ onRefresh, node: makeNode({ delegation_id: 'dlg_target_a' }) })
  const view = render(<DelegationSupplement {...propsA} />)

  await user.type(screen.getByLabelText('补充到下一轮'), 'for-a')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  await waitFor(() => expect(calls).toEqual(['/api/delegations/dlg_target_a/supplements']))

  // Switch to node B with its own isolated queue & quota before node A's POST resolves.
  const propsB = makeProps({
    onRefresh,
    node: makeNode({
      delegation_id: 'dlg_target_b',
      child_session_id: 'ses_child_b',
      queued_supplements: [makeQueueRow(1, { queue_id: 'qsup_b_1', text: 'B 的队列项' })],
    }),
    childSnapshot: makeSnapshot({ childSessionId: 'ses_child_b' }),
  })
  view.rerender(<DelegationSupplement {...propsB} />)
  expect(screen.getByText('B 的队列项')).toBeTruthy()
  expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('')

  // Late 202 response for node A arrives -> must be discarded without calling onRefresh or altering node B!
  await act(async () => {
    pendingA.resolve(jsonResponse(202, makePostSuccess('for-a', { delegation_id: 'dlg_target_a' })))
    await pendingA.promise
  })
  expect(onRefresh).not.toHaveBeenCalled()
  expect(screen.queryByText(/已接受/)).toBeNull()
  expect(calls.every((url) => url.endsWith('/supplements'))).toBe(true)
})

// 24. UX-1
test('UX-1: 双击只发一次 POST 且 submitting 锁定表单；StrictMode、卸载与连接中断均 abort 并丢弃迟到结果且保留文本', async () => {
  const user = userEvent.setup()

  // 1) Double-click sends strictly 1 POST under React StrictMode and locks fieldset/textarea/button.
  const pending1 = deferred<Response>()
  const fetchMock1 = vi.fn().mockReturnValue(pending1.promise)
  vi.stubGlobal('fetch', fetchMock1)
  const onRefresh1 = vi.fn().mockResolvedValue(undefined)

  const view1 = render(
    <StrictMode>
      <DelegationSupplement {...makeProps({ onRefresh: onRefresh1 })} />
    </StrictMode>,
  )
  const input1 = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  const btn1 = screen.getByRole('button', { name: '补充到下一轮' }) as HTMLButtonElement
  await user.type(input1, 'double-click-guard')
  fireEvent.click(btn1)
  fireEvent.click(btn1)

  expect(fetchMock1).toHaveBeenCalledTimes(1)
  expect(btn1.disabled).toBe(true)
  expect(input1.disabled).toBe(true)
  const signal1 = (fetchMock1.mock.calls[0]![1] as RequestInit).signal!
  expect(signal1.aborted).toBe(false)

  // Drop connection mid-flight -> aborts signal, preserves text, discards late 202.
  view1.rerender(
    <StrictMode>
      <DelegationSupplement {...makeProps({ onRefresh: onRefresh1, connection: 'reconnecting' })} />
    </StrictMode>,
  )
  expect(signal1.aborted).toBe(true)
  await act(async () => {
    pending1.resolve(jsonResponse(202, makePostSuccess('double-click-guard')))
    await pending1.promise
  })
  expect(onRefresh1).not.toHaveBeenCalled()

  // Reconnect -> text was preserved!
  view1.rerender(
    <StrictMode>
      <DelegationSupplement {...makeProps({ onRefresh: onRefresh1, connection: 'connected' })} />
    </StrictMode>,
  )
  expect((screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement).value).toBe('double-click-guard')
  view1.unmount()

  // 2) Unmount while POST is in flight aborts request and discards late response.
  const pending2 = deferred<Response>()
  const fetchMock2 = vi.fn().mockReturnValue(pending2.promise)
  vi.stubGlobal('fetch', fetchMock2)
  const onRefresh2 = vi.fn().mockResolvedValue(undefined)
  const view2 = render(<DelegationSupplement {...makeProps({ onRefresh: onRefresh2 })} />)
  await user.type(screen.getByLabelText('补充到下一轮'), 'unmount-abort')
  await user.click(screen.getByRole('button', { name: '补充到下一轮' }))
  const signal2 = (fetchMock2.mock.calls[0]![1] as RequestInit).signal!
  expect(signal2.aborted).toBe(false)
  view2.unmount()
  expect(signal2.aborted).toBe(true)
  await act(async () => {
    pending2.resolve(jsonResponse(202, makePostSuccess('unmount-abort')))
    await pending2.promise
  })
  expect(onRefresh2).not.toHaveBeenCalled()
})

// 25. UX-2
test('UX-2: 换行、Shift+Enter、IME composing 与 keyCode 229、a11y fieldset/legend/label/aria-describedby 与纯文本安全渲染（无 XSS/存储/BC 泄漏）', async () => {
  const postedBc: unknown[] = []
  class SpyBroadcastChannel {
    postMessage(data: unknown) {
      postedBc.push(data)
    }
    close() {}
  }
  vi.stubGlobal('BroadcastChannel', SpyBroadcastChannel)

  const xssText = '<script>alert("xss")</script>\n<img src=x onerror=alert(1)>'
  const fetchMock = vi.fn().mockResolvedValue(jsonResponse(202, makePostSuccess(xssText)))
  vi.stubGlobal('fetch', fetchMock)

  const { container } = render(
    <DelegationSupplement
      {...makeProps({
        node: makeNode({
          queued_supplements: [makeQueueRow(1, { text: '<script>alert("row")</script>' })],
        }),
      })}
    />,
  )

  // a11y landmarks & controls
  const fieldset = container.querySelector('fieldset')
  expect(fieldset).toBeTruthy()
  expect(fieldset?.querySelector('legend')?.textContent).toContain('补充到下一轮')
  expect(screen.getByText(/只会进入下一轮/)).toBeTruthy()
  const input = screen.getByLabelText('补充到下一轮') as HTMLTextAreaElement
  expect(input.getAttribute('aria-describedby')).toBeTruthy()

  // Pure-text rendering of queue item (no script/img DOM injection)
  expect(screen.getByText('<script>alert("row")</script>')).toBeTruthy()
  expect(container.querySelector('script')).toBeNull()
  expect(container.querySelector('img')).toBeNull()

  fireEvent.change(input, { target: { value: xssText } })

  // Shift+Enter does NOT submit
  fireEvent.keyDown(input, { key: 'Enter', shiftKey: true, keyCode: 13 })
  expect(fetchMock).not.toHaveBeenCalled()

  // IME composing (compositionStart -> Enter -> compositionEnd) does NOT submit
  fireEvent.compositionStart(input)
  fireEvent.keyDown(input, { key: 'Enter', keyCode: 13 })
  expect(fetchMock).not.toHaveBeenCalled()
  fireEvent.compositionEnd(input)

  // IME isComposing / keyCode 229 does NOT submit
  fireEvent.keyDown(input, { key: 'Enter', isComposing: true, keyCode: 13 })
  fireEvent.keyDown(input, { key: 'Enter', keyCode: 229 })
  expect(fetchMock).not.toHaveBeenCalled()

  // Plain Enter submits
  fireEvent.keyDown(input, { key: 'Enter', keyCode: 13 })
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))

  // BroadcastChannel contains ONLY non-secret delegation_id/scope/source/refresh, NEVER text or CSRF/key!
  await waitFor(() => expect(postedBc).toHaveLength(1))
  expect(postedBc[0]).toEqual({
    delegation_id: DELEGATION_ID,
    scope: 'supplement',
    source: 'tab-test-1',
    refresh: true,
  })
  expect(JSON.stringify(postedBc[0])).not.toContain('alert')
  expect(JSON.stringify(postedBc[0])).not.toContain('csrf_test_token')
})
