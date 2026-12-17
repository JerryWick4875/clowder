import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { StrictMode, useState } from 'react'
import { afterEach, expect, test, vi } from 'vitest'
import { Toast, Progress } from '../src'

afterEach(cleanup)
test('通知在严格模式下只出现一次，按 Esc 关闭当前通知', async () => {
  const close = vi.fn()
  const user = userEvent.setup()
  render(
    <StrictMode>
      <Toast onClose={close}>已保存</Toast>
    </StrictMode>,
  )
  const button = await screen.findByRole('button', { name: '关闭通知' })
  expect(screen.getAllByText('已保存')).toHaveLength(1)
  button.focus()
  await user.keyboard('{Escape}')
  expect(close).toHaveBeenCalledTimes(1)
})

test('未收到具体进度时不提供数值，收到数据后才显示百分比', () => {
  const { rerender } = render(<Progress label="上传" />)
  expect(screen.getByRole('progressbar', { name: '上传' }).hasAttribute('aria-valuenow')).toBe(
    false,
  )
  rerender(<Progress label="上传" value={35} />)
  expect(screen.getByRole('progressbar', { name: '上传' }).getAttribute('aria-valuenow')).toBe('35')
  expect(screen.getByText('35%')).toBeTruthy()
})

test.each(['{Escape}', '{Enter}'])('从通知按 %s 关闭后焦点回到来源控件', async (key) => {
  function Sample() {
    const [visible, setVisible] = useState(false)
    return (
      <>
        <button onClick={() => setVisible(true)}>显示通知</button>
        {visible && <Toast onClose={() => setVisible(false)}>已保存</Toast>}
      </>
    )
  }
  const user = userEvent.setup()
  render(<Sample />)
  const trigger = screen.getByRole('button', { name: '显示通知' })
  trigger.focus()
  await user.keyboard('{Enter}')
  const close = await screen.findByRole('button', { name: '关闭通知' })
  expect(document.activeElement).toBe(trigger)
  await user.tab()
  await user.tab()
  expect(document.activeElement).toBe(close)
  await user.keyboard(key)
  expect(screen.queryByRole('button', { name: '关闭通知' })).toBeNull()
  expect(document.activeElement).toBe(trigger)
})
