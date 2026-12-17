import { Accordion, Avatar, Badge, Button, CodeBlock, DropdownMenu, IconButton } from '@clowder/ui'
import { ArrowUp, Bot, ChevronDown, FileText, ShieldCheck } from 'lucide-react'
import { useState, useLayoutEffect, useRef } from 'react'
import Markdown from 'react-markdown'
import type { Scenario } from './scenarios'
import s from './workbench.module.css'

export interface Session extends Scenario {
  draft: string
  messages: string[]
  model: string
  effort: string
  decision?: 'allow' | 'deny'
}

function Picker({
  label,
  value,
  options,
  change,
}: {
  label: string
  value: string
  options: string[]
  change: (v: string) => void
}) {
  return (
    <DropdownMenu
      label={label + ' · ' + value}
      trigger={
        <>
          {value}
          <ChevronDown />
        </>
      }
      actions={options.map((name) => ({ label: name, run: () => change(name) }))}
    />
  )
}

function Approval({
  command,
  decision,
  decide,
}: {
  command: string
  decision: Session['decision']
  decide: (decision: Session['decision']) => void
}) {
  return (
    <section className={s.approval}>
      <div className={s.line}>
        <ShieldCheck size={17} />
        <strong>执行命令</strong>
        <Badge tone={decision ? 'neutral' : 'warning'}>{decision ? '已处理' : '待审批'}</Badge>
      </div>
      <small>执行位置　ops@atlas-lab</small>
      <CodeBlock>{command}</CodeBlock>
      {decision ? (
        <div role="status">
          {decision === 'allow' ? '已批准 · 示例命令未执行' : '已拒绝 · 示例命令未执行'}
        </div>
      ) : (
        <div className={s.actions}>
          <Button onClick={() => decide('deny')}>拒绝</Button>
          <Button variant="primary" onClick={() => decide('allow')}>
            仅允许这一次
          </Button>
        </div>
      )}
    </section>
  )
}

export function Conversation({
  session,
  update,
  showTools,
}: {
  session: Session
  update: (patch: Partial<Session>) => void
  showTools: boolean
}) {
  const history = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    if (history.current && session.messages.length)
      history.current.scrollTop = history.current.scrollHeight
  }, [session.messages.length])
  const [composing, setComposing] = useState(false)
  function send() {
    if (!session.draft.trim() || composing) return
    update({ messages: [...session.messages, session.draft], draft: '' })
  }
  return (
    <>
      <div className={s.history} ref={history}>
        <div className={s.thread}>
          {session.prompt && <div className={s.bubble}>{session.prompt}</div>}
          <div className={s.line}>
            <Avatar name="OpenCode">
              <Bot size={19} />
            </Avatar>
            <strong>OpenCode v2</strong>
            <small>{session.prompt ? '示例回复' : '示例会话'}</small>
          </div>
          {showTools && session.file && (
            <Accordion
              title={
                <span className={s.tool}>
                  <FileText size={14} /> 读取 {session.file} <span>· 已完成</span>
                </span>
              }
            >
              <CodeBlock>{session.files[session.file] ?? ''}</CodeBlock>
            </Accordion>
          )}
          <div className={s.markdown}>
            <Markdown skipHtml disallowedElements={['img', 'a']} unwrapDisallowed>
              {session.reply}
            </Markdown>
          </div>
          {session.command && (
            <Approval
              command={session.command}
              decision={session.decision}
              decide={(decision) => update({ decision })}
            />
          )}
          {session.messages.map((message, i) => (
            <div key={i} className={s.bubble}>
              {message}
              <small>仅本地展示</small>
            </div>
          ))}
        </div>
      </div>
      <div className={s.composer}>
        <textarea
          aria-label="消息"
          placeholder="发送消息，Shift + Enter 换行"
          rows={2}
          value={session.draft}
          onChange={(event) => update({ draft: event.target.value })}
          onCompositionStart={() => setComposing(true)}
          onCompositionEnd={() => setComposing(false)}
          onKeyDown={(event) => {
            if (
              event.key === 'Enter' &&
              !event.shiftKey &&
              !event.nativeEvent.isComposing &&
              !composing
            ) {
              event.preventDefault()
              send()
            }
          }}
        />
        <div className={s.line}>
          <Picker
            label="模型"
            value={session.model}
            options={['Atlas Pro', 'Atlas Mini']}
            change={(model) => update({ model })}
          />
          <Picker
            label="思考强度"
            value={session.effort}
            options={['低', '中', '高']}
            change={(effort) => update({ effort })}
          />
          <div className={s.push}>
            <IconButton
              variant="primary"
              label="发送"
              onClick={send}
              disabled={!session.draft.trim() || composing}
            >
              <ArrowUp />
            </IconButton>
          </div>
        </div>
      </div>
    </>
  )
}
