import { useState, type ReactNode } from 'react'
import { AlertDialog, Badge, Button, Empty, Input, type Tone } from '@clowder/ui'
import type { TargetEnvironment } from './TargetSelection'
import {
  ENVIRONMENT_LABEL,
  ENVIRONMENT_TONE,
  formatTime,
  MEMORY_LABEL,
  type Bot,
  type BotStatus,
  type LifecycleAction,
  type MemoryCheckResult,
  type RowChange,
  type RowAction,
} from './botApi'
import styles from './BotManagement.module.css'

export interface PendingLifecycleWrite {
  id: string
  action: RowAction
}

export interface BotManagementListProps {
  bots: Bot[] | null
  connected: boolean
  environments: TargetEnvironment[] | null
  listError: string
  listActionError: string
  notice: ReactNode
  dirty: boolean
  submitting: boolean
  pendingLifecycle: PendingLifecycleWrite | null
  onRetryLoad: () => void
  onOpenCreate: () => void
  onOpenEdit: (bot: Bot) => void
  onRowAction: (bot: Bot, change: RowChange) => void
}

const STATUS_LABEL: Record<BotStatus, string> = {
  enabled: '启用',
  disabled: '已禁用',
  deleted: '已删除',
}

const STATUS_TONE: Record<BotStatus, Tone> = {
  enabled: 'success',
  disabled: 'warning',
  deleted: 'neutral',
}

const BUSY_LABEL: Record<RowAction, string> = {
  'memory/check': '正在核验记忆能力…',
  memory: '正在保存记忆选择…',
  reminder: '正在保存提醒…',
  disable: '正在禁用…',
  enable: '正在启用…',
  delete: '正在删除…',
}

const WRITE_BUSY_HINT = '正在提交，完成前暂不能执行其他修改。'

// Switching editors while a draft exists asks before discarding it.
function discardDialog(trigger: string, onConfirm: () => void) {
  return (
    <AlertDialog
      trigger={<span>{trigger}</span>}
      title="放弃未保存的修改？"
      description="切换后，当前表单里未保存的修改和目标选择都会丢失。"
      confirm="放弃修改"
      onConfirm={onConfirm}
    />
  )
}

type MemoryProps = Pick<BotManagementListProps, 'submitting' | 'onRowAction'> & { bot: Bot }

function MemoryControls({ bot, generation, submitting, onRowAction }: MemoryProps & { generation: number }) {
  // Results belong to this mounted target and connection, including late errors.
  const [result, setResult] = useState<MemoryCheckResult | null>(null)
  const input = { connection_generation: generation }
  return (
    <div className={styles.memoryActions}>
      {result && !result.supported && <p className={styles.error} role="alert">{result.message}</p>}
      {result?.supported && (
        <p role="status" className={styles.note}>当前实例通过核验。保存后仅影响此 Bot 的新会话。</p>
      )}
      <Button
        disabled={submitting}
        onClick={() => {
          setResult(null)
          onRowAction(bot, { action: 'memory/check', input, onResult: setResult })
        }}
      >
        核验记忆能力
      </Button>
      {result?.supported && (['native', 'off'] as const).map((mode) => (
        <Button
          key={mode}
          disabled={submitting}
          onClick={() => {
            setResult(null)
            onRowAction(bot, { action: 'memory', input: { ...input, mode } })
          }}
        >
          保存为{MEMORY_LABEL[mode]}
        </Button>
      ))}
    </div>
  )
}

function BotMemoryDetails({
  bot, generation, submitting, onRowAction,
}: MemoryProps & { generation: number | null }) {
  const known = generation !== null && Number.isSafeInteger(generation) && generation > 0
  const connection = known ? `连接代次 ${generation}` : '连接代次未知'
  return (
    <details className={styles.disclosure} aria-label="跨会话记忆">
      <summary>跨会话记忆 · 实际状态未知</summary>
      <dl className={styles.botDetails}>
        <div>
          <dt>核对目标</dt>
          <dd>
            <code>{`${bot.environment_id} · ${bot.instance_id} · ${connection}`}</code>
            {known && generation !== bot.connection_generation && (
              <p className={styles.note}>连接已变化，之前的核对结果不再适用。</p>
            )}
          </dd>
        </div>
        {bot.memory_mode === undefined ? (
          <>
            <div>
              <dt>模式选择</dt>
              <dd>未设置。暂不可选「关闭」「原生记忆」「外部记忆」或「混合记忆」。</dd>
            </div>
            <div>
              <dt>实际状态</dt>
              <dd>
                <Badge tone="warning">未知</Badge> 缺少当前实例的记忆能力证明，未核实配置。
                提示词不能证明记忆生效。
              </dd>
            </div>
            <div>
              <dt>原生记忆</dt>
              <dd>
                <Badge tone="warning">受限</Badge> 由工具自行管理。Clowder 无法保证关闭原生记忆或按 Bot 隔离，
                也无法确认工具是否另接了记忆服务。
              </dd>
            </div>
          </>
        ) : (
          <>
            <div>
              <dt>模式选择</dt>
              <dd>
                {bot.memory_mode
                  ? `已选择「${MEMORY_LABEL[bot.memory_mode]}」`
                  : '未设置，沿用工具自身配置。提示词不能证明记忆生效或关闭，也不能保证按 Bot 隔离。'}
              </dd>
            </div>
            <div>
              <dt>实际状态</dt>
              <dd>新会话会重新核验所选模式，实际状态见会话详情。旧会话沿用原配置，关闭不会清除历史。</dd>
            </div>
            <div>
              <dt>试用范围</dt>
              <dd>
                仅限核验通过的 Linux Hermes 实例。原生模式按 Bot 分开加载和写入内置记忆，关闭时停用内置记忆。
                两种模式都停用外部记忆提供方，不限制同一系统账号下的命令和文件工具。
              </dd>
            </div>
          </>
        )}
        <div>
          <dt>外部记忆</dt>
          <dd>Clowder 不提供外部记忆工具，也不检索、注入或写入外部记忆。</dd>
        </div>
        <div>
          <dt>切换目标</dt>
          <dd>旧记忆可能不可用。Clowder 不会自动迁移记忆或删除历史。</dd>
        </div>
        <div>
          <dt>实验依据</dt>
          <dd className={styles.note}>
            OpenCode v2.5.1 隔离实验已证明，两个 Bot 共用实例时能互相读取笔记，
            移除目录提示后仍可按路径读取旧文件。此结果不代表当前实例。
          </dd>
        </div>
      </dl>
      {bot.memory_mode !== undefined && bot.status !== 'deleted' && (
        known ? (
          <MemoryControls
            key={JSON.stringify([bot.version, bot.environment_id, bot.instance_id, generation])}
            bot={bot}
            generation={generation}
            submitting={submitting}
            onRowAction={onRowAction}
          />
        ) : <p className={styles.note}>请在运行环境和工作台都在线后核验记忆能力。</p>
      )}
    </details>
  )
}

function DailyReminder({
  bot,
  submitting,
  onRowAction,
}: Pick<BotManagementListProps, 'submitting' | 'onRowAction'> & { bot: Bot }) {
  const plan = bot.reminder
  if (plan === undefined) return null
  const digits = (n: number) => String(n).padStart(2, '0')
  const time = plan ? `${digits(plan.hour)}:${digits(plan.minute)}` : ''
  let summary = '未设置'
  if (plan && !plan.enabled) summary = `${time} UTC · 已暂停`
  else if (plan && plan.next_at !== null) {
    const next = new Date(plan.next_at * 1000).toISOString().slice(0, 16).replace('T', ' ')
    summary = `下次 ${next} UTC`
  } else if (plan) summary = `${time} UTC · Bot 已禁用`
  return (
    <details className={styles.disclosure}>
      <summary>每日提醒 · {summary}</summary>
      <form
        className={styles.reminder}
        key={bot.version}
        onSubmit={(event) => {
          event.preventDefault()
          const value = String(new FormData(event.currentTarget).get('time'))
          if (!/^([01]\d|2[0-3]):[0-5]\d$/.test(value)) return
          onRowAction(bot, {
            action: 'reminder',
            input: { hour: Number(value.slice(0, 2)), minute: Number(value.slice(3)), enabled: true },
          })
        }}
      >
        <Input label="提醒时间（UTC）" name="time" type="time" required defaultValue={time} disabled={submitting} />
        <Button type="submit" disabled={submitting}>{plan?.enabled ? '保存时间' : '保存并启用提醒'}</Button>
        {plan?.enabled && (
          <Button
            disabled={submitting}
            onClick={() => onRowAction(bot, {
              action: 'reminder', input: { hour: plan.hour, minute: plan.minute, enabled: false },
            })}
          >
            暂停提醒
          </Button>
        )}
        <p className={styles.note}>按 UTC 保存每日站内提醒计划，不会自动发起对话。</p>
      </form>
    </details>
  )
}

export function BotManagementList({
  bots,
  connected,
  environments,
  listError,
  listActionError,
  notice,
  dirty,
  submitting,
  pendingLifecycle,
  onRetryLoad,
  onOpenCreate,
  onOpenEdit,
  onRowAction,
}: BotManagementListProps) {
  function environmentBadge(environment: TargetEnvironment | undefined) {
    if (!environments || environment?.status === 'online') return null
    const state = environment?.status ?? 'unknown'
    return <Badge tone={ENVIRONMENT_TONE[state]}>{ENVIRONMENT_LABEL[state]}</Badge>
  }

  return (
    <section className={styles.panel} aria-label="Bot 列表">
      <div className={styles.statusRow}>
        <h2>已有 Bot</h2>
        {/* Creating against an unknown list risks a name clash, so the entry
            only appears once the list loaded. */}
        {bots !== null && !listError && (submitting ? (
          <Button
            variant="primary"
            disabled
            aria-describedby={pendingLifecycle ? 'bot-write-busy-hint' : undefined}
          >
            新建 Bot
          </Button>
        ) : dirty ? (
          discardDialog('新建 Bot', onOpenCreate)
        ) : (
          <Button variant="primary" onClick={onOpenCreate}>
            新建 Bot
          </Button>
        ))}
      </div>
      {notice && (
        <p role="status" className={styles.inlineStatus}>
          {notice}
        </p>
      )}
      {listActionError && (
        <p role="alert" className={styles.error}>
          {listActionError}
        </p>
      )}
      {pendingLifecycle && (
        <p id="bot-write-busy-hint" className={styles.inlineStatus}>
          {WRITE_BUSY_HINT}
        </p>
      )}
      {listError ? (
        <div className={styles.loadFailure}>
          <p role="alert" className={styles.error}>
            {listError}
          </p>
          <Button onClick={onRetryLoad}>
            重试加载 Bot 列表
          </Button>
        </div>
      ) : bots === null ? (
        <p role="status" className={styles.inlineStatus}>
          正在加载 Bot 列表…
        </p>
      ) : bots.length === 0 ? (
        <Empty title="暂无 Bot">
          <span>点击「新建 Bot」保存第一个默认目标。</span>
        </Empty>
      ) : (
        <ul className={styles.botList} aria-label="Bot">
          {bots.map((bot) => {
            const environment = environments?.find((item) => item.id === bot.environment_id)
            const deleted = bot.status === 'deleted'
            const lifecycleAction: LifecycleAction =
              bot.status === 'enabled' ? 'disable' : 'enable'
            const busy = pendingLifecycle?.id === bot.id ? pendingLifecycle.action : null
            return (
              <li
                key={bot.id}
                className={styles.botItem}
                data-status={bot.status}
                aria-busy={busy !== null}
              >
                <div className={styles.botHeader}>
                  <div className={styles.botMeta}>
                    <strong>{bot.name}</strong>
                    <code>{bot.id}</code>
                  </div>
                  <Badge tone={STATUS_TONE[bot.status]}>{STATUS_LABEL[bot.status]}</Badge>
                </div>
                <dl className={styles.botDetails}>
                  <div>
                    <dt>运行环境</dt>
                    <dd>
                      <code>{bot.environment_id}</code>
                      {environmentBadge(environment)}
                    </dd>
                  </div>
                  <div>
                    <dt>实例</dt>
                    <dd>
                      <code>{bot.instance_id}</code>
                    </dd>
                  </div>
                  <div>
                    <dt>目录</dt>
                    <dd>
                      <code>{bot.directory}</code>
                    </dd>
                  </div>
                  <div>
                    <dt>模型</dt>
                    <dd>{`${bot.model.provider_id} / ${bot.model.id} · ${bot.model.variant}`}</dd>
                  </div>
                </dl>
                <p className={styles.note}>
                  {deleted
                    ? `版本 ${bot.version} · 删除于 ${formatTime(bot.deleted_at ?? 0)}`
                    : `版本 ${bot.version}`}
                </p>
                {!deleted && <DailyReminder bot={bot} submitting={submitting} onRowAction={onRowAction} />}
                <BotMemoryDetails
                  bot={bot}
                  submitting={submitting}
                  onRowAction={onRowAction}
                  generation={
                    connected && environment?.status === 'online' ? environment.connection_generation : null
                  }
                />
                {bot.prompt && (
                  <details className={styles.disclosure}>
                    <summary>查看提示词</summary>
                    <p>{bot.prompt}</p>
                  </details>
                )}
                {deleted ? (
                  <p className={styles.note}>
                    已删除的 Bot 只读保留，不能再编辑、启用或删除；历史会话不受影响。
                  </p>
                ) : (
                  <div className={styles.rowActions}>
                    {busy && (
                      <span role="status" className={styles.inlineStatus}>
                        {BUSY_LABEL[busy]}
                      </span>
                    )}
                    {submitting ? (
                      <Button
                        disabled
                        aria-describedby={pendingLifecycle ? 'bot-write-busy-hint' : undefined}
                      >
                        编辑
                      </Button>
                    ) : dirty ? (
                      discardDialog('编辑', () => onOpenEdit(bot))
                    ) : (
                      <Button onClick={() => onOpenEdit(bot)}>编辑</Button>
                    )}
                    <Button
                      onClick={() => onRowAction(bot, { action: lifecycleAction })}
                      disabled={submitting}
                      busy={busy === lifecycleAction}
                    >
                      {bot.status === 'enabled' ? '禁用' : '启用'}
                    </Button>
                    {submitting ? (
                      <Button
                        disabled
                        aria-describedby={pendingLifecycle ? 'bot-write-busy-hint' : undefined}
                      >
                        删除
                      </Button>
                    ) : (
                      <AlertDialog
                        trigger={<span>删除</span>}
                        title={`删除 Bot「${bot.name}」？`}
                        description="删除后不能再编辑、启用或用于新会话；历史会话保留，名称继续占用、不能复用。"
                        confirm="确认删除"
                        onConfirm={() => onRowAction(bot, { action: 'delete' })}
                      />
                    )}
                  </div>
                )}
              </li>
            )
          })}
        </ul>
      )}
    </section>
  )
}
