import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { Checkbox, Switch, Radio, RadioGroup, Slider, Input, Textarea, Button } from '../src'

afterEach(cleanup)

test('表单保留开关和勾选值，单选组用方向键跳过禁用目标', async () => {
  const user = userEvent.setup()
  const changed = vi.fn()
  render(
    <form aria-label="偏好">
      <Checkbox name="logs" value="include" label="日志" defaultChecked />
      <Switch label="通知" name="notify" value="yes" onCheckedChange={changed} />
      <RadioGroup label="位置" name="target" defaultValue="a">
        <Radio label="本地" value="a" />
        <Radio label="离线" value="b" disabled />
        <Radio label="远端" value="c" />
      </RadioGroup>
    </form>,
  )
  await user.click(screen.getByText('通知'))
  expect(changed).toHaveBeenCalledWith(true)
  const first = screen.getByRole('radio', { name: '本地' })
  first.focus()
  await user.keyboard('{ArrowRight}')
  expect(screen.getByRole('radio', { name: '远端' }).getAttribute('aria-checked')).toBe('true')
  const data = new FormData(screen.getByRole<HTMLFormElement>('form'))
  expect(Object.fromEntries(data)).toEqual({ logs: 'include', notify: 'yes', target: 'c' })
})

test('键盘调整滑块提交数值并在最大值处停止', async () => {
  const user = userEvent.setup()
  const change = vi.fn()
  render(
    <Slider
      name="font"
      label="字号"
      min={12}
      max={18}
      defaultValue={16}
      step={2}
      onValueChange={change}
    />,
  )
  const slider = screen.getByRole('slider', { name: '字号' })
  slider.focus()
  await user.keyboard('{ArrowRight}{ArrowRight}')
  expect(change).toHaveBeenLastCalledWith(18)
  expect(slider.getAttribute('aria-valuenow')).toBe('18')
})

test('提交表单保留多行内容，错误提示始终对应各自的字段', async () => {
  const user = userEvent.setup()
  const submit = vi.fn()
  render(
    <form
      onSubmit={(e) => {
        e.preventDefault()
        submit(Object.fromEntries(new FormData(e.currentTarget)))
      }}
    >
      <Input name="title" label="名称" defaultValue="示例" />
      <Textarea name="body" label="正文" error="内容待复核" rows={4} />
      <Button type="submit">保存</Button>
    </form>,
  )
  const body = screen.getByRole('textbox', { name: '正文', description: '内容待复核' })
  expect(body.getAttribute('aria-invalid')).toBe('true')
  await user.type(body, '第一行{Enter}第二行')
  await user.click(screen.getByRole('button', { name: '保存' }))
  expect(submit).toHaveBeenCalledWith({ title: '示例', body: '第一行\n第二行' })
})
