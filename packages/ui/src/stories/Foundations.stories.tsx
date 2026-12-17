import {
  Bot,
  FileText,
  Folder,
  MessageSquare,
  PanelLeft,
  Plus,
  Settings,
  SquareTerminal,
} from 'lucide-react'
import { Badge, Button, Input, Skeleton } from '../index'
import { Sample } from './Sample'
import s from './samples.module.css'
export default { title: '视觉基础' }

export const Colors = () => (
  <Sample stack hint="切换顶部方案与深浅色，对照语义变量。页面、面板、控件边界和焦点各自独立。">
    <div className={s.swatches}>
      {[
        'canvas',
        'surface',
        'text',
        'muted',
        'divider',
        'control-edge',
        'accent',
        'highlight',
        'success',
        'warning',
        'danger',
        'scrim',
      ].map((token) => (
        <div key={token}>
          <span style={{ background: 'var(--' + token + ')' }} />
          <code>--{token}</code>
        </div>
      ))}
    </div>
    <div className={s.row}>
      <Badge tone="accent">正在运行</Badge>
      <Badge tone="success">已完成</Badge>
      <Badge tone="warning">待审批</Badge>
      <Badge tone="danger">已失败</Badge>
    </div>
  </Sample>
)
Colors.storyName = '语义颜色'
export const Type = () => (
  <Sample stack hint="系统字体优先。标题使用 600 字重，正文行高约 1.6，路径和命令使用等宽体。">
    {['display', 'title', 'body', 'caption'].map((t, i) => (
      <div key={t}>
        <code>
          --size-{t} · {[26, 18, 14, 12][i]} px
        </code>
        <div style={{ fontSize: 'var(--size-' + t + ')', fontWeight: i < 2 ? 600 : 400 }}>
          家庭网络排查 · Session 08
        </div>
      </div>
    ))}
    <div style={{ fontFamily: 'var(--font-code)' }}>ops@atlas-lab ~/network</div>
  </Sample>
)
Type.storyName = '字体与层级'
export const Space = () => (
  <Sample
    stack
    hint="以 4 px 为基准。标准与紧凑模式分别采用 36 / 30 px 的控件高度，行内留白为 8 / 4 px。"
  >
    {[1, 2, 3, 4, 6, 8].map((n) => (
      <div className={s.row} key={n}>
        <code>
          --space-{n} · {n * 4} px
        </code>
        <span
          style={{
            display: 'block',
            width: 'var(--space-' + n + ')',
            height: 16,
            background: 'var(--accent)',
          }}
        />
      </div>
    ))}
    <Input label="设备名称" defaultValue="atlas-lab" />
    <Button>添加</Button>
  </Sample>
)
Space.storyName = '间距与密度'
export const Shape = () => (
  <Sample
    stack
    hint="澄蓝使用较大圆角和柔和阴影，松墨收紧边角、弱化投影。浮层由边界与阴影共同区分。"
  >
    {['radius-sm', 'radius', 'radius-lg'].map((t) => (
      <div
        key={t}
        style={{
          padding: 20,
          borderRadius: 'var(--' + t + ')',
          border: '1px solid var(--divider)',
          boxShadow: 'var(--shadow)',
        }}
      >
        --{t}
      </div>
    ))}
  </Sample>
)
Shape.storyName = '圆角与浮层'
export const Icons = () => (
  <Sample
    stack
    hint="Lucide 线性图标，默认描边 2，常规 16 px，空状态 24 px。图标按钮的点击范围由控件高度决定。"
  >
    {[16, 24].map((size) => (
      <div key={size} className={s.row}>
        {[Bot, MessageSquare, Folder, FileText, SquareTerminal, Plus, PanelLeft, Settings].map(
          (Icon, i) => (
            <Icon key={i} size={size} />
          ),
        )}
      </div>
    ))}
  </Sample>
)
Icons.storyName = '图标'
export const Motion = () => (
  <Sample
    stack
    hint="悬停与开关使用 120 ms，通知入场 180 ms。系统启用减少动态效果时关闭过渡、呼吸和旋转。"
  >
    <Button variant="primary">悬停或聚焦</Button>
    <Button busy>正在提交</Button>
    <Skeleton />
  </Sample>
)
Motion.storyName = '动效'
export const States = () => (
  <Sample stack hint="用 Tab 核对焦点。按下、选中和错误状态不只依靠颜色。">
    <div className={s.row}>
      <Button>默认</Button>
      <Button aria-pressed>✓ 已选</Button>
      <Button disabled>已禁用</Button>
      <Button busy>提交中</Button>
    </div>
    <Input label="设备名称" error="名称已存在" defaultValue="studio" />
  </Sample>
)
States.storyName = '交互状态'
