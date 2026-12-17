import type { Meta, StoryObj } from '@storybook/react-vite'
import { useState } from 'react'
import { ChoiceSelect, useDocumentTheme } from './index'

const options = [
  { value: 'a', label: 'atlas-lab', detail: 'ops · Linux' },
  { value: 'b', label: 'atlas-lab-secondary-east-02', detail: 'ops · Linux' },
  { value: 'c', label: 'office-pc', detail: 'helper · Windows', disabledReason: '离线' },
]

function Preview({ dark, narrow, empty }: { dark: boolean; narrow: boolean; empty: boolean }) {
  const [value, setValue] = useState<string | null>(narrow ? 'b' : 'a')
  useDocumentTheme(dark ? 'dark' : 'light')
  return (
    <div
      style={{
        background: 'var(--canvas)',
        minHeight: '100vh',
        padding: 24,
        boxSizing: 'border-box',
      }}
    >
      <div style={{ maxWidth: narrow ? 260 : 500 }}>
        <ChoiceSelect
          label="运行环境"
          options={empty ? [] : options}
          value={empty ? null : value}
          onChange={setValue}
        />
      </div>
    </div>
  )
}

const meta = {
  title: '基础控件/运行环境选择',
  component: Preview,
  parameters: { layout: 'fullscreen', standalone: true },
  args: { dark: false, narrow: false, empty: false },
} satisfies Meta<typeof Preview>
export default meta
type Story = StoryObj<typeof meta>

export const Default: Story = { name: '同名账号与离线设备' }
export const Narrow: Story = { name: '深色窄面板', args: { dark: true, narrow: true } }
export const Empty: Story = { name: '暂无选项', args: { empty: true } }
