import { Badge, Button, Empty, type Tone } from '@clowder/ui'
import type { BotStatus } from './BotManagement'
import type { TargetEnvironment } from './TargetSelection'
import {
  environmentState,
  type BlockedStatus,
  type PickerBot,
  type UnavailableEnvironment,
} from './botChatContract'
import styles from './BotSessionPicker.module.css'

export interface BotListProps {
  baseId: string
  groupName: string
  bots: PickerBot[] | null
  selectedBotId: string | null
  environments: TargetEnvironment[] | null
  error: string
  canRetry: boolean
  onSelect: (id: string) => void
  onRetry: () => void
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

// Lifecycle states are enforced by the Server on every Bot submission, so the
// entry never lets them drive a selection.
const BLOCKED_REASON: Record<BlockedStatus, string> = {
  disabled: '已禁用的 Bot 不能用于新会话；请先在 Bot 管理中启用。',
  deleted: '已删除的 Bot 只读保留，不能再开始新会话；历史会话仍可查看。',
}

const ENVIRONMENT_LABEL: Record<UnavailableEnvironment, string> = {
  offline: '运行环境离线',
  revoked: '运行环境已撤销',
  unknown: '运行环境不存在',
}

const ENVIRONMENT_TONE: Record<UnavailableEnvironment, Tone> = {
  offline: 'warning',
  revoked: 'danger',
  unknown: 'danger',
}

// Environment availability is only reported here. The directory may be stale
// and the Server re-validates the target on submission, so these states never
// block the choice; they tell the user what the submit will run into.
const ENVIRONMENT_NOTE: Record<UnavailableEnvironment, string> = {
  offline: '运行环境离线：发送时服务端仍会重新校验目标，离线会导致本次提交失败。',
  revoked: '运行环境已撤销：发送时服务端会拒绝，请先在 Bot 管理中修改目标。',
  unknown: '运行环境不存在或不属于当前账号：发送时服务端会拒绝，请先在 Bot 管理中修改目标。',
}

export function BotList({
  baseId,
  groupName,
  bots,
  selectedBotId,
  environments,
  error,
  canRetry,
  onSelect,
  onRetry,
}: BotListProps) {
  if (error) {
    return (
      <div className={styles.loadFailure}>
        <p role="alert" className={styles.error}>
          {error}
        </p>
        {canRetry && <Button onClick={onRetry}>重试加载 Bot 列表</Button>}
      </div>
    )
  }
  if (bots === null) {
    return (
      <p role="status" className={styles.inlineStatus}>
        正在加载 Bot 列表…
      </p>
    )
  }
  if (bots.length === 0) {
    return (
      <Empty title="暂无 Bot">
        <span>先在「Bot 管理」保存一个 Bot，再从这里开始对话。</span>
      </Empty>
    )
  }
  return (
    <fieldset className={styles.group}>
      <legend>Bot</legend>
      <ul className={styles.options}>
        {bots.map((bot) => {
          const blocked: BlockedStatus | null = bot.status === 'enabled' ? null : bot.status
          const environment = environmentState(environments, bot.environment_id)
          const environmentUnavailable: UnavailableEnvironment | null =
            environment === 'loading' || environment === 'online' ? null : environment
          const blockedId = `${baseId}-${bot.id}-blocked`
          const environmentId = `${baseId}-${bot.id}-environment`
          const describedBy =
            [blocked ? blockedId : '', environmentUnavailable ? environmentId : '']
              .filter(Boolean)
              .join(' ') || undefined
          return (
            <li key={bot.id}>
              <label className={styles.optionRow} data-status={bot.status}>
                <input
                  type="radio"
                  name={groupName}
                  value={bot.id}
                  checked={bot.id === selectedBotId}
                  disabled={blocked !== null}
                  aria-describedby={describedBy}
                  onChange={() => onSelect(bot.id)}
                />
                <span className={styles.optionBody}>
                  <span className={styles.optionTitle}>
                    <strong>{bot.name}</strong>
                    <Badge tone={STATUS_TONE[bot.status]}>{STATUS_LABEL[bot.status]}</Badge>
                    {environmentUnavailable && (
                      <Badge tone={ENVIRONMENT_TONE[environmentUnavailable]}>
                        {ENVIRONMENT_LABEL[environmentUnavailable]}
                      </Badge>
                    )}
                  </span>
                  <span className={styles.optionMeta}>
                    <span>{`${bot.environment_id} · ${bot.instance_id}`}</span>
                    <code>{bot.directory}</code>
                    <span>{`${bot.model.provider_id} / ${bot.model.id} · ${bot.model.variant}`}</span>
                  </span>
                  {blocked && (
                    <span id={blockedId} className={styles.optionReason}>
                      {BLOCKED_REASON[blocked]}
                    </span>
                  )}
                  {!blocked && environmentUnavailable && (
                    <span id={environmentId} className={styles.optionReason}>
                      {ENVIRONMENT_NOTE[environmentUnavailable]}
                    </span>
                  )}
                </span>
              </label>
            </li>
          )
        })}
      </ul>
    </fieldset>
  )
}
