import { Button, Empty } from '@clowder/ui'
import { RefreshCw, ChevronLeft } from 'lucide-react'
import type { ChatSession } from './Chat'
import { sessionTitle, type SessionsFailure } from './botChatContract'
import styles from './BotSessionPicker.module.css'

export interface BotSessionListProps {
  baseId: string
  groupName: string
  sessions: ChatSession[] | null
  selectedSessionId: string | null
  loading: boolean
  error: SessionsFailure | null
  onSelect: (id: string) => void
  onRetry: () => void
  onBackToBotList: () => void
}

const NO_SNAPSHOT = '服务端未提供该会话的 Bot 快照，无法从这里继续。'

export function BotSessionList({
  baseId,
  groupName,
  sessions,
  selectedSessionId,
  loading,
  error,
  onSelect,
  onRetry,
  onBackToBotList,
}: BotSessionListProps) {
  return (
    <fieldset className={styles.group}>
      <legend>历史会话</legend>
      {error ? (
        <div className={styles.loadFailure}>
          <p role="alert" className={styles.error}>
            {error.message}
          </p>
          {error.kind === 'not_found' && (
            <Button onClick={onBackToBotList}>
              <ChevronLeft aria-hidden />
              重新选择 Bot
            </Button>
          )}
          {error.kind === 'transient' && (
            <Button onClick={onRetry}>
              <RefreshCw aria-hidden />
              重试加载历史会话
            </Button>
          )}
        </div>
      ) : sessions === null ? (
        <p role="status" className={styles.inlineStatus}>
          正在加载历史会话…
        </p>
      ) : sessions.length === 0 ? (
        <Empty title="没有可继续的历史会话">
          <span>该 Bot 还没有历史会话，无法继续最近会话；请选择「新建会话」。</span>
        </Empty>
      ) : (
        <ul className={styles.options} aria-busy={loading || undefined}>
          {sessions.map((session) => {
            const missingSnapshot = session.bot_snapshot === null
            const snapshotId = `${baseId}-${session.id}-snapshot`
            return (
              <li key={session.id}>
                <label className={styles.optionRow}>
                  <input
                    type="radio"
                    name={groupName}
                    value={session.id}
                    checked={session.id === selectedSessionId}
                    disabled={missingSnapshot}
                    aria-describedby={missingSnapshot ? snapshotId : undefined}
                    onChange={() => onSelect(session.id)}
                  />
                  <span className={styles.optionBody}>
                    <span className={styles.optionTitle}>
                      <strong>{sessionTitle(session)}</strong>
                    </span>
                    <span className={styles.optionMeta}>
                      <span>{`${session.device_name} · ${session.system_account} · ${session.instance_id}`}</span>
                      <code>{session.canonical_directory}</code>
                      <span>
                        {session.bot_snapshot
                          ? `${session.bot_snapshot.provider_id} / ${session.bot_snapshot.model_id} · ${session.bot_snapshot.variant} · 快照 v${session.bot_snapshot.version}`
                          : '未提供快照'}
                      </span>
                    </span>
                    {missingSnapshot && (
                      <span id={snapshotId} className={styles.optionReason}>
                        {NO_SNAPSHOT}
                      </span>
                    )}
                  </span>
                </label>
              </li>
            )
          })}
        </ul>
      )}
    </fieldset>
  )
}
