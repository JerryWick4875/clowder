import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test } from 'vitest'
import { Workbench } from '../src/preview/Workbench'

afterEach(cleanup)
test('会话切换保留各自的草稿与审批决定，示例不会重复批准', async () => {
  const user = userEvent.setup()
  render(<Workbench />)
  const draft = () => screen.getByRole('textbox', { name: '消息' })
  await user.type(draft(), '检查延迟')
  await user.click(screen.getByRole('button', { name: '仅允许这一次' }))
  expect(screen.getByText(/已批准.*未执行/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: /部署检查/ }))
  expect(screen.queryByDisplayValue('检查延迟')).toBeNull()
  await user.type(draft(), '看看日志')
  await user.click(screen.getByRole('button', { name: /家庭网络排查/ }))
  expect(screen.getByDisplayValue('检查延迟')).toBeTruthy()
  expect(screen.queryByRole('button', { name: '仅允许这一次' })).toBeNull()
})
test('从文件树选择原文，切换上下或左右布局后仍显示所选文件', async () => {
  const user = userEvent.setup()
  render(<Workbench />)
  await user.click(screen.getByRole('button', { name: 'routes.yaml' }))
  expect(screen.getByText(/MATCH,自动选择/)).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '文件面板操作' }))
  await user.click(await screen.findByRole('menuitem', { name: '左右拆分' }))
  expect(
    screen.getByRole('separator', { name: '文件树占比' }).getAttribute('aria-orientation'),
  ).toBe('vertical')
  expect(screen.getByText(/MATCH,自动选择/)).toBeTruthy()
})

test('在文件面板内关闭区域后将焦点交回对话栏中的文件按钮', async () => {
  const user = userEvent.setup()
  render(<Workbench />)
  const trigger = screen.getByRole('button', { name: '文件面板' })
  await user.click(screen.getByRole('button', { name: '文件面板操作' }))
  await user.click(await screen.findByRole('menuitem', { name: '关闭区域' }))
  expect(screen.queryByRole('complementary', { name: '文件面板' })).toBeNull()
  await waitFor(() => expect(document.activeElement).toBe(trigger))
})
