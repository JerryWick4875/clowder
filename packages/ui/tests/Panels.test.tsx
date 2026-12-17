import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { Accordion, ContextMenu, Resizable, Tree } from '../src'

afterEach(cleanup)

test('右键菜单可以用键盘打开并执行命令', async () => {
  const command = vi.fn()
  const user = userEvent.setup()
  render(<ContextMenu actions={[{ label: '复制路径', run: command }]}>README.md</ContextMenu>)
  await user.tab()
  await user.keyboard('{Shift>}{F10}{/Shift}')
  await user.click(await screen.findByRole('menuitem', { name: '复制路径' }))
  expect(command).toHaveBeenCalledTimes(1)
})
test('同名文件按完整路径打开，收起目录后隐藏文件', async () => {
  const open = vi.fn()
  const user = userEvent.setup()
  render(
    <Tree
      nodes={[{ name: 'logs', children: [{ name: 'a.txt' }] }, { name: 'a.txt' }]}
      onOpen={open}
    />,
  )
  await user.click(screen.getAllByRole('button', { name: 'a.txt' })[0]!)
  expect(open).toHaveBeenCalledWith('logs/a.txt')
  await user.click(screen.getByRole('button', { name: 'logs' }))
  expect(screen.getAllByRole('button', { name: 'a.txt' })).toHaveLength(1)
})
test('分隔线支持键盘调宽和复位，内容不被重建', async () => {
  const user = userEvent.setup()
  render(<Resizable label="文件区宽度" first={<input aria-label="草稿" />} second="会话" />)
  const draft = screen.getByRole('textbox')
  await user.type(draft, '保留')
  await user.tab()
  const line = screen.getByRole('separator', { name: '文件区宽度' })
  await user.keyboard('{ArrowRight}')
  expect(line.getAttribute('aria-valuenow')).toBe('55')
  await user.dblClick(line)
  expect(line.getAttribute('aria-valuenow')).toBe('50')
  expect(screen.getByDisplayValue('保留')).toBeTruthy()
})

test('键盘展开和收起工具调用，按键焦点保留在标题上', async () => {
  const user = userEvent.setup()
  render(<Accordion title="读取记录">原始输出</Accordion>)
  const trigger = screen.getByRole('button', { name: '读取记录' })
  await user.tab()
  await user.keyboard('{Enter}')
  expect(trigger.getAttribute('aria-expanded')).toBe('true')
  expect(screen.getByText('原始输出')).toBeTruthy()
  await user.keyboard(' ')
  expect(trigger.getAttribute('aria-expanded')).toBe('false')
  expect(document.activeElement).toBe(trigger)
})
