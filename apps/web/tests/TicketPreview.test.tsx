import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { ProjectChecks } from '../src/ProjectChecks'
import { ProofPublication } from '../src/ProofPublication'
import { ResourceQueue } from '../src/ResourceQueue'
import { ReviewRequest } from '../src/ReviewRequest'
import { TicketPreview } from '../src/TicketPreview'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const repo = 'demo/client'
function lookup(number: string) {
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: number } })
  fireEvent.click(screen.getByRole('button', { name: '读取票据' }))
}
function result(options: RequestInit) {
  return {
    ...JSON.parse(String(options.body)), issue_id: '1234', title: '恢复草稿', state: 'open',
    acceptance: ['- [ ] AC01 保存文本'], labels: ['type:ticket', 'ready-for-agent'],
    assignees: [], parent: { issue_id: '1200', number: 3, title: '编辑体验', state: 'open', constraints: '保留原文' },
    comments_complete: true, dependencies_complete: true, latest_claim: null,
    dependencies: [], candidate: true, reasons: [],
  }
}

test('checks the selected ticket before showing its confirmation, without dispatch', async () => {
  const fetch = vi.fn(async (_url: string, options: RequestInit) => Response.json(result(options)))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  expect(await screen.findByText('保留原文')).toBeTruthy()
  expect(screen.getByText(/无依赖/)).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: '进入确认页' }))
  expect(await screen.findByRole('heading', { name: '确认票据' })).toBeTruthy()
  expect(screen.getByText(/保存文本/)).toBeTruthy()
  expect(fetch).toHaveBeenCalledTimes(2)
  for (const [url, options] of fetch.mock.calls) {
    expect(url).toBe('/api/github/ticket')
    expect(options.headers).toMatchObject({ 'X-CSRF-Token': 'session' })
    expect(JSON.parse(String(options.body))).toEqual({ repo, revision: 'trial', number: 42, request_id: expect.any(String) })
  }
})

test('public read shows verified delivery and rejects a different main at confirmation', async () => {
  const merge = 'a'.repeat(40)
  let main = 'b'.repeat(40)
  const fetch = vi.fn(async (_url: string, options: RequestInit) => Response.json({
    ...result(options), dependencies: [{ number: 41, issue_id: '1201', state: 'closed', delivery: { pull: 58, merge, main } }],
  }))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview publicRead repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  await screen.findByText('合入已核实 · PR #58')
  expect(screen.getByText(merge)).toBeTruthy()
  expect(screen.getByText(main)).toBeTruthy()
  main = 'c'.repeat(40)
  fireEvent.click(screen.getByText('进入确认页'))
  await screen.findByRole('alert')
  expect(screen.queryByText(merge)).toBeNull()
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  await screen.findByRole('heading', { name: '确认票据' })
  expect(screen.getByText(main)).toBeTruthy()
  expect(screen.queryByText(/确认领取/)).toBeNull()
  expect(fetch.mock.calls.map(([url]) => url)).toEqual(Array(4).fill('/api/github/ticket'))
})

test('a candidate flag cannot bypass incomplete or conflicting delivery proofs', async () => {
  const dep = { number: 41, state: 'closed', issue_id: '1212' }
  const delivery = { pull: 58, merge: 'a'.repeat(40), main: 'b'.repeat(40) }
  const fetch = vi.fn(async (_url: string, options: RequestInit) => Response.json({
    ...result(options), dependencies: [{ ...dep, delivery }, {
      ...dep, number: 40, issue_id: '1211', delivery: { ...delivery, main: 'c'.repeat(40) },
    }],
  })).mockImplementationOnce(async (_url, options) => Response.json({
    ...result(options), dependencies: [dep],
  }))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview publicRead repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  await screen.findByText('#41 · 已关闭')
  expect(screen.queryByText('进入确认页')).toBeNull()
  lookup('43')
  await screen.findByRole('alert')
  expect(screen.queryByRole('article')).toBeNull()
})

test('public read explains the blocked ticket and drops it on a failed lookup', async () => {
  const fetch = vi.fn(async (_url: string, _options: RequestInit) => Response.error())
    .mockImplementationOnce(async (_url: string, options: RequestInit) => Response.json({
      ...result(options), dependencies: [{ number: 41, state: 'closed' }],
      reasons: ['merge_unverified'], candidate: false,
    }))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview publicRead repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  expect(screen.getByText(/公开仓库.*只读/)).toBeTruthy()
  lookup('42')
  await screen.findByText('#41 · 已关闭')
  expect(screen.getByText(/前置项已关闭，合入情况待核对/)).toBeTruthy()
  expect(screen.getByText(/换号查看/)).toBeTruthy()
  expect(screen.queryByText('进入确认页')).toBeNull()
  lookup('43')
  await screen.findByRole('alert')
  expect(screen.queryByText('#41 · 已关闭')).toBeNull()
  expect(fetch).toHaveBeenCalledTimes(2)
})

test('editing the number drops late responses, and incomplete or changed results cannot continue', async () => {
  let respond!: (value: Response) => void
  const first = new Promise<Response>(resolve => { respond = resolve })
  let old: RequestInit = {}
  const fetch = vi.fn(async (_url: string, options: RequestInit) => Response.json(result(options)))
    .mockImplementationOnce(async (_url, options) => {
      old = options
      return first
    })
    .mockImplementationOnce(async (_url, options) => Response.json({ ...result(options), dependencies: null }))
    .mockImplementationOnce(async (_url, options) => Response.json({ ...result(options), repo: 'other/repo' }))
    .mockImplementationOnce(async (_url, options) => Response.json(result(options)))
    .mockImplementationOnce(async (_url, options) => Response.json({ ...result(options), issue_id: '999' }))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('1')
  lookup('2')
  await screen.findByRole('alert')
  await act(async () => respond(Response.json(result(old))))
  expect(screen.queryByText('进入确认页')).toBeNull()
  lookup('3')
  await screen.findByRole('alert')
  lookup('4')
  fireEvent.click(await screen.findByText('进入确认页'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认票据')).toBeNull()
})

test('a changed login or incomplete labels cannot authorize confirmation', async () => {
  const fetch = vi.fn(async (_url: string, options: RequestInit) => Response.json(result(options)))
    .mockImplementationOnce(async (_url, options) => Response.json({ ...result(options), labels: [] }))
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview repo={repo} revision="trial" csrfToken="session"
    revalidate={async () => fetch.mock.calls.length === 1} />)
  lookup('1')
  await screen.findByText('保留原文')
  expect(screen.queryByText('进入确认页')).toBeNull()
  lookup('2')
  expect((await screen.findByRole('alert')).textContent).toContain('待核对')
  expect(screen.queryByText('保留原文')).toBeNull()
})

test('a candidate with incomplete evidence cannot proceed, even when its summary is present', async () => {
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) =>
    Response.json({ ...result(options), comments_complete: false }))
  render(<TicketPreview repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  await screen.findByRole('alert')
  expect(screen.queryByText('进入确认页')).toBeNull()
})

test('binding requires a reviewed baseline, a lost reply can only be queried', async () => {
  const requests: string[] = []
  const fetch = vi.fn(async (url: string, options: RequestInit) => {
    if (url === '/api/github/ticket') return Response.json({ ...result(options), ticket_digest: 'a'.repeat(64) })
    const input = JSON.parse(String(options.body))
    requests.push(input.action)
    if (input.action === 'confirm') throw new Error('disconnected')
    return Response.json({ ...input, confirmation: input.action === 'inspect' ? 'demo' : undefined, session_id: 'root',
      environment_id: 'linux', instance_id: 'tool', system_account: 'test', directory: '/project/work',
      branch: 'feat/42', base: 'b'.repeat(40), generation: 3,
      ...(input.action === 'lookup' && { task_id: 'abc', bound_request: 'lost', needs_review: true }) })
  })
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  fireEvent.click(await screen.findByText('核对工作树'))
  expect((await screen.findByText('feat/42')).textContent).toBe('feat/42')
  expect(requests).toEqual(['inspect'])
  fireEvent.click(screen.getByText('确认基线并独占绑定'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认基线并独占绑定')).toBeNull()
  fireEvent.click(screen.getByText('查询绑定'))
  await screen.findByText('abc')
  expect(requests).toEqual(['inspect', 'confirm', 'lookup'])
})

test('candidate comparison refuses mismatched binding, stale responses and revoked access', async () => {
  const base = 'a'.repeat(40)
  const binding = { session_id: 'root', environment_id: 'linux', instance_id: 'tool', system_account: 'test',
    directory: '/project/work', branch: 'feat/42', base, generation: 3,
    task_id: 'task', bound_request: 'bound', needs_review: false }
  let access = true
  let attempt = 0
  let release!: () => void
  const fetch = vi.fn(async (url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const view = { ...input, ...binding }
    if (url === '/api/github/binding') return Response.json(view)
    attempt++
    if (attempt === 5) await new Promise<void>(resolve => { release = resolve })
    return Response.json({ ...view, base: attempt === 1 ? 'b'.repeat(40) : base,
      diff: { version: { head: 'c'.repeat(40), tree: 'd'.repeat(40), manifest: 'e'.repeat(64) },
        files: attempt === 3 ? [] : [{ path: 'note', binary: false }],
        patch: attempt === 3 ? { kind: 'list_limit' } : { kind: 'text', content: '+candidate' } } })
  })
  vi.stubGlobal('fetch', fetch)
  const { rerender } = render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => access} />)
  const select = (value: string) => fireEvent.change(screen.getByLabelText('票号'), { target: { value } })
  select('42')
  fireEvent.click(screen.getByText('查询绑定'))
  const compare = await screen.findByText('查看候选差异')
  fireEvent.click(compare)
  expect((await screen.findByRole('alert')).textContent).toContain('绑定或基线')
  expect(screen.queryByText('+candidate')).toBeNull()
  fireEvent.click(compare)
  await screen.findByText('+candidate')
  expect(JSON.parse(String(fetch.mock.calls[2]?.[1].body))).toEqual({ repo, revision: 'trial', number: 42,
    task_id: 'task', bound_request: 'bound', request_id: expect.any(String) })
  fireEvent.click(compare)
  expect((await screen.findByRole('alert')).textContent).toContain('文件清单超限')
  expect(screen.queryByText('+candidate')).toBeNull()
  access = false
  fireEvent.click(compare)
  expect((await screen.findByRole('alert')).textContent).toContain('登录或权限')
  expect(screen.queryByText('+candidate')).toBeNull()
  access = true
  fireEvent.click(compare)
  rerender(<TicketPreview binding repo={repo} revision="other" csrfToken="session" revalidate={async () => true} />)
  await act(async () => release())
  expect(screen.queryByText('+candidate')).toBeNull()
  expect(screen.queryByText('查看候选差异')).toBeNull()
})

test('claim requires the displayed assignee, labels and comment and only queries after a lost response', async () => {
  const requests: Array<Record<string, unknown>> = []
  let full = true
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    if (url === '/api/github/ticket') return Response.json({ ...result(options), ticket_digest: 'a'.repeat(64) })
    const input = JSON.parse(String(options.body))
    requests.push(input)
    if (input.action === 'inspect_claim' && full) return Response.json({ error: 'claim_comment_limit' }, { status: 409 })
    if (input.action === 'claim') throw new Error('disconnected')
    return Response.json({ ...input, session_id: 'root', environment_id: 'linux', instance_id: 'tool',
      system_account: 'test', directory: '/project/work', branch: 'feat/42', base: 'b'.repeat(40), generation: 3,
      task_id: 'abc', bound_request: 'bind', needs_review: false, can_claim: true,
      ...(input.action === 'inspect_claim' && { confirmation: 'preview', actor: 'tester', comment: 'agent: example' }) })
  })
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  fireEvent.click(await screen.findByText('查询绑定'))
  fireEvent.click(await screen.findByText('核对领取内容'))
  expect((await screen.findByRole('alert')).textContent).toContain('已有 99 条评论')
  expect(screen.queryByText('确认领取')).toBeNull()
  full = false
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('核对领取内容'))
  const submit = await screen.findByRole('button', { name: '确认领取' })
  const items = screen.getAllByRole('checkbox')
  expect(items).toHaveLength(3)
  for (const item of items) {
    expect(submit.hasAttribute('disabled')).toBe(true)
    fireEvent.click(item)
  }
  fireEvent.click(submit)
  await screen.findByRole('alert')
  expect(screen.queryByText('确认领取')).toBeNull()
  fireEvent.click(screen.getByText('查询绑定'))
  await screen.findByText('abc')
  expect(requests.map(data => data.action)).toEqual(['lookup', 'inspect_claim', 'lookup', 'inspect_claim', 'claim', 'lookup'])
  expect(requests[4]).toMatchObject({ request_id: requests[3]?.request_id, confirmation: 'preview',
    approvals: { actor: 'tester', add: 'in-progress', remove: 'ready-for-agent', comment: 'agent: example' } })
})

test('lost cancellation only rereads the original queued review and never resubmits', async () => {
  const check = { request_id: 'check', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64) }
  const requests: Record<string, unknown>[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    requests.push(input)
    if (input.action === 'cancel') throw new Error('lost')
    const cancelled = requests.length > 1
    return Response.json({ ...check, ...input, operation: 'review', bound_request: 'bound', current_check: 'check',
      check_request: 'check', completed: false, outcome: cancelled ? 'cancelled' : undefined,
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' },
      resource: { active: 2, holder: null, latest: {
        request_id: 'review', wait_ms: 10, elapsed_ms: null, ended: cancelled, cancelled,
      } } })
  })
  render(<ReviewRequest repo={repo} number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  const cancel = await screen.findByRole('button', { name: '取消排队' })
  fireEvent.click(cancel)
  fireEvent.click(cancel)
  expect((await screen.findByRole('alert')).textContent).toContain('取消结果待核对')
  expect(screen.queryByText('取消排队')).toBeNull()
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText('审核已取消，未派发')
  expect(screen.queryByText('取消排队')).toBeNull()
  expect(requests.map(r => r.action)).toEqual(['history', 'cancel', 'history'])
  expect(requests[1]).toEqual({ action: 'cancel', repo, number: 42, task_id: 'task', revision: 'trial',
    request_id: 'review', review: { bound_request: 'bound', check_request: 'check' } })
  expect(requests[2]?.review).toMatchObject({ original: 'review' })
})

test('a queued check that wins dispatch tells the user it cannot be cancelled', async () => {
  const check = { request_id: 'queued', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64),
    phase: 'Sent', report: null }
  const root = { attempt_id: 'attempt', session_id: 'root', environment_id: 'work', instance_id: 'codex-work' }
  const fetch = vi.fn(async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const acquired = input.action === 'cancel'
    return Response.json({ ...input, recipe: 'just_check_v1', history: [check], can_run: false,
      cancellation: acquired ? 'acquired' : undefined, resource: {
        active: 1, holder: acquired ? { number: 42, kind: 'just_check_v1', elapsed_ms: 12, uncertain: false } : null,
        latest: { request_id: 'queued', wait_ms: 25, elapsed_ms: acquired ? 12 : null, ended: false },
      } })
  })
  vi.stubGlobal('fetch', fetch)
  render(<ProjectChecks repo={repo} number={42} task="task" revision="trial" bound="bound"
    implementation={root} review={false} onCheck={() => {}} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询检查记录'))
  fireEvent.click(await screen.findByRole('button', { name: '取消排队' }))
  await screen.findByText(/已取得执行权，无法取消/)
  expect(screen.getByText(/#42 · 检查 · 已占用/)).toBeTruthy()
  expect(screen.queryByText('取消排队')).toBeNull()
  expect(fetch).toHaveBeenCalledTimes(2)
  expect(JSON.parse(String(fetch.mock.calls[1]?.[1].body))).toEqual({
    repo, action: 'cancel', request_id: 'queued', number: 42, task_id: 'task', revision: 'trial',
  })
})

test('a Linux sample expires independently of a waiting request and never implies host capacity', () => {
  const queue = {
    active: 2, holder: { number: 46, kind: 'just_check_v1' as const, elapsed_ms: 5000, uncertain: false },
    latest: { request_id: 'push', wait_ms: 2500, elapsed_ms: null, ended: false },
  }
  vi.useFakeTimers()
  try {
    const sample = { sampled_ms: Date.now(), cpu_idle_percent: 38, memory_kib: 1048576, disk_kib: 512 }
    const { rerender } = render(<ResourceQueue value={{ ...queue, sample }} />)
    expect(screen.getByText(/CPU 空闲 38%/)).toBeTruthy()
    expect(screen.getByText(/可用内存 1 GiB/)).toBeTruthy()
    expect(screen.getByText(/工作树磁盘可用 512 KiB/)).toBeTruthy()
    expect(screen.getByText(/同宿主限制未知/)).toBeTruthy()
    act(() => vi.advanceTimersByTime(30_000))
    expect(screen.getByText(/采样已过期/)).toBeTruthy()
    expect(screen.queryByText(/38%/)).toBeNull()
    rerender(<ResourceQueue value={{ ...queue, sample: null }} />)
    expect(screen.getByText(/设备资源未知/)).toBeTruthy()
    expect(screen.getByText(/排队中 · 等待 2 秒/)).toBeTruthy()
    expect(screen.getByText(/设备重任务 1\/1/)).toBeTruthy()
  } finally {
    vi.useRealTimers()
  }
})

test('project checks require a fresh version and never retry a lost confirmation', async () => {
  const actions: string[] = []
  let operation = ''
  const version = { head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64) }
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    if (url === '/api/github/ticket') return Response.json({ ...result(options), ticket_digest: 'a'.repeat(64) })
    const input = JSON.parse(String(options.body))
    const body = { ...input, task_id: 'task', recipe: 'just_check_v1' }
    if (url === '/api/github/binding') return Response.json({
      ...body, session_id: 'root', environment_id: 'linux', instance_id: 'tool', generation: 1,
      system_account: 'trial', directory: '/work', branch: 'demo', base: 'd'.repeat(40),
      bound_request: 'bound', can_claim: true, needs_review: false, check_recipe: 'just_check_v1',
    })
    actions.push(input.action)
    if (input.action === 'inspect') {
      operation = input.request_id
      return Response.json({ ...body, history: [], can_run: true, version, confirmation: 'short-lived',
        resource: { active: 2, holder: { number: 46, kind: 'candidate_push_v1', elapsed_ms: 9000, uncertain: false }, latest: null },
      })
    }
    if (input.action === 'confirm') throw new Error('offline')
    return Response.json({ ...body, history: [{ ...version, request_id: operation, phase: 'Unknown', report: null }], can_run: false })
  })
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  fireEvent.click(await screen.findByText('查询绑定'))
  fireEvent.click(await screen.findByText('核对候选版本'))
  await screen.findByText(version.tree)
  expect(screen.getByText(/#46 · 推送 · 已占用 9 秒/)).toBeTruthy()
  expect(screen.getByText('核对领取内容')).toBeTruthy()
  expect(actions).toEqual(['inspect'])
  fireEvent.click(screen.getByText('确认运行 just check'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认运行 just check')).toBeNull()
  expect(screen.queryByText('核对领取内容')).toBeNull()
  fireEvent.click(screen.getByText('查询检查记录'))
  await screen.findByText('结果未知，待核对')
  expect(screen.queryByText('核对候选版本')).toBeNull()
  expect(actions).toEqual(['inspect', 'confirm', 'history'])
})

test('a follow-up sends only the reviewed draft once and queries the original operation if disconnected', async () => {
  const operations: Array<Record<string, unknown>> = []
  const issue = { title: '[Bug] 草稿丢失', labels: ['type:bug', 'needs-triage'], body: '切换会话后输入丢失，必须重写。来源：demo/client#42' }
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const { report, ...input } = JSON.parse(String(options.body))
    const source = { ...input, task_id: 'task', claim_request: 'claim', actor: 'tester' }
    if (!report) return Response.json({ ...source, session_id: 'root', environment_id: 'linux', instance_id: 'tool',
      system_account: 'test', directory: '/project/work', branch: 'feat/42', base: 'b'.repeat(40), generation: 3,
      bound_request: 'bind', needs_review: false, effect: 'Comment', verified: true, comment: 'agent: note',
      comment_id: '11', reports: true })
    if (report.operation.action === 'lookup' && !operations.length) return Response.json({ ...source, empty: true })
    operations.push({ ...report.operation, request_id: input.request_id })
    if (report.operation.action === 'create') throw new Error('disconnected')
    return Response.json({ ...source, issue, ...(report.operation.action === 'inspect'
      ? { confirmation: 'once' } : { original: operations[0]?.request_id, created: 73 }) })
  })
  render(<TicketPreview binding sandbox repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('查询登记结果'))
  await screen.findByText('暂无登记记录')
  fireEvent.click(await screen.findByText('登记范围外问题'))
  for (const [label, value] of Object.entries({ 标题: '草稿丢失', 复现步骤: '切换会话', 实际结果: '输入丢失', 期望结果: '保留草稿', 影响: '必须重写' })) {
    fireEvent.change(screen.getByLabelText(label), { target: { value } })
  }
  fireEvent.click(screen.getByText('核对登记内容'))
  await screen.findByText(issue.body)
  const create = screen.getByRole('button', { name: '确认创建' })
  expect(create.hasAttribute('disabled')).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(create)
  fireEvent.click(create)
  await screen.findByRole('alert')
  expect(screen.queryByText('确认创建')).toBeNull()
  fireEvent.click(screen.getByText('查询登记结果'))
  const link = await screen.findByRole('link', { name: /#73/ })
  expect(link.getAttribute('href')).toBe('https://github.com/demo/client/issues/73')
  expect(operations.map(o => o.action)).toEqual(['inspect', 'create', 'lookup'])
  expect(operations[0]?.draft).toEqual({ kind: 'bug', title: '草稿丢失', steps: '切换会话', actual: '输入丢失', expected: '保留草稿', impact: '必须重写' })
  expect(operations[1]).toMatchObject({ request_id: operations[0]?.request_id, approval: { issue, actor: 'tester' } })
  expect(operations[2]?.original).toEqual(operations[0]?.request_id)
})

test('candidate commit binds the exact message, clears edited previews and only queries uncertain writes', async () => {
  const actions: string[] = []
  const head = 'a'.repeat(40)
  const subject = 'feat(web): 支持草稿'
  const intent = { message: subject, head, task_id: 'task', permit: { files: ['note.txt'] },
    plan: { tree: 'c'.repeat(40), manifest: 'd'.repeat(64), changes: ['M'] } }
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const body = { ...input, task_id: 'task', directory: '/work', branch: 'feat/42', base: head, head, bound_request: 'bound' }
    if (url === '/api/github/binding') return Response.json({ ...body, session_id: 'root', environment_id: 'linux',
      instance_id: 'tool', generation: 1, system_account: 'trial', needs_review: false, candidate_commit_v1: true })
    actions.push(input.action)
    if (input.action === 'inspect') return Response.json({ ...body, history: [], can_run: true, intent, confirmation: 'once' })
    if (input.action === 'confirm') throw new Error('lost')
    return Response.json({ ...body, history: [], can_run: true })
  })
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  const message = await screen.findByLabelText('提交说明')
  fireEvent.change(message, { target: { value: subject } })
  fireEvent.click(screen.getByText('核对暂存内容'))
  await screen.findByText(/note.txt/)
  fireEvent.change(message, { target: { value: '另一条说明' } })
  expect(screen.queryByText('确认本地提交')).toBeNull()
  fireEvent.change(message, { target: { value: subject } })
  fireEvent.click(screen.getByText('核对暂存内容'))
  fireEvent.click(await screen.findByText('确认本地提交'))
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询提交记录'))
  await screen.findByText(/未查到原请求/)
  expect(screen.queryByText('确认本地提交')).toBeNull()
  expect(actions).toEqual(['inspect', 'inspect', 'confirm', 'history'])
})

test('proof preview needs explicit confirmation and expires when a commit supersedes the check', async () => {
  const actions: string[] = []
  let current = 'check'
  const entry = {
    request_id: 'check', phase: 'Waiting', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64),
    report: { result: 'finished', started_ms: 1, elapsed_ms: 2, exit_code: 0,
      summary: { suites: [], first_failure: null, incomplete: false } },
  }
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (url.endsWith('/binding')) return Response.json({
      ...input, task_id: 'task', session_id: 'root', environment_id: 'linux', instance_id: 'tool', generation: 1,
      system_account: 'trial', directory: '/work', branch: 'demo', base: 'd'.repeat(40),
      bound_request: 'bound', needs_review: false, check_recipe: 'just_check_v1',
    })
    if (url.endsWith('/check')) return Response.json({
      ...input, recipe: 'just_check_v1', history: [entry], can_run: true, proof_drafts: true, proof_check: current,
    })
    const { target, operation, check_request } = input
    actions.push(operation.action)
    const source = { ...target, check_request, head: entry.head, tree: entry.tree, manifest: entry.manifest,
      criteria: ['AC01 保存文本'], digest: 'd'.repeat(64), previous: null }
    if (operation.action === 'lookup') return Response.json(source)
    return Response.json({ ...source, confirmation: 'one', proof: { draft: operation.draft,
      check: { ...entry }, criteria: source.criteria, gaps: ['证据'], results: ['BLOCKED'], overall: 'BLOCKED', complete: false } })
  })
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('查询检查记录'))
  fireEvent.click(await screen.findByText('整理验收证据'))
  fireEvent.change(await screen.findByLabelText('改动类型'), { target: { value: 'ci' } })
  fireEvent.change(screen.getByLabelText('关键边界结论'), { target: { value: 'FAIL' } })
  fireEvent.change(screen.getByLabelText('本次运行编号或链接'), { target: { value: '123456789' } })
  fireEvent.click(screen.getByLabelText('新增工作流，无基线运行'))
  expect(screen.queryByLabelText('基线运行编号或链接')).toBeNull()
  fireEvent.click(await screen.findByText('预览验收草稿'))
  expect(await screen.findByText(/关键边界结论.*FAIL/)).toBeTruthy()
  expect(screen.getByText(/本次运行编号或链接.*123456789/)).toBeTruthy()
  const save = await screen.findByRole('button', { name: '确认保存草稿' })
  expect((save as HTMLButtonElement).disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  expect((save as HTMLButtonElement).disabled).toBe(false)
  current = 'amended'
  fireEvent.click(screen.getByText('查询检查记录'))
  expect(screen.queryByText('确认保存草稿')).toBeNull()
  await screen.findByText(/待验 · 请核对本次检查/)
  expect(screen.queryByText('整理验收证据')).toBeNull()
  expect(screen.getByText('回看历史草稿')).toBeTruthy()
  expect(actions).toEqual(['lookup', 'inspect'])
})

test('proof publication needs separate approval and a lost reply only enables original lookup', async () => {
  const actions: { action: string; request_id: string }[] = []
  const entry = { request_id: 'check', phase: 'Confirmed', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64),
    report: { result: 'finished', started_ms: 1, elapsed_ms: 2, exit_code: 0,
      summary: { suites: [], first_failure: null, incomplete: false } } }
  vi.stubGlobal('fetch', async (path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (path.endsWith('/binding')) return Response.json({ ...input, task_id: 'task', bound_request: 'bound',
      session_id: 'root', environment_id: 'linux', instance_id: 'tool', system_account: 'trial', directory: '/work',
      generation: 1, branch: 'demo', base: 'd'.repeat(40), needs_review: false, check_recipe: 'just_check_v1' })
    if (path.endsWith('/check')) return Response.json({ ...input, history: [entry], can_run: true, recipe: 'just_check_v1',
      proof_publication: true, proof_drafts: true, proof_check: 'check' })
    actions.push(input)
    if (actions.length === 4) return Response.json({ error: 'unverified' }, { status: 409 })
    if (input.action === 'confirm') throw new Error('lost')
    const command = { operation: actions[0]?.request_id, check_request: entry.request_id, proof_request: 'saved',
      task_id: 'task', actor: 'worker', pull: { id: 88, number: 73, url: 'https://github.com/demo/client/pull/73' },
      target: { repo, number: 42, branch: 'demo', head: entry.head, tree: entry.tree }, files: [], body: '已核实本次文档变更' }
    return Response.json({ ...input, bound_request: 'bound', command,
      ...(input.action === 'inspect' ? { confirmation: 'once' } : { uploaded: 0 }) })
  })
  render(<TicketPreview sandbox binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('查询检查记录'))
  fireEvent.click(await screen.findByText('核对发布内容'))
  expect(await screen.findByText('已核实本次文档变更')).toBeTruthy()
  const confirm = screen.getByText('确认发布验收证据')
  expect((confirm as HTMLButtonElement).disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(confirm)
  fireEvent.click(confirm)
  await screen.findByRole('alert')
  expect(screen.queryByText('核对发布内容')).toBeNull()
  fireEvent.click(screen.getByText('查询发布记录'))
  await screen.findByText('评论待核对 · PR 状态待核对')
  expect(screen.queryByText(/PR 仍为草稿/)).toBeNull()
  expect(actions.map(a => a.action)).toEqual(['inspect', 'confirm', 'history'])
  expect(actions[1]).toMatchObject({ request_id: actions[0]?.request_id, confirmation: 'once', publication: { images: [] } })
  expect(actions[2]).toMatchObject({ publication: { original: actions[0]?.request_id } })
  fireEvent.click(screen.getByText('查询发布记录'))
  await screen.findByText(/查询检查记录.*核对发布内容.*新预览/)
  expect(screen.queryByText('核对发布内容')).toBeNull()
  expect(actions[3]).toMatchObject({ action: 'history', publication: { original: actions[0]?.request_id } })
})

test('proof publication distinguishes missing and changed attachments from a complete ledger', async () => {
  const check = { request_id: 'check', head: 'a'.repeat(40), tree: 'b'.repeat(40) }
  const command = { operation: 'first', task_id: 'task', check_request: 'check', proof_request: 'saved', actor: 'worker',
    target: { repo, number: 42, head: check.head, tree: check.tree, branch: 'demo' },
    pull: { number: 73, url: 'https://github.com/demo/client/pull/73' },
    files: [{ role: 'baseline', sha256: 'a'.repeat(64) }, { role: 'candidate', sha256: 'b'.repeat(64) }] }
  let verified = false
  const fetch = vi.fn(async (_path: string, options: RequestInit) => Response.json({
    ...JSON.parse(String(options.body)), bound_request: 'bound', command, uploaded: 2,
    ...(!verified ? { attachment_issues: { baseline: 'missing', candidate: 'mismatch' } } : {
      receipt: { url: command.pull.url + '#issuecomment-123', attachments: command.files },
    }),
  }))
  vi.stubGlobal('fetch', fetch)
  render(<ProofPublication repo={repo} number={42} task="task" revision="trial" bound="bound" check={check}
    canPublish csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询发布记录'))
  await screen.findByText(/变更前或入口截图.*缺失/)
  expect(screen.getByText(/变更后截图.*摘要不一致/)).toBeTruthy()
  expect(screen.queryByText('核对发布内容')).toBeNull()
  expect(screen.queryByText(/已回读隔离评论/)).toBeNull()
  expect(fetch).toHaveBeenCalledTimes(1)

  verified = true
  fireEvent.click(screen.getByText('查询发布记录'))
  await screen.findByText('发布时已回读隔离评论及 2 份附件')
  expect(screen.queryByText(/PR 仍为草稿|PR 保持草稿/)).toBeNull()
  expect(screen.queryByText('核对发布内容')).toBeNull()
})

test('candidate push approves only the displayed target once and reads the same operation after disconnect', async () => {
  const requests: Array<{ action: string; request_id: string }> = []
  const base = 'a'.repeat(40)
  const head = 'b'.repeat(40)
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const body = { ...input, task_id: 'task', directory: '/work', branch: 'feat/42-demo', base, bound_request: 'bound' }
    if (url === '/api/github/binding') return Response.json({ ...body, session_id: 'root', environment_id: 'linux',
      instance_id: 'tool', generation: 1, system_account: 'trial', needs_review: false, candidate_push_v1: true, check_recipe: 'just_check_v1' })
    expect(url).toBe('/api/github/push')
    requests.push(input)
    const operation_id = requests[0]?.request_id
    const intent = { operation_id, task_id: 'task', base, expected: null, version: { head, tree: 'c'.repeat(40) },
      permit: { number: 42, pre_push: 'd'.repeat(64) } }
    if (input.action === 'inspect') return Response.json({ ...body, history: [], can_run: true, intent, confirmation: 'once' })
    if (input.action === 'confirm') throw new Error('lost')
    return Response.json({ ...body, history: [{ request_id: operation_id, intent, phase: 'Unknown', report: null }],
      observed: { head }, can_run: false })
  })
  render(<TicketPreview binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('核对推送目标'))
  await screen.findByText(head)
  expect(screen.getByText(/首次推送/)).toBeTruthy()
  const confirm = screen.getByText('确认推送到隔离裸仓')
  fireEvent.click(confirm)
  fireEvent.click(confirm)
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询推送记录'))
  await screen.findByText(/推送结果待核对/)
  expect(screen.queryByText('核对推送目标')).toBeNull()
  expect(screen.queryByText('推送已核实')).toBeNull()
  expect(requests.map(r => r.action)).toEqual(['inspect', 'confirm', 'history'])
  expect(requests[1]?.request_id).toBe(requests[0]?.request_id)
  expect(requests[2]).toMatchObject({ push: { original: requests[0]?.request_id } })
})

const online = { id: 'env', system_account: 'alice', status: 'online', schedulable: true, connection_generation: 2 } as const
test('binding loss invalidates Linux samples across queues and fences late history without losing receipts', async () => {
  const trial = { repo, revision: 'trial', csrfToken: 'session', revalidate: async () => true, binding: true }
  const sample = { sampled_ms: Date.now(), cpu_idle_percent: 38, memory_kib: 1024, disk_kib: 512 }
  let hold: Promise<void> | undefined
  let unknown = false
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    const body = { ...JSON.parse(String(options.body)), task_id: 'task', branch: 'demo', directory: '/work',
      base: 'a'.repeat(40), bound_request: 'bound' }
    if (url === '/api/github/binding') return Response.json({ ...body, session_id: 'root', environment_id: 'env',
      instance_id: 'tool', generation: 2, system_account: 'alice', needs_review: false, candidate_push_v1: true,
      check_recipe: 'just_check_v1' })
    if (url === '/api/github/check') await hold
    return Response.json({ ...body, recipe: 'just_check_v1', history: [], resource: {
      active: 2, sample: unknown ? null : sample,
      holder: { number: 46, kind: 'just_check_v1', elapsed_ms: 5000, uncertain: false },
      latest: { request_id: 'queued', wait_ms: 2500, elapsed_ms: null, ended: false },
    } })
  })
  const page = <TicketPreview {...trial} live={[online]} />
  const { rerender } = render(page)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  const push = await screen.findByText('查询推送记录')
  const check = screen.getByText('查询检查记录')
  fireEvent.click(push)
  await screen.findByText(/CPU 空闲 38%/)
  let release!: () => void
  hold = new Promise(resolve => { release = resolve })
  fireEvent.click(check)
  rerender(<TicketPreview {...trial} live={[{ ...online, status: 'offline', connection_generation: null }]} />)
  expect(screen.queryByText(/CPU 空闲/)).toBeNull()
  expect(screen.getByText(/设备重任务 1\/1/)).toBeTruthy()
  expect(screen.getByText(/等待 2 秒/)).toBeTruthy()
  expect(screen.getByText('本次尝试还没有推送记录。')).toBeTruthy()
  rerender(page)
  release()
  await screen.findByText('暂无检查记录')
  expect(screen.queryByText(/CPU 空闲/)).toBeNull()
  for (const live of [null, [{ ...online, status: 'revoked' as const }], [{ ...online, connection_generation: 3 }]]) {
    fireEvent.click(push)
    await screen.findByText(/CPU 空闲 38%/)
    rerender(<TicketPreview {...trial} live={live} />)
    expect(screen.queryByText(/CPU 空闲/)).toBeNull()
    rerender(page)
    expect(screen.queryByText(/CPU 空闲/)).toBeNull()
  }
  fireEvent.click(push)
  await screen.findByText(/CPU 空闲 38%/)
  unknown = true
  fireEvent.click(check)
  await screen.findByText('暂无检查记录')
  expect(screen.queryByText(/CPU 空闲/)).toBeNull()
  expect(screen.getAllByText(/设备资源未知/)).toHaveLength(2)
})

const developmentTrial = { repo, revision: 'trial', csrfToken: 'session', revalidate: async () => true, development: true, live: [online] }

test('development approval names the new root and file scope and recovers only by request', async () => {
  const requests: { action: string; request_id: string }[] = []
  const scope = { codex_version: '0.179.0', files: ['src/main.rs'] }
  const session = 'dev_' + 'b'.repeat(32)
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    if (url === '/api/github/ticket') return Response.json({ ...result(options), ticket_digest: 'a'.repeat(64) })
    const input = JSON.parse(String(options.body))
    requests.push(input)
    if (input.action === 'authorize_development') throw new Error('disconnected')
    return Response.json({ ...input, development_v1: scope, session_id: session, branch: 'feat/demo',
      environment_id: 'env', instance_id: 'codex-work', system_account: 'alice', generation: 2,
      directory: '/work/demo', base: 'c'.repeat(40), ...(input.action === 'inspect_development'
        ? { confirmation: 'confirm' }
        : { task_id: 'task', attempt_id: 'attempt', bound_request: input.request_id, needs_review: true }) })
  })
  render(<TicketPreview {...developmentTrial} />)
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  fireEvent.click(await screen.findByText('核对新开发会话'))
  await screen.findByText(session)
  expect(screen.getByText(requests[0]!.request_id)).toBeTruthy()
  expect(screen.getByText('src/main.rs')).toBeTruthy()
  expect(screen.getByText('Codex 0.179.0')).toBeTruthy()
  expect(screen.getByText('未授权，尚未启动')).toBeTruthy()
  fireEvent.click(screen.getByText('确认新会话和申请范围'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认新会话和申请范围')).toBeNull()
  fireEvent.click(screen.getByText('查询开发授权'))
  await screen.findByText('attempt')
  expect(screen.getByText('待核对，不能继续')).toBeTruthy()
  expect(screen.queryByText('查看候选差异')).toBeNull()
  expect(requests.map(r => r.action)).toEqual(['inspect_development', 'authorize_development', 'lookup_development'])
  expect(requests[1]).toMatchObject({ development_v1: scope, confirmation: 'confirm' })
  expect(new Set(requests.map(r => r.request_id)).size).toBe(1)
})

test('draft PR shows the approved version and recovers a lost creation by the original request only', async () => {
  const requests: Array<{ action: string; request_id: string }> = []
  const base = 'a'.repeat(40)
  const head = 'b'.repeat(40)
  const branch = 'feat/42-demo'
  const url = `https://github.com/${repo}/pull/73`
  vi.stubGlobal('fetch', async (path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const source = { ...input, base, branch, task_id: 'task', bound_request: 'bound', claim_request: 'claim', actor: 'tester' }
    if (path === '/api/github/binding') return Response.json({ ...source, directory: '/work', session_id: 'root',
      environment_id: 'linux', instance_id: 'tool', generation: 1, system_account: 'trial', needs_review: false,
      verified: true, effect: 'Comment', comment: 'agent: one', comment_id: '7', draft_pr: true })
    expect(path).toBe('/api/github/draft')
    requests.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const draft = { head, tree: 'c'.repeat(40), title: 'feat: 保留草稿', body: 'Spec: #3\nCloses #42' }
    return Response.json({ ...source, draft, original: requests[0]?.request_id,
      ...(input.action === 'inspect' ? { confirmation: 'once' } : { created: { number: 73, url } }) })
  })
  render(<TicketPreview sandbox binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('核对草稿 PR'))
  await screen.findByText(head)
  expect(screen.getByText(/Closes #42/)).toBeTruthy()
  const confirm = screen.getByText('确认创建草稿 PR')
  fireEvent.click(confirm)
  fireEvent.click(confirm)
  await screen.findByRole('alert')
  expect(screen.queryByText('核对草稿 PR')).toBeNull()
  fireEvent.click(screen.getByText('查询草稿 PR'))
  await screen.findByText(url)
  expect(screen.getByText('隔离 PR #73 · 创建时为草稿')).toBeTruthy()
  expect(screen.queryByText('确认创建草稿 PR')).toBeNull()
  expect(requests.map(r => r.action)).toEqual(['inspect', 'confirm', 'history'])
  expect(requests[1]?.request_id).toBe(requests[0]?.request_id)
  expect(requests[2]).toMatchObject({ draft: { original: requests[0]?.request_id } })
})

test('only the displayed patch is answered once and loss offers lookup without replay', async () => {
  const patch = { item: 'a'.repeat(32), path: 'src/main.rs', diff: '@@ -1 +1 @@\n-old\n+new\n', before: 'b'.repeat(64), after: 'd'.repeat(64) }
  const original = 'original_session_42'
  const answer = vi.fn()
  let revision = 1
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (input.action === 'run_patch') {
      answer(input)
      throw new Error('disconnected')
    }
    return Response.json({ ...input, development_v1: { codex_version: '0.179.0', files: [patch.path] },
      session_id: 'dev_' + 'b'.repeat(32), branch: 'feat/demo', environment_id: 'env', instance_id: 'codex-work',
      system_account: 'alice', generation: 2, directory: '/work/demo', base: 'c'.repeat(40),
      task_id: 'task', attempt_id: 'attempt', bound_request: original, needs_review: false,
      patches: { revision, phase: 'Waiting', pending: patch, receipts: [] } })
  })
  const { rerender } = render(<TicketPreview {...developmentTrial} patch />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.change(screen.getByLabelText('开发授权请求号'), { target: { value: original } })
  fireEvent.click(screen.getByText('查询开发授权'))
  await screen.findByRole('alert')
  expect(screen.queryByText('仅批准这次补丁')).toBeNull()
  revision = 3
  fireEvent.click(screen.getByText('查询开发授权'))
  await screen.findByText('仅批准这次补丁')
  rerender(<TicketPreview {...developmentTrial} patch live={[{ ...online, connection_generation: 3 }]} />)
  expect(screen.queryByText('仅批准这次补丁')).toBeNull()
  expect(screen.queryByText('拒绝这次补丁')).toBeNull()
  rerender(<TicketPreview {...developmentTrial} patch />)
  expect(screen.getByText('待核对，不能继续')).toBeTruthy()
  fireEvent.click(screen.getByText('查询开发授权'))
  const submit = await screen.findByText('仅批准这次补丁')
  expect(screen.getByText('受限工作树写入 · 等待本次审批')).toBeTruthy()
  expect(screen.getByText(/-old/).textContent).toBe(patch.diff)
  expect(screen.getByText('拒绝这次补丁')).toBeTruthy()
  fireEvent.click(submit)
  await screen.findByRole('alert')
  expect(answer).toHaveBeenCalledTimes(1)
  expect(answer).toHaveBeenCalledWith(expect.objectContaining({ request_id: original, patch: {
    revision: 3, task_id: 'task', attempt_id: 'attempt', answer: { patch, decision: 'once' },
  } }))
  expect(screen.queryByText('仅批准这次补丁')).toBeNull()
})

test('restricted worktree mode needs a fresh choice for this Codex session before launch', async () => {
  const original = 'original_session_42'
  const session = 'dev_' + 'c'.repeat(32)
  const requests: { action: string }[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    requests.push(input)
    return Response.json({ ...input, development_v1: { codex_version: '0.179.0', files: ['src/demo.py'] },
      session_id: session, branch: 'feat/demo', environment_id: 'env', instance_id: 'codex-work',
      system_account: 'alice', generation: 2, directory: '/work/demo', base: 'c'.repeat(40),
      task_id: 'task', attempt_id: 'attempt', bound_request: original, needs_review: false,
      patches: input.action === 'run_patch'
        ? { revision: 3, phase: 'Confirmed', pending: null, receipts: [], test_exit: 0 }
        : { revision: 1, phase: 'Waiting', pending: null, receipts: [] } })
  })
  const { rerender } = render(<TicketPreview {...developmentTrial} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.change(screen.getByLabelText('开发授权请求号'), { target: { value: original } })
  fireEvent.click(screen.getByText('查询开发授权'))
  await screen.findByRole('alert')
  expect(screen.queryByText('启动离线开发会话')).toBeNull()
  rerender(<TicketPreview {...developmentTrial} patch />)
  fireEvent.change(screen.getByLabelText('开发授权请求号'), { target: { value: original } })
  fireEvent.click(screen.getByText('查询开发授权'))
  const choice = () => screen.findByRole('checkbox', { name: /受限工作树写入.*Codex 0.179.0.*src\/demo.py/ })
  const launch = () => screen.getByRole<HTMLButtonElement>('button', { name: '启动离线开发会话' })
  const option = await choice()
  expect(screen.getByText('codex-work')).toBeTruthy()
  expect(screen.getByText(session)).toBeTruthy()
  expect(screen.getByText('已核准范围，尚未启动')).toBeTruthy()
  expect(launch().disabled).toBe(true)
  fireEvent.click(option)
  expect(launch().disabled).toBe(false)
  fireEvent.click(screen.getByText('查询开发授权'))
  const rechecked = await choice()
  expect(launch().disabled).toBe(true)
  fireEvent.click(rechecked)
  rerender(<TicketPreview {...developmentTrial} patch live={[{ ...online, status: 'offline', schedulable: false, connection_generation: null }]} />)
  expect(screen.queryByText('Codex 只读沙箱 · 逐次审批')).toBeNull()
  expect(screen.queryByRole('checkbox')).toBeNull()
  expect(screen.queryByText('启动离线开发会话')).toBeNull()
  rerender(<TicketPreview {...developmentTrial} patch />)
  expect(screen.getByText('待核对，不能继续')).toBeTruthy()
  expect(screen.getByDisplayValue(original)).toBeTruthy()

  // A response started before a realtime gap cannot restore the choice after reconnect.
  let release!: (current: boolean) => void
  const verification = new Promise<boolean>(resolve => { release = resolve })
  rerender(<TicketPreview {...developmentTrial} patch revalidate={() => verification} />)
  fireEvent.click(screen.getByText('查询开发授权'))
  rerender(<TicketPreview {...developmentTrial} patch live={null} />)
  rerender(<TicketPreview {...developmentTrial} patch />)
  release(true)
  await screen.findByText('待核对，不能继续')
  expect(screen.queryByText('启动离线开发会话')).toBeNull()
  fireEvent.click(screen.getByText('查询开发授权'))
  const refreshed = await choice()
  expect(launch().disabled).toBe(true)
  fireEvent.click(refreshed)
  fireEvent.click(launch())
  await screen.findByText('受限工作树写入 · 本轮已结束')
  expect(screen.getByText(/退出码 0/)).toBeTruthy()
  expect(screen.queryByText('启动离线开发会话')).toBeNull()
  expect(requests.map(r => r.action)).toEqual([...Array(5).fill('lookup_development'), 'run_patch'])
  expect(requests[5]).toMatchObject({ request_id: original, patch: { task_id: 'task', attempt_id: 'attempt', revision: 1 } })
})

test.each(['ended', 'interrupted', 'skipped', 'reply'])('review requires selecting the probed read-only instance and only looks up the original after response loss (%s)', async result => {
  const entry = { request_id: 'check', phase: 'Confirmed', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64),
    report: { result: 'finished', started_ms: 1, elapsed_ms: 2, exit_code: 0,
      summary: { suites: [], first_failure: null, incomplete: false } } }
  let outcome: string | undefined
  let rerun = false
  const actions: { action: string; request_id: string }[] = []
  vi.stubGlobal('fetch', async (path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (path.endsWith('/binding')) return Response.json({ ...input, task_id: 'task', bound_request: 'bound',
      session_id: 'root', environment_id: 'linux', instance_id: 'tool', system_account: 'trial', directory: '/work',
      generation: 1, branch: 'demo', base: 'd'.repeat(40), needs_review: false, check_recipe: 'just_check_v1' })
    if (path.endsWith('/check')) return Response.json({ ...input, history: rerun ? [entry, { ...entry, request_id: 'repeat' }] : [entry], can_run: true, recipe: 'just_check_v1',
      proof_drafts: true, proof_publication: true, review_v1: true, review_available: !rerun })
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    return Response.json({ ...input, bound_request: 'bound', operation: actions[0]?.request_id,
      check_request: entry.request_id, head: entry.head, tree: entry.tree, manifest: entry.manifest,
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' },
      ...(input.action === 'inspect' ? { prompt: 'AC01 差异和证据', confirmation: 'once' } : { outcome, completed: rerun, current_check: rerun ? 'repeat' : 'check' }) })
  })
  render(<TicketPreview sandbox binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  fireEvent.click(await screen.findByText('查询检查记录'))
  fireEvent.click(await screen.findByText('探测只读审核实例'))
  await screen.findByText('AC01 差异和证据')
  expect(screen.getByText('查询发布记录')).toBeTruthy()
  const send = screen.getByRole('button', { name: '确认发起一次审核' }) as HTMLButtonElement
  expect(send.disabled).toBe(true)
  fireEvent.click(screen.getByRole('radio', { name: /codex-audit/ }))
  fireEvent.click(screen.getByRole('checkbox', { name: /已核对审核输入/ }))
  fireEvent.click(send)
  fireEvent.click(send)
  await screen.findByRole('alert')
  expect(screen.queryByText('探测只读审核实例')).toBeNull()
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/审核结果待核对/)
  expect(actions.map(a => a.action)).toEqual(['inspect', 'confirm', 'history'])
  expect(actions[1]).toMatchObject({ request_id: actions[0]?.request_id, confirmation: 'once', review: { instance_id: 'codex-audit' } })
  expect(actions[2]).toMatchObject({ review: { original: actions[0]?.request_id } })
  if (result !== 'reply') {
    outcome = result
    fireEvent.click(screen.getByText('查询审核请求'))
    await screen.findByText(result === 'ended' ? /已核实执行结束，审核结果仍待核对/ :
      result === 'interrupted' ? /本次审核已中止，没有可用结论/ : /本次审核已中止，未派发到审核实例/)
    expect(actions.map(a => a.action)).toEqual(['inspect', 'confirm', 'history', 'history'])
    expect(screen.queryByText('确认发起一次审核')).toBeNull()
    return
  }
  for (const repeated of [false, true]) {
    rerun = repeated
    fireEvent.click(screen.getByText('查询检查记录'))
    await screen.findByText('独立审核')
    expect(screen.getByText('发布验收证据')).toBeTruthy()
    expect(screen.getByText('查询发布记录')).toBeTruthy()
    expect(screen.getByText('查询审核请求')).toBeTruthy()
  }
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText('原审核检查 check')
  await screen.findByText('历史审核 · 检查已重跑，原回复不适用于当前检查。')
  expect(screen.queryByText('探测只读审核实例')).toBeNull()
  expect(actions).toHaveLength(4)
  expect(actions[3]).toMatchObject({ action: 'history', review: { check_request: 'repeat' } })
})

test('creating a task worktree needs a separate approval and never resends after a lost response', async () => {
  const requests: string[] = []
  vi.stubGlobal('fetch', async (url: string, options: RequestInit) => {
    if (url === '/api/github/ticket') return Response.json({ ...result(options), ticket_digest: 'b'.repeat(64) })
    const input = JSON.parse(String(options.body))
    requests.push(input.action)
    if (input.action === 'create_worktree') throw new Error('disconnected')
    return Response.json({ ...input, session_id: 'dev_' + 'a'.repeat(32), environment_id: 'linux',
      instance_id: 'tool', system_account: 'test', directory: '/project/clowder-99-1234',
      branch: 'clowder-99-1234', base: 'b'.repeat(40), generation: 3,
      source: { branch: 'baseline', directory: '/project/work' },
      ...(input.action === 'inspect_creation' ? { confirmation: 'preview' }
        : { task_id: 'abc', attempt_id: 'first', bound_request: 'lost', creation: 'partial', observed: { directory: true, metadata: true, branch: false }, needs_review: true }) })
  })
  render(<TicketPreview creation sandbox repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  lookup('42')
  fireEvent.click(await screen.findByText('进入确认页'))
  fireEvent.click(await screen.findByText('预览任务工作树'))
  await screen.findByText('/project/clowder-99-1234')
  expect(requests).toEqual(['inspect_creation'])
  fireEvent.click(screen.getByText('确认创建分支和工作树'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认创建分支和工作树')).toBeNull()
  fireEvent.click(screen.getByText('核对创建结果'))
  await screen.findByText(/可能只完成了一部分/)
  await screen.findByText('目录存在，元数据目录存在，未见指向基线的新分支')
  expect(screen.queryByText('查看候选差异')).toBeNull()
  expect(requests).toEqual(['inspect_creation', 'create_worktree', 'lookup_creation'])
})

test('a development batch requires every selected action and a lost reply is only queried', async () => {
  const actions = { number: 42, create: 'clowder-99-582', assign: 'worker', add: 'in-progress', remove: 'ready-for-agent', comment: 'agent: Clowder/demo' }
  const fetch = vi.fn(async (_url: string, options: RequestInit) => {
    const request = JSON.parse(String(options.body))
    if (request.action === 'start_batch') throw new Error('disconnected')
    const batch = request.action === 'batch_status' ? null : {
      slots: 1, confirmation: 'once', actor_id: '17', base: 'a'.repeat(40), source: '/project/demo',
      environment: 'linux', account: 'user', instance: 'tool',
      items: [{ actions, number: 42, issue_id: '582', title: '保留草稿', directory: '/project/clowder-99-582',
        acceptance: ['保存输入'], constraints: '仅本机', files: ['src/main.rs'], dependencies: [], session: 'dev_42' }],
    }
    return Response.json({ ...request, batch })
  })
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview batch={[42, 43]} repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByLabelText('#42'))
  fireEvent.click(screen.getByText('核对批次'))
  const start = await screen.findByRole('button', { name: '确认启动批次' })
  const checks = screen.getAllByRole('checkbox')
  expect(checks).toHaveLength(5)
  for (const check of checks) {
    expect(start.hasAttribute('disabled')).toBe(true)
    fireEvent.click(check)
  }
  fireEvent.click(start)
  await screen.findByRole('alert')
  expect(screen.queryByText('确认启动批次')).toBeNull()
  fireEvent.click(screen.getByText('查询批次'))
  await screen.findByText('尚无批次。')
  const calls = fetch.mock.calls.map(([, options]) => JSON.parse(String(options.body)))
  expect(calls.map(c => c.action)).toEqual(['inspect_batch', 'start_batch', 'batch_status'])
  expect(calls[0].approvals).toEqual({ slots: 1, numbers: [42] })
  expect(calls[1]).toMatchObject({ confirmation: 'once', request_id: calls[0].request_id, approvals: { slots: 1, actions: [actions] } })
})

test('batch controls use the observed revision and require a new query after a lost reply', async () => {
  const fetch = vi.fn(async (_url: string, options: RequestInit) => {
    const request = JSON.parse(String(options.body))
    if (request.action === 'resume_batch') throw new Error('disconnected')
    const paused = request.action === 'pause_batch' || fetch.mock.calls.length > 3
    const batch = {
      id: 'selected', slots: 1, used: 1, control: { paused, enabled: true, revision: paused ? 5 : 4 },
      items: [42, 43].map(number => ({
        number, stage: number === 42 ? 'running' : 'queued', reason: number === 42 ? '正在创建工作树' : '等待开发名额', occupied: number === 42,
        branch: 'feat/' + number, task: 'task-' + number, request: 'req-' + number, revision: 2, attempt: 'one',
      })),
    }
    return Response.json({ ...request, batch })
  })
  vi.stubGlobal('fetch', fetch)
  render(<TicketPreview batch={[42, 43]} repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询批次'))
  fireEvent.click(await screen.findByRole('button', { name: '暂停领取' }))
  const resume = await screen.findByRole('button', { name: '恢复领取' })
  expect(screen.getByText('正在创建工作树')).toBeTruthy()
  fireEvent.click(resume)
  await screen.findByRole('alert')
  expect(screen.queryByRole('button', { name: '恢复领取' })).toBeNull()
  const calls = fetch.mock.calls.map(([, options]) => JSON.parse(String(options.body)))
  expect(calls.map(c => c.action)).toEqual(['batch_status', 'batch_status', 'pause_batch', 'batch_status', 'resume_batch'])
  expect(calls[2].approvals).toEqual({ id: 'selected', revision: 4 })
  expect(calls[4].approvals).toEqual({ id: 'selected', revision: 5 })
})

test('review verdict previews every disposition and never submits an approval or retries a lost write', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'source', manifest: 'manifest' }
  const actions: { action: string; request_id: string }[] = []
  const finding = { axis: 'quality', severity: 'BLOCKER', position: 'lib.rs:1', problem: '写入重复', basis: 'AC02', suggestion: '查原号' }
  vi.stubGlobal('fetch', async (_path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const preview = input.action === 'inspect'
    return Response.json({ ...input, ...check, request_id: input.request_id,
      bound_request: 'bound', operation: 'review', check_request: 'check', current_check: 'check',
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' },
      completed: true, round: 2, proof_request: 'proof', publication: 'published',
      assessment: { spec: 'PASS', quality: 'FAIL', findings: [finding] },
      status: preview ? 'preview' : actions.length === 1 ? 'draft' : 'unknown',
      ...(preview && { confirmation: 'once', verdict: { operation: input.request_id, rows: input.review.dispositions,
        open: [1], body: '示例正文', pull: { number: 73 } } }) })
  })
  render(<ReviewRequest repo={repo} number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/第 2 轮 · 复审/)
  expect(screen.getByText(/写入重复/)).toBeTruthy()
  const preview = screen.getByText('预览评审正文') as HTMLButtonElement
  expect(preview.disabled).toBe(true)
  fireEvent.change(screen.getByLabelText('处理 1'), { target: { value: '暂不修改' } })
  fireEvent.change(screen.getByLabelText('理由 1'), { target: { value: '交回修订' } })
  fireEvent.click(preview)
  await screen.findByText('示例正文')
  const save = screen.getByText('确认保存本轮结论') as HTMLButtonElement
  expect(save.disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(save)
  fireEvent.click(save)
  await screen.findByRole('alert')
  expect(screen.queryByText('确认保存本轮结论')).toBeNull()
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/正文写入待核对/)
  expect(actions.map(a => a.action)).toEqual(['history', 'inspect', 'confirm', 'history'])
  expect(actions[2]).toMatchObject({ request_id: actions[1]?.request_id, confirmation: 'once',
    review: { original: 'review', dispositions: [{ action: '暂不修改', reason: '交回修订' }] } })
})

test('review delivery binds the selected findings to the original root and only looks up a lost confirmation', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'source', manifest: 'manifest' }
  const root = { attempt_id: 'attempt', session_id: 'root', environment_id: 'work', instance_id: 'codex-work' }
  const finding = { axis: 'quality', severity: 'BLOCKER', position: 'lib.rs:1', basis: 'AC02', suggestion: '查原号' }
  const requests: { action: string; request_id: string; review: { delivery?: unknown } }[] = []
  let session = 'other'
  let operation = ''
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    requests.push(input)
    const common = { ...check, ...input, bound_request: 'bound', operation: 'review', check_request: 'check',
      current_check: 'check', completed: true, round: 1, proof_request: 'proof', publication: 'published',
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' } }
    if (!input.review.delivery) return Response.json({ ...common, status: 'saved', review_delivery_v1: true,
      assessment: { spec: 'PASS', quality: 'FAIL', findings: ['重复', '漏报'].map(problem => ({ ...finding, problem })) },
      verdict: { operation: 'save', rows: [], pull: { number: 73 } } })
    if (input.action === 'confirm') throw new Error('lost')
    if (input.action === 'inspect') operation = input.request_id
    return Response.json({ ...common, delivery: { ...root, operation, attempt_id: 'attempt',
      selected: [2], text: '第 1 轮 · 漏报', session_id: session },
      ...(input.action === 'inspect' ? { status: 'preview', confirmation: 'once' } : { status: 'delivered' }) })
  })
  render(<ReviewRequest repo={repo} number={42} task="task" revision="trial" bound="bound" check={check}
    implementation={root} canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  const preview = await screen.findByText('预览送回内容') as HTMLButtonElement
  expect(preview.disabled).toBe(true)
  fireEvent.click(screen.getByLabelText(/送回发现 2/))
  fireEvent.click(preview)
  await screen.findByRole('alert')
  expect(screen.queryByText('确认送回原实现会话')).toBeNull()
  session = 'root'
  fireEvent.click(preview)
  await screen.findByText('第 1 轮 · 漏报')
  const confirm = screen.getByText('确认送回原实现会话') as HTMLButtonElement
  expect(confirm.disabled).toBe(true)
  fireEvent.click(screen.getByLabelText(/已核对原实现会话/))
  fireEvent.click(confirm)
  fireEvent.click(confirm)
  await screen.findByText(/投递结果待核对/)
  expect(screen.queryByText('确认送回原实现会话')).toBeNull()
  fireEvent.click(screen.getByText('查询原投递'))
  await screen.findByText(/已送达原实现会话/)
  expect(screen.queryByText('预览送回内容')).toBeNull()
  expect(requests.map(r => r.action)).toEqual(['history', 'inspect', 'inspect', 'confirm', 'history'])
  expect(requests[3]).toMatchObject({ request_id: operation, confirmation: 'once',
    review: { original: 'review', delivery: { selected: [2] } } })
  expect(requests[4]?.review.delivery).toEqual({ original: operation })
})

test.each(['before check', 'after check', 'same head'])('review history keeps the old dispositions and delivery read-only (%s)', async stage => {
  const sameHead = stage === 'same head'
  const check = { request_id: 'first', head: 'a'.repeat(40), tree: 'b'.repeat(40), manifest: 'c'.repeat(64),
    phase: 'Confirmed', report: { result: 'finished', started_ms: 1, elapsed_ms: 2, exit_code: 0,
      summary: { suites: [], first_failure: null, incomplete: false } } }
  const latest = { ...check, request_id: 'latest', head: sameHead ? check.head : 'd'.repeat(40) }
  const history = stage === 'before check' ? [check] : [check, latest]
  const current = history.at(-1)!.request_id
  let stale = false
  const root = { attempt_id: 'attempt', session_id: 'root', environment_id: 'work', instance_id: 'codex-work' }
  const fetch = vi.fn(async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (_url.endsWith('/check')) return Response.json({ ...input, recipe: 'just_check_v1', history, can_run: true,
      proof_drafts: true, proof_publication: true, review_v1: true, review_available: false,
      review_history: sameHead ? [] : [{ operation: 'review', round: 1, check: 'first' }] })
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review', check_request: 'first',
      current_check: stale ? 'other' : current, completed: true, round: 1, proof_request: 'proof', publication: 'published',
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' },
      status: input.review.delivery ? 'delivered' : 'historical', review_delivery_v1: true, delivery_operation: 'original',
      delivery: input.review.delivery && { ...root, operation: 'original', selected: [1], text: '本轮原文' },
      assessment: { spec: 'PASS', quality: 'FAIL', findings: [{ axis: 'spec', severity: 'BLOCKER', problem: '旧发现' }] },
      verdict: { operation: 'save', rows: [{ action: '暂不修改', reason: '等待修订' }], pull: { number: 73 } } })
  })
  vi.stubGlobal('fetch', fetch)
  render(<ProjectChecks repo={repo} number={42} task="task" revision="trial" bound="bound"
    implementation={root} review={false} onCheck={() => {}} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询检查记录'))
  fireEvent.click(await screen.findByText(sameHead ? '查询审核请求' : /查看第 1 轮历史审核/))
  await screen.findByText(/等待修订/)
  expect(screen.getByText('投递号 original')).toBeTruthy()
  expect(screen.queryByText('预览送回内容')).toBeNull()
  if (!sameHead) expect(JSON.parse(String(fetch.mock.calls[1]?.[1].body))).toMatchObject({
    action: 'history', review: { original: 'review', check_request: 'first' } })
  if (stage === 'before check') {
    expect(screen.queryByText('查询审核请求')).toBeNull()
    stale = true
    fireEvent.click(screen.getByText('查询原投递'))
    await screen.findByText(/投递结果待核对/)
    expect(screen.queryByText('本轮原文')).toBeNull()
    stale = false
  }
  fireEvent.click(screen.getByText('查询原投递'))
  await screen.findByText(/已送达原实现会话/)
  expect(screen.getByText('本轮原文')).toBeTruthy()
  expect(screen.queryByText(/请在原工作树修订/)).toBeNull()
  expect(screen.getByText(/历史投递/)).toBeTruthy()
  expect(JSON.parse(String(fetch.mock.calls.at(-1)?.[1].body))).toMatchObject({
    action: 'history', review: { original: 'review', check_request: 'first', delivery: { original: 'original' } } })
})

test('review dispositions survive a refused preview only for the same round and evidence', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'source', manifest: 'manifest' }
  const issue = { axis: 'quality', severity: 'NITPICK', position: 'app:1', basis: 'AC01', suggestion: '精简' }
  let proof = 'first'
  let round = 1
  vi.stubGlobal('fetch', async (_path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    if (input.action === 'inspect') return Response.json({ error: 'unverified' }, { status: 409 })
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review',
      check_request: 'check', current_check: 'check', completed: true, round, proof_request: proof,
      publication: 'published', status: 'draft',
      target: { environment_id: 'remote', instance_id: 'codex-audit', system_account: 'tester' },
      assessment: { spec: 'PASS', quality: 'PASS', findings: ['措辞', '格式'].map(problem => ({ ...issue, problem })) } })
  })
  render(<ReviewRequest repo={repo} number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  const lookup = () => fireEvent.click(screen.getByText('查询审核请求'))
  const edit = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } })
  await act(async () => { lookup() })
  await screen.findByText('证据修订 first')
  edit('处理 1', '暂不修改')
  edit('理由 1', '保留原措辞')
  edit('处理 2', '拒绝')
  edit('理由 2', '无'.repeat(257))
  fireEvent.click(screen.getByText('预览评审正文'))
  await screen.findByRole('alert')
  expect(screen.getByDisplayValue('保留原措辞')).toBeTruthy()
  expect(screen.getByDisplayValue('无'.repeat(257))).toBeTruthy()
  edit('理由 2', '原格式便于阅读')
  await act(async () => { lookup() })
  await screen.findByDisplayValue('原格式便于阅读')
  proof = 'second'
  await act(async () => { lookup() })
  await screen.findByText('证据修订 second')
  expect(screen.queryByDisplayValue('保留原措辞')).toBeNull()
  edit('理由 1', '新的处理')
  round++
  await act(async () => { lookup() })
  await screen.findByText(/第 2 轮 · 复审/)
  expect(screen.queryByDisplayValue('新的处理')).toBeNull()
})

test('Ready needs a new confirmation and only reads the original operation after a lost response', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'tree', manifest: 'manifest' }
  const actions: { action: string; request_id: string }[] = []
  const ci = { target: { base_sha: 'base', branch: 'feat/42-demo' }, merge_tree: 'tree',
    checks: [{ workflow: 'ci', job: 'check', result: 'failure', run: 17, attempt: 1 }] }
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const inspect = input.action === 'inspect'
    const pass = inspect && actions.length === 3
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review',
      check_request: 'check', current_check: 'check', completed: true, round: 1,
      target: { environment_id: 'remote', instance_id: 'audit', system_account: 'tester' },
      proof_request: 'proof', publication: 'published', status: 'saved', passed: true,
      assessment: { spec: 'PASS', quality: 'PASS', findings: [] },
      verdict: { operation: 'edit', pull: { number: 73 }, rows: [], open: [], body: '评审' },
      ready_pr: true,
      ...(inspect && { ready: { operation: input.request_id, status: pass ? 'preview' : 'blocked',
        ci, actor: 'worker', comment: { url: 'https://github.com/demo/client/pull/73#issuecomment-7', body: '验收报告', attachments: [] } } }),
      ...(pass && { confirmation: 'once' }),
      ...(!inspect && actions.length > 1 && { ready: { operation: actions[2]?.request_id, status: 'unknown' } }) })
  })
  render(<ReviewRequest repo="demo/client" number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  const inspect = async () => fireEvent.click(await screen.findByText('核对转 Ready 条件'))
  await inspect()
  expect((await screen.findByRole('link', { name: /ci .*check/ })).getAttribute('href')).toBe('https://github.com/demo/client/actions/runs/17/attempts/1')
  expect(screen.queryByText('确认转为 Ready')).toBeNull()
  ci.checks[0]!.result = 'success'
  ci.checks.push({ workflow: 'pr-title', job: 'title', result: 'success', run: 18, attempt: 1 })
  await inspect()
  const send = await screen.findByText('确认转为 Ready') as HTMLButtonElement
  expect(send.disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(send)
  fireEvent.click(send)
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/转 Ready 待核对/)
  expect(actions.map(a => a.action)).toEqual(['history', 'inspect', 'inspect', 'confirm', 'history'])
  expect(actions[3]).toMatchObject({ request_id: actions[2]?.request_id, confirmation: 'once',
    review: { original: 'review', ready: 'edit' } })
  expect(screen.queryByText('确认转为 Ready')).toBeNull()
})

test('ticket acceptance confirms each AC and recovers a partial write without replaying the comment', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'tree', manifest: 'manifest' }
  const actions: { action: string; request_id: string }[] = []
  const rows = Array.from({ length: 10 }, (_, i) => ({
    id: String(i + 1).padStart(64, '0'),
    criterion: `- [ ] AC${String(i + 1).padStart(2, '0')} ${'切回对话后，保留原文。'.repeat(27)}`,
    actual: '保留原文', evidence: `截图 ${i + 1}`,
  }))
  expect(new TextEncoder().encode(rows[0]!.criterion)).toHaveLength(902)
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const inspect = input.action === 'inspect'
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review',
      check_request: 'check', current_check: 'check', completed: true, round: 1,
      target: { environment_id: 'remote', instance_id: 'audit', system_account: 'tester' },
      proof_request: 'proof', publication: 'published', status: 'saved', passed: true,
      assessment: { spec: 'PASS', quality: 'PASS', findings: [] },
      verdict: { operation: 'edit', pull: { number: 73 }, rows: [], open: [], body: '评审' },
      ready_pr: true, ready: { operation: 'ready', status: 'ready', actor: 'worker',
        ci: { target: { base_sha: 'base', branch: 'feat/42-demo' }, merge_tree: 'tree', checks: [] },
        comment: { url: 'report', body: '验收报告', attachments: [] } },
      ...(inspect && { confirmation: 'once' }),
      acceptance: { status: inspect ? 'preview' : actions.length > 1 ? 'partial' : 'available',
        steps: actions.length > 1 && !inspect ? [{ operation: actions[1]?.request_id, action: 'comment', confirmed: true }] : [],
        ...(inspect && { operation: input.request_id, rows, comment: '证据链接' }) } })
  })
  render(<ReviewRequest repo="demo/client" number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  fireEvent.click(await screen.findByText('预览本票验收'))
  const submit = await screen.findByText('确认回写本票') as HTMLButtonElement
  expect(screen.getByText(/截图 2/)).toBeTruthy()
  const boxes = screen.getAllByRole('checkbox')
  expect(boxes).toHaveLength(11)
  expect(screen.getByText(/AC10 切回对话后/)).toBeTruthy()
  for (const box of [...boxes].reverse()) if (box !== boxes[1]) fireEvent.click(box)
  expect(submit.disabled).toBe(true)
  fireEvent.click(boxes[1]!)
  fireEvent.click(submit)
  fireEvent.click(submit)
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/证据评论 · 已核实/)
  expect(actions.map(a => a.action)).toEqual(['history', 'inspect', 'confirm', 'history'])
  expect(new TextEncoder().encode(JSON.stringify(actions[2])).length).toBeLessThan(8192)
  expect(actions[2]).toMatchObject({ request_id: actions[1]?.request_id, confirmation: 'once',
    review: { original: 'review', acceptance: { ready: 'ready', approved: rows.map(r => r.id) } } })
  expect(screen.queryByText('确认回写本票')).toBeNull()
})

test('squash merge requires a new confirmation and recovers failed main CI without another write', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'tree', manifest: 'manifest' }
  const actions: { action: string; request_id: string }[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const inspect = input.action === 'inspect'
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review',
      check_request: 'check', current_check: 'check', completed: true, round: 1,
      target: { environment_id: 'remote', instance_id: 'audit', system_account: 'tester' },
      proof_request: 'proof', publication: 'published', status: 'saved', passed: true,
      assessment: { spec: 'PASS', quality: 'PASS', findings: [] },
      verdict: { operation: 'edit', pull: { number: 73 }, rows: [], open: [], body: '评审' },
      ready_pr: true, ready: { operation: 'ready', status: 'ready', actor: 'worker',
        ci: { target: { base_sha: 'base', branch: 'feat/42-demo' }, merge_tree: 'tree', checks: [] },
        comment: { url: 'report', body: '验收报告', attachments: [] } },
      acceptance: { status: 'complete', steps: ['comment', 'check', 'release'].map(action => ({ action, operation: action, confirmed: true })) },
      ...(inspect && { confirmation: 'once' }),
      squash: inspect ? { operation: input.request_id, status: 'preview' }
        : actions.length === 1 ? { status: 'available' }
        : { status: 'merged', operation: actions[1]?.request_id, sha: 'merged', tree: 'tree', ticket: 'closed', ci: { result: 'failure', run: 10, attempt: 1 } } })
  })
  render(<ReviewRequest repo="demo/client" number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  fireEvent.click(await screen.findByText('核对压缩合并条件'))
  const submit = await screen.findByText('确认压缩合并') as HTMLButtonElement
  expect(submit.disabled).toBe(true)
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(submit)
  fireEvent.click(submit)
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/主干 CI · failure/)
  expect(screen.getByText(/已合入，后续检查未通过/)).toBeTruthy()
  expect(screen.queryByText(/尚未合并|确认压缩合并|交付完成/)).toBeNull()
  expect(actions.map(a => a.action)).toEqual(['history', 'inspect', 'confirm', 'history'])
  expect(actions[2]).toMatchObject({ request_id: actions[1]?.request_id, confirmation: 'once',
    review: { original: 'review', squash: 'ready' } })
})

test.each(['partial', 'pending report'])('handoff asks for each effect and preserves lookup after %s', async mode => {
  const requests: { action: string; request_id: string }[] = []
  const head = 'b'.repeat(40)
  vi.stubGlobal('fetch', async (path: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    const source = { ...input, base: 'a'.repeat(40), branch: 'feat/42-demo', task_id: 'task',
      bound_request: 'bound', claim_request: 'claim', actor: 'tester' }
    if (path === '/api/github/binding') return Response.json({ ...source, directory: '/work', session_id: 'root',
      environment_id: 'linux', instance_id: 'tool', generation: 1, system_account: 'trial', needs_review: false,
      verified: true, effect: 'Comment', comment: 'agent: one', comment_id: '7', handoff: true, reports: true, check_recipe: 'just_check_v1' })
    expect(path).toBe('/api/github/handoff')
    requests.push(input)
    if (input.action === 'confirm' && mode === 'pending report') return new Response(null, { status: 409 })
    return Response.json({ ...source, head, original: requests[0]?.request_id,
      comment: `branch: feat/42-demo\nhead: ${head}\ndone: AC01\nleft: AC02\nblockers: 无\ncheck: 未运行`,
      ...(input.action === 'inspect' ? { confirmation: 'once' } :
        { verified: false, labels: ['in-progress'], assignees: ['tester'], comment_id: 45 }) })
  })
  render(<TicketPreview sandbox binding repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('查询绑定'))
  for (const [name, value] of [['已完成', 'AC01'], ['剩余项', 'AC02'], ['阻塞与踩坑', '无']] as const) {
    fireEvent.change(await screen.findByLabelText(name), { target: { value } })
  }
  expect(screen.getByText('核对候选版本')).toBeTruthy()
  fireEvent.click(screen.getByText('登记范围外问题'))
  expect(screen.getByText('核对登记内容')).toBeTruthy()
  fireEvent.click(screen.getByText('预览交接'))
  const send = await screen.findByText('确认交接')
  expect(send.closest('button')?.disabled).toBe(true)
  for (const box of screen.getAllByRole('checkbox')) fireEvent.click(box)
  fireEvent.click(send)
  fireEvent.click(send)
  await screen.findByText(/交接待核对/)
  expect(screen.queryByText('预览交接')).toBeNull()
  expect(screen.queryByText('核对候选版本')).toBeNull()
  expect(screen.getByText('查询检查记录')).toBeTruthy()
  expect(screen.queryByText('核对登记内容')).toBeNull()
  if (mode === 'pending report') {
    expect(screen.getByRole('alert').textContent).toContain('查询绑定')
    fireEvent.click(screen.getByText('查询绑定'))
    expect(await screen.findByText('查询登记结果')).toBeTruthy()
    expect(requests.map(r => r.action)).toEqual(['inspect', 'confirm'])
    return
  }
  fireEvent.click(screen.getByText('查询交接'))
  await screen.findByText(/交接待核对/)
  expect(requests.map(r => r.action)).toEqual(['inspect', 'confirm', 'history'])
  expect(requests[2]).toMatchObject({ handoff: { original: requests[0]?.request_id } })
})

test('worktree release shows the exact delivery and loses write authority after a disconnect', async () => {
  const requests: string[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    requests.push(input.action)
    if (input.action === 'release_worktree') throw new Error('lost')
    return Response.json({ ...input, session_id: 'dev_' + 'a'.repeat(32), environment_id: 'linux',
      instance_id: 'tool', system_account: 'test', directory: '/project/clowder-99-1234',
      branch: 'clowder-99-1234', base: 'a'.repeat(40), generation: 3,
      task_id: 'abc', attempt_id: 'first', bound_request: 'created',
      release: requests.length === 1 ? { status: 'ready', bytes: 125, confirmation: 'confirm', pull: 73,
        sha: 'c'.repeat(40), head: 'b'.repeat(40), tree: 'd'.repeat(40) } : { status: 'unknown' } })
  })
  render(<TicketPreview creation release sandbox repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.change(screen.getByLabelText('票号'), { target: { value: '42' } })
  fireEvent.click(screen.getByText('核对回收条件'))
  await screen.findByText('125 字节')
  expect(screen.getByText('c'.repeat(40))).toBeTruthy()
  expect(requests).toEqual(['inspect_release'])
  fireEvent.click(screen.getByText('确认移除此工作树'))
  await screen.findByRole('alert')
  expect(screen.queryByText('确认移除此工作树')).toBeNull()
  fireEvent.click(screen.getByText('核对回收条件'))
  await screen.findByText(/回收结果待核对/)
  expect(requests).toEqual(['inspect_release', 'release_worktree', 'inspect_release'])
})

test('spec acceptance needs a separate approval for each AC and only queries a lost receipt', async () => {
  const check = { request_id: 'check', head: 'candidate', tree: 'tree', manifest: 'manifest' }
  const actions: { action: string; request_id: string }[] = []
  const rows = ['a', 'b'].map((letter, i) => ({ id: letter.repeat(64), criterion: `- [ ] AC0${i + 1} 编辑` }))
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input)
    if (input.action === 'confirm') throw new Error('lost')
    const inspect = input.action === 'inspect'
    return Response.json({ ...check, ...input, bound_request: 'bound', operation: 'review',
      check_request: 'check', current_check: 'check', completed: true, round: 1,
      target: { environment_id: 'remote', instance_id: 'audit', system_account: 'tester' },
      proof_request: 'proof', publication: 'published', status: 'saved', passed: true,
      assessment: { spec: 'PASS', quality: 'PASS', findings: [] },
      verdict: { operation: 'edit', pull: { number: 73 }, rows: [], open: [], body: '评审' },
      ready: { operation: 'ready', status: 'ready', actor: 'worker' },
      squash: { operation: 'merged', status: 'merged', sha: 'commit', tree: 'tree', ticket: 'closed', ci: { result: 'success' } },
      ...(inspect && { confirmation: 'once' }),
      spec: { number: 3, steps: [], ...(inspect ? { operation: input.request_id, status: 'preview', rows, comment: '验收评论',
        children: [42, 43].map((number, i) => ({ number, ac: i + 1, state: 'closed',
          delivery: { rows: [{ criterion: '保存', actual: '恢复', evidence: '实测' }], sha: 'merge', report: 'report' } })) }
        : { status: actions.length === 1 ? 'available' : 'unknown' }) } })
  })
  render(<ReviewRequest repo="demo/client" number={42} task="task" revision="trial" bound="bound" check={check}
    canReview={false} csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查询审核请求'))
  fireEvent.click(await screen.findByText('核对父规格'))
  const submit = await screen.findByText('确认验收并关闭父规格') as HTMLButtonElement
  expect(screen.getAllByText(/实测/)).toHaveLength(2)
  const boxes = screen.getAllByRole('checkbox')
  fireEvent.click(boxes[0]!)
  fireEvent.click(boxes[2]!)
  expect(submit.disabled).toBe(true)
  fireEvent.click(boxes[1]!)
  fireEvent.click(submit)
  fireEvent.click(submit)
  await screen.findByRole('alert')
  fireEvent.click(screen.getByText('查询审核请求'))
  await screen.findByText(/父规格验收待核对/)
  expect(screen.queryByText('核对父规格')).toBeNull()
  expect(actions.map(a => a.action)).toEqual(['history', 'inspect', 'confirm', 'history'])
  expect(actions[2]).toMatchObject({ request_id: actions[1]?.request_id, confirmation: 'once',
    review: { original: 'review', spec: { merge: 'merged', approved: rows.map(r => r.id) } } })
})

test('批次汇总占用与待办，开关已被其他端切换时只刷新', async () => {
  const actions: string[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input.action)
    const paused = actions.length > 1
    const batch = {
      id: 'selected', slots: 2, used: 2, control: { paused, enabled: true, revision: paused ? 1 : 0 },
      items: ['rework', 'running', 'queued'].map((stage, i) => ({
        number: i + 42, stage, reason: ['返修中，保留原绑定', '正在创建工作树', '等待开发名额'][i],
        occupied: i < 2, task: 'task-' + i, request: 'req-' + i, revision: 2, attempt: 'first', branch: 'feat/' + i,
      })),
    }
    return Response.json({ ...input, batch })
  })
  const trial = { batch: [42, 43, 44], repo, revision: 'trial', csrfToken: 'session', revalidate: async () => true }
  const { rerender } = render(<TicketPreview {...trial} live={[online]} />)
  fireEvent.click(screen.getByText('查询批次'))
  await screen.findByText('运行中 1')
  expect(screen.getByText('排队 1')).toBeTruthy()
  expect(screen.getByText('返修 1')).toBeTruthy()
  expect(screen.getByText('待本人动作 1')).toBeTruthy()
  fireEvent.click(screen.getByText('暂停领取'))
  await screen.findByText('恢复领取')
  expect(actions).toEqual(['batch_status', 'batch_status'])
  rerender(<TicketPreview {...trial} live={[{ ...online, connection_generation: 3 }]} />)
  expect(screen.queryByText('恢复领取')).toBeNull()
  fireEvent.click(screen.getByText('查询批次'))
  await screen.findByText('恢复领取')
  fireEvent(window, new Event('blur'))
  expect(screen.queryByText('恢复领取')).toBeNull()
  fireEvent(window, new Event('focus'))
  expect(actions).toEqual(['batch_status', 'batch_status', 'batch_status'])
})

test('并行开发按原号定位检查、评审和 PR，换了尝试时不打开操作入口', async () => {
  const past = { head: 'c'.repeat(40), tree: 'd'.repeat(40) }
  const task = {
    number: 42, task_id: 'one', bound_request: 'bound', attempt_id: 'first', request: 'check-1',
    pending: [{ step: 'publication', request: 'publish-1' }, { step: 'report', request: 'report-1' }],
    session_id: 'root', environment_id: 'env', system_account: 'alice', generation: 2,
    instance_id: 'tool', directory: '/trial', branch: 'feat/42', base: 'a'.repeat(40),
    head: 'b'.repeat(40), tree: 'e'.repeat(40), stage: 'unknown', step: 'claim', needs_review: true,
    versions: [
      { ...past, kind: 'check', request: 'check-1' },
      { ...past, kind: 'review', request: 'audit-1', round: 1, check: 'check-1', interrupted: true },
      { ...past, kind: 'draft', request: 'draft-1', pull: 73 },
    ],
  }
  const actions: string[] = []
  vi.stubGlobal('fetch', async (_url: string, options: RequestInit) => {
    const input = JSON.parse(String(options.body))
    actions.push(input.action)
    return Response.json(input.action === 'oversight' ? { ...input, tasks: [task] }
      : { ...input, ...task, attempt_id: 'other', bound_request: 'different', check_recipe: 'just_check_v1' })
  })
  render(<TicketPreview binding live={[online]} repo={repo} revision="trial" csrfToken="session" revalidate={async () => true} />)
  fireEvent.click(screen.getByText('查看并行开发'))
  fireEvent.click(await screen.findByText('版本与原请求'))
  expect(screen.getByText('证据发布待核对 · publish-1')).toBeTruthy()
  expect(screen.getByText('范围外问题登记待核对 · report-1')).toBeTruthy()
  expect(screen.getByText('主任务记录 · check-1')).toBeTruthy()
  expect(screen.getByText('审核已中止，没有可用结论')).toBeTruthy()
  for (const label of ['检查 · check-1', '第 1 轮评审 · audit-1', 'PR #73 创建时 · draft-1']) {
    expect(screen.getByText(label).nextElementSibling?.textContent).toContain(past.head)
  }
  fireEvent.click(screen.getByText('打开 #42 的原入口'))
  await screen.findByRole('alert')
  expect(screen.queryByText('核对候选版本')).toBeNull()
  expect(actions).toEqual(['oversight', 'lookup'])
})
