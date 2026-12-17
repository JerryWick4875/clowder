import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { Button, Combobox, AlertDialog } from '../src'

afterEach(cleanup)
test('正在提交时保留操作名称且不能重复触发', async () => {
  const send = vi.fn()
  render(
    <Button busy onClick={send}>
      发送
    </Button>,
  )
  const button = screen.getByRole('button', { name: '发送' })
  await userEvent.setup().click(button)
  expect(button.getAttribute('aria-busy')).toBe('true')
  expect(send).not.toHaveBeenCalled()
})

test('通过关键词缩小工具列表并用键盘提交', async () => {
  const choose = vi.fn()
  const user = userEvent.setup()
  render(<Combobox label="工具" options={['OpenCode', 'Codex', 'Hermes']} onChange={choose} />)
  const input = screen.getByRole('combobox', { name: '工具' })
  await user.type(input, 'her')
  expect(await screen.findByRole('option', { name: 'Hermes' })).toBeTruthy()
  expect(screen.getByRole('combobox', { name: '工具' })).toBe(input)
  expect(screen.queryByRole('option', { name: 'Codex' })).toBeNull()
  await user.keyboard('{ArrowDown}{Enter}')
  expect(choose).toHaveBeenCalledWith('Hermes')
})

test('危险操作先聚焦取消，明确确认后才调用', async () => {
  const confirm = vi.fn()
  const user = userEvent.setup()
  render(
    <AlertDialog
      trigger="移除"
      title="移除环境"
      description="当前连接将关闭"
      confirm="确认移除"
      onConfirm={confirm}
    />,
  )
  await user.click(screen.getByText('移除'))
  const cancel = await screen.findByRole('button', { name: '取消' })
  await waitFor(() => expect(document.activeElement).toBe(cancel))
  await user.click(cancel)
  expect(confirm).not.toHaveBeenCalled()
  await user.click(screen.getByText('移除'))
  await user.click(await screen.findByRole('button', { name: '确认移除' }))
  expect(confirm).toHaveBeenCalledTimes(1)
})
