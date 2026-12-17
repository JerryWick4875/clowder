import { useState } from 'react'
import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test } from 'vitest'
import { ChoiceSelect } from '../src'

afterEach(cleanup)

function Example() {
  const [value, setValue] = useState('a')
  return (
    <ChoiceSelect
      label="运行环境"
      value={value}
      onChange={setValue}
      options={[
        { value: 'a', label: 'alpha', detail: 'ops' },
        { value: 'b', label: 'beta', detail: 'ops', disabledReason: '离线' },
        { value: 'c', label: 'gamma', detail: 'ops' },
      ]}
    />
  )
}

async function expectOptionFocus(name: RegExp) {
  const option = await screen.findByRole('option', { name })
  await waitFor(() => expect(document.activeElement).toBe(option))
}

test('键盘无法提交离线项，收起后保留设备和同名账号', async () => {
  const user = userEvent.setup()
  render(<Example />)
  const trigger = screen.getByRole('combobox', { name: '运行环境' })
  await user.tab()
  await user.keyboard('{Enter}')
  const offline = await screen.findByRole('option', { name: /beta.*离线/ })
  expect(offline.getAttribute('aria-disabled')).toBe('true')
  await expectOptionFocus(/alpha/)
  await user.keyboard('{ArrowDown}')
  await expectOptionFocus(/beta/)
  await user.keyboard('{Enter}')
  expect(trigger.textContent).toMatch(/alpha.*ops/)
  expect(screen.getByRole('listbox')).toBeTruthy()
  await user.keyboard('{ArrowDown}')
  await expectOptionFocus(/gamma/)
  await user.keyboard('{Enter}')
  await waitFor(() => expect(trigger.textContent).toMatch(/gamma.*ops/))
  expect(screen.queryByRole('listbox')).toBeNull()
})

test('Esc 放弃高亮的选项并把焦点还给选择器', async () => {
  const user = userEvent.setup()
  render(<Example />)
  const trigger = screen.getByRole('combobox', { name: '运行环境' })
  await user.click(trigger)
  await expectOptionFocus(/alpha/)
  await user.keyboard('{End}')
  await expectOptionFocus(/gamma/)
  await user.keyboard('{Escape}')
  await waitFor(() => expect(document.activeElement).toBe(trigger))
  expect(screen.queryByRole('listbox')).toBeNull()
  expect(trigger.textContent).toMatch(/alpha.*ops/)
})

test('没有选项时显示空状态，不能展开', () => {
  render(<ChoiceSelect label="运行环境" options={[]} value={null} onChange={() => {}} />)
  const trigger = screen.getByRole('combobox', { name: '运行环境' })
  expect(trigger.textContent).toContain('暂无选项')
  expect(trigger.matches(':disabled')).toBe(true)
})
