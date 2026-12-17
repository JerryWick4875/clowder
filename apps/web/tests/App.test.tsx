import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test } from 'vitest'
import { App } from '../src/App'

afterEach(cleanup)

test('可以从 Web 入口切换深色和浅色模式', async () => {
  const user = userEvent.setup()
  render(<App />)
  const toggle = screen.getByRole('switch', { name: '深色模式' })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  await user.click(toggle)
  expect(toggle.getAttribute('aria-checked')).toBe('false')
})

test('示例环境切换后能核对设备与账号，并明确没有连接真实设备', async () => {
  const user = userEvent.setup()
  render(<App />)
  expect(screen.getByText(/未连接真实设备/)).toBeTruthy()
  const trigger = screen.getByRole('combobox', { name: '运行环境' })
  await user.click(trigger)
  await user.click(await screen.findByRole('option', { name: /atlas-lab.*ops/ }))
  expect(trigger.textContent).toContain('atlas-lab')
  expect(screen.getByRole('status').textContent).toContain('ops@atlas-lab')
})
