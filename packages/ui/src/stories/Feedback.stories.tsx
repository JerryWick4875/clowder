import { useState } from 'react'
import {
  AlertDialog,
  Button,
  Dialog,
  Input,
  Select,
  Popover,
  Progress,
  Skeleton,
  Toast,
} from '../index'
import { Sample } from './Sample'
export default { title: '反馈' }
export function Modal() {
  const [env, setEnv] = useState('studio')
  return (
    <Sample hint="展开选择器后，第一次 Esc 收起列表，第二次 Esc 关闭弹窗。">
      <Dialog trigger="查看详情" title="会话详情" description="以下内容仅供预览。">
        <div style={{ display: 'grid', gap: 16 }}>
          <Input label="标题" defaultValue="家庭网络排查" />
          <Select
            label="设备"
            value={env}
            onChange={setEnv}
            options={[
              { label: 'studio', value: 'studio' },
              { label: 'atlas-lab', value: 'atlas-lab' },
            ]}
          />
        </div>
      </Dialog>
    </Sample>
  )
}
Modal.storyName = '对话框 · Dialog'
export function Confirm() {
  const [count, set] = useState(0)
  return (
    <Sample hint="默认聚焦取消，确认后才执行。">
      <AlertDialog
        trigger="清除历史"
        title="清除本地记录？"
        description="只影响此示例，不会操作真实设备。"
        confirm="清除记录"
        onConfirm={() => set(count + 1)}
      />
      <output>已确认 {count} 次</output>
    </Sample>
  )
}
Confirm.storyName = '危险操作确认 · AlertDialog'
export function Notices() {
  const [on, set] = useState(false)
  return (
    <Sample hint="临时反馈不抢焦点，可手动关闭。">
      <Button onClick={() => set(true)}>显示通知</Button>
      {on && <Toast onClose={() => set(false)}>示例草稿已保存</Toast>}
    </Sample>
  )
}
Notices.storyName = '通知 · Toast'
export const Info = () => (
  <Sample hint="点击外部或按 Esc 收起。">
    <Popover trigger="设备详情" title="atlas-lab">
      Linux · ops · 在线
    </Popover>
  </Sample>
)
Info.storyName = '浮层 · Popover'
export function Transfer() {
  const [n, set] = useState(35)
  return (
    <Sample stack hint="仅在已知总量时显示百分比。">
      <Progress label="示例文件上传" value={n} />
      <Button onClick={() => set(n === 100 ? 0 : Math.min(100, n + 15))}>
        {n === 100 ? '重置' : '模拟上传'}
      </Button>
      <Progress label="正在等待连接" />
    </Sample>
  )
}
Transfer.storyName = '进度 · Progress'
export function Loading() {
  const [loading, set] = useState(true)
  return (
    <Sample stack hint="首屏等待中占位，已有内容重新同步时保留原文。">
      {loading ? <Skeleton /> : '3 条记录'}
      <Button onClick={() => set(!loading)}>{loading ? '完成加载' : '重新加载'}</Button>
    </Sample>
  )
}
Loading.storyName = '加载占位 · Skeleton'
