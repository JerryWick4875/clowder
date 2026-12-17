import { useState } from 'react'
import { Breadcrumb, ContextMenu, DropdownMenu, Tabs } from '../index'
import { Sample } from './Sample'
export default { title: '导航' }
export const Pages = () => (
  <Sample stack hint="使用左右方向键切换，禁用项不可进入。">
    <Tabs
      label="工作面板"
      items={[
        { label: '文件', content: 'README.md' },
        { label: '终端', content: 'ops@atlas-lab' },
        { label: '预览', content: '', disabled: true },
      ]}
    />
  </Sample>
)
Pages.storyName = '标签页 · Tabs'
export function Path() {
  const [depth, set] = useState(3)
  return (
    <Sample hint="从路径返回上级目录。">
      <Breadcrumb
        items={['项目', 'docs', 'README.md']
          .slice(0, depth)
          .map((label, i) => ({ label, onClick: i === depth - 1 ? undefined : () => set(i + 1) }))}
      />
      <button onClick={() => set(3)}>重置</button>
    </Sample>
  )
}
Path.storyName = '路径 · Breadcrumb'
function MenuSample({ context = false }) {
  const [message, set] = useState('等待操作')
  const actions = [
    { label: '固定', run: () => set('已固定') },
    { label: '取消固定', run: () => set('已取消固定') },
    { label: '删除', disabled: true, run: () => set('已删除') },
  ]
  return (
    <Sample
      stack
      hint={
        context
          ? '右击文件，或聚焦后按 Shift + F10。也可直接打开操作菜单。'
          : '打开后按方向键移动，回车确认。'
      }
    >
      {context && <ContextMenu actions={actions}>README.md</ContextMenu>}
      <DropdownMenu label="文件操作" trigger="文件操作 ▾" actions={actions} />
      <output>{message}</output>
    </Sample>
  )
}
export const Dropdown = () => <MenuSample />
Dropdown.storyName = '操作菜单 · DropdownMenu'
export const Context = () => <MenuSample context />
Context.storyName = '右键菜单 · ContextMenu'
