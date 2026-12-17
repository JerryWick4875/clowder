import { useState } from 'react'
import { Button, Resizable, ScrollArea, Separator, Textarea } from '../index'
import { Sample } from './Sample'
import s from './samples.module.css'
export default { title: '布局' }
export const Rule = () => (
  <Sample stack hint="细分隔线用于区分相邻内容。">
    会话
    <Separator />
    文件
  </Sample>
)
Rule.storyName = '分隔线 · Separator'
export const Scroll = () => (
  <Sample stack hint="按 Tab 聚焦后可用方向键滚动。">
    <ScrollArea label="日志" maxHeight={180}>
      {Array.from({ length: 32 }, (_, i) => (
        <p key={i}>第 {i + 1} 条日志</p>
      ))}
    </ScrollArea>
  </Sample>
)
Scroll.storyName = '滚动区 · ScrollArea'
export function Split() {
  const [vertical, set] = useState(false)
  return (
    <Sample stack hint="拖动或聚焦后按方向键调节。双击平分，拖动时 Esc 取消。">
      <Button onClick={() => set(!vertical)}>{vertical ? '左右拆分' : '上下拆分'}</Button>
      <div style={{ height: 330 }}>
        <Resizable
          vertical={vertical}
          label="区域占比"
          first={<Textarea label="对话草稿" placeholder="调整布局时保留输入" />}
          second={<div className={s.sample}>文件预览</div>}
        />
      </div>
    </Sample>
  )
}
Split.storyName = '调整区域 · Resizable'
