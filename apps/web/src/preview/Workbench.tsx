import { Files } from './Files'
import { Badge, Button, Dialog, DropdownMenu, Empty, IconButton, Switch } from '@clowder/ui'
import {
  Layers,
  MessageSquare,
  MoreHorizontal,
  PanelRight,
  Plus,
  Settings,
  Terminal,
} from 'lucide-react'
import { useRef, useState } from 'react'
import { Conversation, type Session } from './Conversation'
import { network, deploy, notes, type Scenario } from './scenarios'
import s from './workbench.module.css'

function start(scenario: Scenario): Session {
  return { ...scenario, draft: '', messages: [], model: 'Atlas Pro', effort: '高' }
}

export function Workbench({
  initial = network,
  files = true,
}: {
  initial?: Scenario
  files?: boolean
}) {
  const filesButton = useRef<HTMLButtonElement>(null)
  const [sessions, setSessions] = useState(() => [network, deploy, notes].map(start))
  const [active, setActive] = useState(initial.title)
  const [showFiles, setFiles] = useState(files)
  const [showTools, setTools] = useState(true)
  const [compactList, setCompactList] = useState(false)
  const session = sessions.find((item) => item.title === active)
  if (!session) return <Empty title="请选择会话" />
  function update(patch: Partial<Session>) {
    setSessions((current) =>
      current.map((item) => (item.title === active ? { ...item, ...patch } : item)),
    )
  }
  function create() {
    const title = '新会话 ' + (sessions.length - 2)
    setSessions([
      start({
        title,
        prompt: '',
        reply: '这里可以试用输入框和选项，消息只显示在本页。',
        file: '',
        files: {},
      }),
      ...sessions,
    ])
    setActive(title)
  }
  return (
    <div className={s.workspace}>
      <aside className={s.nav}>
        <div className={s.brand}>
          <Layers size={20} />
          Clowder<Badge>示例</Badge>
        </div>
        <Button variant="primary" onClick={create}>
          <Plus />
          新建会话
        </Button>
        <small>最近会话</small>
        <div className={s.sessions}>
          {sessions.map((item) => (
            <button
              key={item.title}
              className={s.session}
              aria-current={item.title === active ? 'page' : undefined}
              onClick={() => setActive(item.title)}
            >
              <MessageSquare size={15} />
              <span>
                {item.title}
                {!compactList && (
                  <small>
                    {item.draft
                      ? '草稿'
                      : item.command && !item.decision
                        ? '待审批'
                        : 'OpenCode v2'}
                  </small>
                )}
              </span>
            </button>
          ))}
        </div>
        <Dialog
          title="工作台设置"
          description="设置只在本次示例中生效。"
          trigger={
            <>
              <Settings />
              设置
            </>
          }
        >
          <div className={s.preferences}>
            <Switch label="显示工具记录" checked={showTools} onCheckedChange={setTools} />
            <Switch label="显示文件面板" checked={showFiles} onCheckedChange={setFiles} />
            <Switch label="隐藏会话摘要" checked={compactList} onCheckedChange={setCompactList} />
          </div>
        </Dialog>
      </aside>
      <main className={s.chat}>
        <header className={s.bar}>
          <div>
            <strong>{active}</strong>
            <small>
              <Terminal size={13} />
              ops@atlas-lab
            </small>
          </div>
          <div className={s.line}>
            <IconButton
              ref={filesButton}
              label="文件面板"
              aria-pressed={showFiles}
              onClick={() => setFiles(!showFiles)}
            >
              <PanelRight />
            </IconButton>
            <DropdownMenu
              iconOnly
              label="对话面板操作"
              trigger={<MoreHorizontal />}
              actions={[
                {
                  label: showTools ? '隐藏工具记录' : '显示工具记录',
                  run: () => setTools(!showTools),
                },
                { label: showFiles ? '收起文件' : '展开文件', run: () => setFiles(!showFiles) },
              ]}
            />
          </div>
        </header>
        <Conversation key={active} session={session} update={update} showTools={showTools} />
        <small className={s.disclaimer}>仅使用示例数据，不连接设备或执行命令</small>
      </main>
      {showFiles && (
        <Files
          key={active}
          scenario={session}
          close={() => {
            setFiles(false)
            // Wait for the closing menu to release focus and remove inert.
            requestAnimationFrame(() => filesButton.current?.focus())
          }}
        />
      )}
    </div>
  )
}
