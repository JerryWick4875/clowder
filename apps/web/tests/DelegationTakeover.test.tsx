import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { DelegationTakeover } from '../src/DelegationTakeover'

afterEach(() => { cleanup(); vi.unstubAllGlobals() })

const node = {
  delegation_id: 'dlg_takeover_1',
  controller_kind: 'http_browser',
  controller_id: 'browser:test',
  controller_epoch: 2,
  state: 'running',
}

function response(status: number, body: unknown) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

test('接管使用严格 body、同源凭据与 CSRF，并在成功后请求刷新', async () => {
  const fetchMock = vi.fn().mockResolvedValue(response(200, {
    delegation_id: node.delegation_id,
    controller_kind: 'http_browser', controller_id: 'browser:test', controller_epoch: 3,
    previous_controller_kind: 'http_browser', previous_controller_id: 'browser:other', previous_epoch: 2,
    changed: true, event_seq: 4, updated_at: 10,
  }))
  vi.stubGlobal('fetch', fetchMock)
  const refresh = vi.fn()
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" onRefresh={refresh} />)
  fireEvent.click(screen.getByRole('button', { name: /接管控制权/ }))
  await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1))
  const [, init] = fetchMock.mock.calls[0]!
  expect(init.credentials).toBe('same-origin')
  expect(init.headers['X-CSRF-Token']).toBe('csrf')
  expect(JSON.parse(init.body)).toEqual({ expected_controller_epoch: 2 })
  expect(init.headers.Origin).toBeUndefined()
})

test('重复点击只允许一个在途请求，stale 拒绝不自动重试', async () => {
  let resolve!: (value: Response) => void
  const pending = new Promise<Response>((done) => { resolve = done })
  const fetchMock = vi.fn().mockReturnValue(pending)
  vi.stubGlobal('fetch', fetchMock)
  render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" />)
  const button = screen.getByRole('button', { name: /接管控制权/ })
  fireEvent.click(button)
  fireEvent.click(button)
  expect(fetchMock).toHaveBeenCalledTimes(1)
  resolve(response(409, { error: 'stale_controller_epoch' }))
  await waitFor(() => expect(screen.getByText(/控制权已被其他客户端更新/)).toBeTruthy())
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('offline、unsupported、终态和无效 epoch 入口均禁用', () => {
  const { rerender } = render(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="offline" />)
  expect((screen.getByRole('button', { name: /接管控制权/ }) as HTMLButtonElement).disabled).toBe(true)
  rerender(<DelegationTakeover node={{ ...node, controller_epoch: 0 }} csrfToken="csrf" connection="connected" targetStatus="online" />)
  expect(screen.getByText(/代次无效/)).toBeTruthy()
  rerender(<DelegationTakeover node={{ ...node, state: 'succeeded' }} csrfToken="csrf" connection="connected" targetStatus="online" />)
  expect(screen.queryByRole('button', { name: /接管控制权/ })).toBeNull()
  rerender(<DelegationTakeover node={node} csrfToken="csrf" connection="connected" targetStatus="online" unsupported />)
  expect(screen.getByText(/接口不可用/)).toBeTruthy()
})
