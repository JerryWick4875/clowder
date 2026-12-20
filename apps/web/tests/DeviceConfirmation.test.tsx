import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { DeviceConfirmation } from '../src/DeviceConfirmation'

afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.restoreAllMocks(); window.history.replaceState(null, '', '/device/confirm') })
const details = { user_code: 'ABCD-EFGH', client_name: 'work-cli', scopes: ['read_targets', 'write_sessions'], expires_at: 4102444800, status: 'pending' }
const response = (status: number, body: unknown) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })

test('用户设备码查询展示客户端、权限和有效期，然后确认并锁定终态', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => init?.method === 'POST' ? response(200, { status: 'approved' }) : response(200, details))
  vi.stubGlobal('fetch', fetchMock)
  render(<DeviceConfirmation csrfToken="csrf" onSessionExpired={vi.fn()} />)
  await user.type(screen.getByLabelText('用户设备码'), 'ABCD-EFGH')
  await user.click(screen.getByRole('button', { name: '查看请求' }))
  expect(await screen.findByText('work-cli')).toBeTruthy()
  expect(screen.getByText('read_targets, write_sessions')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '确认绑定' }))
  expect((await screen.findByRole('status')).textContent).toContain('已确认')
  expect(screen.getByRole('button', { name: '确认绑定' }).hasAttribute('disabled')).toBe(true)
  expect(window.location.search).toBe('')
  expect(window.localStorage.length).toBe(0)
  const confirmCall = fetchMock.mock.calls.find(([, init]) => init?.method === 'POST')
  expect(new Headers(confirmCall?.[1]?.headers).get('X-CSRF-Token')).toBe('csrf')
  expect(JSON.parse(String(confirmCall?.[1]?.body))).toEqual({ user_code: 'ABCD-EFGH', decision: 'approve' })
})

test('拒绝按钮提交 deny 并锁定终态，编辑输入会清空旧详情', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => init?.method === 'POST' ? response(200, { status: 'denied' }) : response(200, details))
  vi.stubGlobal('fetch', fetchMock)
  render(<DeviceConfirmation csrfToken="csrf" onSessionExpired={vi.fn()} />)
  await user.type(screen.getByLabelText('用户设备码'), 'ABCD-EFGH')
  await user.click(screen.getByRole('button', { name: '查看请求' }))
  await screen.findByText('work-cli')
  await user.click(screen.getByRole('button', { name: '拒绝' }))
  expect((await screen.findByRole('status')).textContent).toContain('拒绝')
  expect(screen.getByRole('button', { name: '拒绝' }).hasAttribute('disabled')).toBe(true)
  const denyCall = fetchMock.mock.calls.find(([, init]) => init?.method === 'POST')
  expect(JSON.parse(String(denyCall?.[1]?.body))).toEqual({ user_code: 'ABCD-EFGH', decision: 'deny' })
})

test('编辑用户设备码会清空已查询详情，错误态和 401 可访问', async () => {
  const user = userEvent.setup(); const onExpired = vi.fn();
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === 'POST') return response(409, { error: 'device_code_expired' })
    return String(input).includes('JKLM-NPQR') ? response(500, { error: 'internal_error' }) : response(200, details)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<DeviceConfirmation csrfToken="csrf" onSessionExpired={onExpired} />)
  await user.type(screen.getByLabelText('用户设备码'), 'ABCD-EFGH'); await user.click(screen.getByRole('button', { name: '查看请求' })); await screen.findByText('work-cli')
  await user.clear(screen.getByLabelText('用户设备码')); await user.type(screen.getByLabelText('用户设备码'), 'JKLM-NPQR')
  expect(screen.queryByText('work-cli')).toBeNull()
  await user.click(screen.getByRole('button', { name: '查看请求' })); expect((await screen.findByRole('alert')).textContent).toContain('服务')
  vi.stubGlobal('fetch', vi.fn(async () => response(401, { error: 'unauthenticated' })))
  await user.click(screen.getByRole('button', { name: '查看请求' })); await waitFor(() => expect(onExpired).toHaveBeenCalled())
})
