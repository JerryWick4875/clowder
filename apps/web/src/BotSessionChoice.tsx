import type { BotSessionChoice as BotSessionChoiceValue } from './botChatContract'
import styles from './BotSessionPicker.module.css'

export interface BotSessionChoiceProps {
  groupName: string
  botName: string
  choice: BotSessionChoiceValue | null
  onSelect: (choice: BotSessionChoiceValue) => void
}

export function BotSessionChoice({
  groupName,
  botName,
  choice,
  onSelect,
}: BotSessionChoiceProps) {
  return (
    <fieldset className={styles.group}>
      <legend>会话</legend>
      <ul className={styles.options}>
        <li>
          <label className={styles.optionRow}>
            <input
              type="radio"
              name={groupName}
              value="new_session"
              checked={choice === 'new_session'}
              onChange={() => onSelect('new_session')}
            />
            <span className={styles.optionBody}>
              <span className={styles.optionTitle}>
                <strong>新建会话</strong>
              </span>
              <span className={styles.optionMeta}>
                按 Bot「{botName}」当前默认目标新建会话，发送前由服务端重新校验。
              </span>
            </span>
          </label>
        </li>
        <li>
          <label className={styles.optionRow}>
            <input
              type="radio"
              name={groupName}
              value="recent_session"
              checked={choice === 'recent_session'}
              onChange={() => onSelect('recent_session')}
            />
            <span className={styles.optionBody}>
              <span className={styles.optionTitle}>
                <strong>继续最近会话</strong>
              </span>
              <span className={styles.optionMeta}>
                从该 Bot 的历史会话中选择一个继续，沿用该会话创建时的 Bot 快照。
              </span>
            </span>
          </label>
        </li>
      </ul>
    </fieldset>
  )
}
