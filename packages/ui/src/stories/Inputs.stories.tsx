import { useState } from 'react'
import {
  Checkbox,
  Combobox,
  Input,
  Radio,
  RadioGroup,
  Select,
  Slider,
  Switch,
  Textarea,
} from '../index'
import { Sample } from './Sample'
export default { title: '输入' }
export function Text() {
  const [name, set] = useState('')
  return (
    <Sample stack hint="错误与输入框关联。尝试输入名称，检查错误消失。">
      <Input
        label="会话名称"
        placeholder="输入名称"
        value={name}
        onChange={(e) => set(e.target.value)}
        error={name.trim() ? undefined : '请输入名称'}
      />
      <Input label="运行环境" value="ops@atlas-lab" disabled />
    </Sample>
  )
}
Text.storyName = '单行输入 · Input'
export function Draft() {
  const [value, set] = useState('')
  return (
    <Sample stack hint="可换行，超过示例长度时保留原文。">
      <Textarea
        label="补充指令"
        value={value}
        onChange={(e) => set(e.target.value)}
        error={value.length > 50 ? '最多 50 个字符' : undefined}
      />
      <output>{value.length} / 50</output>
    </Sample>
  )
}
Draft.storyName = '多行输入 · Textarea'
export function Selection() {
  const [value, set] = useState<string | null>(null)
  return (
    <Sample stack hint="用方向键查看、回车选中、Esc 取消。">
      <Select
        label="模型"
        options={[
          { value: 'a', label: 'Atlas', detail: '通用' },
          { value: 'b', label: 'Atlas Mini', detail: '快速' },
          { value: 'c', label: 'Atlas Long', disabledReason: '当前实例不可用' },
        ]}
        value={value}
        onChange={set}
      />
    </Sample>
  )
}
Selection.storyName = '选择 · Select'
export function Filter() {
  const [agent, set] = useState<string | null>(null)
  return (
    <Sample stack hint="输入关键词筛选，试试不存在的名称和清空输入。">
      <Combobox
        label="Agent 工具"
        options={['OpenCode', 'Codex', 'Claude Code', 'Hermes']}
        onChange={set}
      />
      <output>{agent ?? '未选择'}</output>
    </Sample>
  )
}
Filter.storyName = '搜索选择 · Combobox'
export const Checks = () => (
  <Sample hint="可以同时勾选多项。">
    <Checkbox label="文件" defaultChecked />
    <Checkbox label="终端输出" />
    <Checkbox label="私有目录不可用" disabled />
  </Sample>
)
Checks.storyName = '复选 · Checkbox'
export const Radios = () => (
  <Sample hint="同一分组只能选一项。">
    <RadioGroup label="目标" name="target" defaultValue="follow">
      <Radio label="跟随会话" value="follow" />
      <Radio label="固定目标" value="fixed" />
      <Radio label="自动匹配" value="auto" disabled />
    </RadioGroup>
  </Sample>
)
Radios.storyName = '单选 · Radio'
export function Toggle() {
  const [on, set] = useState(false)
  return (
    <Sample hint="切换后立刻生效。">
      <Switch label="显示行号" checked={on} onCheckedChange={set} />
      <code>{on ? '1  ' : ''}port = 8080</code>
      <Switch label="远程同步" disabled />
    </Sample>
  )
}
Toggle.storyName = '开关 · Switch'
export function Range() {
  const [size, set] = useState(14)
  return (
    <Sample stack hint="拖动或使用方向键调整。">
      <Slider
        label={'预览字号 · ' + size + ' px'}
        min={12}
        max={24}
        value={size}
        onValueChange={set}
      />
      <code style={{ fontSize: size }}>const ready = true</code>
    </Sample>
  )
}
Range.storyName = '滑块 · Slider'
