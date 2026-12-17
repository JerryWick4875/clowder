import { useState } from 'react'
import { Bot, Copy, Plus, X } from 'lucide-react'
import { Avatar, Badge, Button, IconButton, Tooltip } from '../index'
import { Sample } from './Sample'

export default { title: '基础' }
export function Buttons() {
  const [count, set] = useState(0)
  return (
    <Sample hint="每个操作区保留一个主按钮。等待提交时锁定按钮并保留原来的名称。">
      <Button variant="primary" onClick={() => set(count + 1)}>
        <Plus />
        新建会话
      </Button>
      <Button onClick={() => set(0)}>重置</Button>
      <Button variant="quiet" onClick={() => set(Math.max(0, count - 1))}>
        撤回
      </Button>
      <Button variant="danger" onClick={() => set(0)}>
        清空
      </Button>
      <Button busy>发送</Button>
      <Button disabled>离线</Button>
      <output>已创建 {count} 次</output>
    </Sample>
  )
}
Buttons.storyName = '按钮 · Button'
export function Icons() {
  const [open, set] = useState(true)
  return (
    <Sample hint="图标按钮必须有可读名称。悬停或用 Tab 聚焦可查看提示。">
      <IconButton label="添加标签" onClick={() => set(true)}>
        <Plus />
      </IconButton>
      <IconButton label="关闭标签" disabled={!open} onClick={() => set(false)}>
        <X />
      </IconButton>
      <output>{open ? 'README.md' : '没有打开的标签'}</output>
    </Sample>
  )
}
Icons.storyName = '图标按钮 · IconButton'
export const Badges = () => (
  <Sample hint="状态用短文字表达，颜色作为补充。">
    {(['neutral', 'accent', 'success', 'warning', 'danger'] as const).map((tone, i) => (
      <Badge key={tone} tone={tone}>
        {['离线', '正在运行', '已完成', '待审批', '失败'][i]}
      </Badge>
    ))}
  </Sample>
)
Badges.storyName = '状态标记 · Badge'
export const Avatars = () => (
  <Sample hint="用名称首字或图标代表对象，旁边仍应提供完整名称。">
    <Avatar name="林溪" />
    林溪
    <Avatar name="OpenCode" />
    OpenCode
    <Avatar name="家庭运维">
      <Bot size={18} />
    </Avatar>
    家庭运维
  </Sample>
)
Avatars.storyName = '头像 · Avatar'
export const Tips = () => (
  <Sample hint="补充说明可以通过悬停或键盘查看，必要信息仍放在正文。">
    <Tooltip label="附带原始路径与行号">
      <Button>
        <Copy />
        引用选区
      </Button>
    </Tooltip>
  </Sample>
)
Tips.storyName = '提示 · Tooltip'
