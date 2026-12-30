import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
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
