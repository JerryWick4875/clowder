import { AlertDialog, Badge, Button, Empty, type Tone } from '@clowder/ui'
import type { TargetEnvironment } from './TargetSelection'
import {
  ENVIRONMENT_LABEL,
  ENVIRONMENT_TONE,
  environmentState,
  formatTime,
  type Bot,
  type BotStatus,
  type LifecycleAction,
} from './botApi'
import styles from './BotManagement.module.css'

export interface PendingLifecycleWrite {
  id: string
  action: LifecycleAction
}

export interface BotManagementListProps {
  bots: Bot[] | null
  environments: TargetEnvironment[] | null
  listError: string
  listActionError: string
  notice: string
  dirty: boolean
  submitting: boolean
  pendingLifecycle: PendingLifecycleWrite | null
  onRetryLoad: () => void
  onOpenCreate: () => void
  onOpenEdit: (bot: Bot) => void
  onLifecycleAction: (bot: Bot, action: LifecycleAction) => void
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

const BUSY_LABEL: Record<LifecycleAction, string> = {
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
      description="当前表单里还有未保存的名称、提示词或已校验的目标，切换后会丢失。"
      confirm="放弃修改"
      onConfirm={onConfirm}
    />
  )
}

export function BotManagementList({
  bots,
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
  onLifecycleAction,
}: BotManagementListProps) {
  function environmentBadge(bot: Bot) {
    const state = environmentState(environments, bot.environment_id)
    if (state === 'loading' || state === 'online') return null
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
                      {environmentBadge(bot)}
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
                {bot.prompt && (
                  <details className={styles.prompt}>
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
                      onClick={() => onLifecycleAction(bot, lifecycleAction)}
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
                        onConfirm={() => onLifecycleAction(bot, 'delete')}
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
