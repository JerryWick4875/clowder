import { Button } from '@clowder/ui'
import { useCallback, useEffect, useId, useRef, useState } from 'react'
import {
  parseSession,
  type BotChatSelection,
  type ChatSession,
} from './Chat'
import type { BotSessionChoice as BotSessionChoiceValue } from './botChatContract'
import {
  parseBotList,
  parseBotSessionList,
  readJsonBody,
  sessionTitle,
  type PickerBot,
  type SessionsFailure,
} from './botChatContract'
import type { TargetEnvironment } from './TargetSelection'
import { MEMORY_LABEL } from './botApi'
import { BotList } from './BotList'
import { BotSessionChoice } from './BotSessionChoice'
import { BotSessionList } from './BotSessionList'
import styles from './BotSessionPicker.module.css'

export interface BotSessionPickerProps {
  connection: 'connecting' | 'connected' | 'reconnecting'
  environments: TargetEnvironment[] | null
  /** Reports the complete explicit choice, or null while it is still incomplete. */
  onSelectionChange: (selection: BotChatSelection | null) => void
  /** Only the active Bot entry can switch back to a normal target. */
  onExit?: () => void
  onSessionExpired: () => void
}

const LIST_FAULT = '服务暂时不可用，无法加载 Bot 列表，请稍后重试。'
const LIST_NETWORK_FAULT = '无法连接服务器，加载 Bot 列表失败，请检查网络后重试。'
const LIST_FORBIDDEN = '当前账号没有权限访问 Bot，无法加载 Bot 列表。'
const SESSIONS_FAULT = '服务暂时不可用，无法加载历史会话，请稍后重试。'
const SESSIONS_NETWORK_FAULT = '无法连接服务器，加载历史会话失败，请检查网络后重试。'
const SESSIONS_FORBIDDEN = '当前账号没有权限读取该 Bot 的历史会话。'
const SESSIONS_NOT_FOUND = 'Bot 不存在或不属于当前账号，无法读取历史会话；请重新选择 Bot。'
const REALTIME_OFFLINE = '实时连接已断开，运行环境状态可能已过期；恢复后再发送。'

export function BotSessionPicker({
  connection,
  environments,
  onSelectionChange,
  onExit,
  onSessionExpired,
}: BotSessionPickerProps) {
  const baseId = useId()
  const [bots, setBots] = useState<PickerBot[] | null>(null)
  const [listError, setListError] = useState('')
  const [listReload, setListReload] = useState(0)
  const [botId, setBotId] = useState<string | null>(null)
  const [choice, setChoice] = useState<BotSessionChoiceValue | null>(null)
  const [sessionId, setSessionId] = useState<string | null>(null)
  const [sessions, setSessions] = useState<ChatSession[] | null>(null)
  const [sessionsLoading, setSessionsLoading] = useState(false)
  const [sessionsError, setSessionsError] = useState<SessionsFailure | null>(null)
  const [sessionsReload, setSessionsReload] = useState(0)
  const sessionsRequest = useRef(0)
  const sessionIdRef = useRef<string | null>(null)
  sessionIdRef.current = sessionId
  const onChangeRef = useRef(onSelectionChange)
  onChangeRef.current = onSelectionChange
  const lastEmitted = useRef<string | undefined>(undefined)

  const emit = useCallback((selection: BotChatSelection | null) => {
    const key = JSON.stringify(selection)
    if (lastEmitted.current === key) return
    lastEmitted.current = key
    onChangeRef.current(selection)
  }, [])

  useEffect(() => {
    let cancelled = false
    setListError('')
    async function loadBots() {
      try {
        const response = await fetch('/api/bots', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (response.status === 403) {
          setBots(null)
          setListError(LIST_FORBIDDEN)
          return
        }
        if (!response.ok) {
          setBots(null)
          setListError(LIST_FAULT)
          return
        }
        const data = await readJsonBody(response)
        if (cancelled) return
        const parsed = parseBotList(data)
        if (!parsed) {
          setBots(null)
          setListError(LIST_FAULT)
          return
        }
        setBots(parsed)
      } catch {
        if (cancelled) return
        setBots(null)
        setListError(LIST_NETWORK_FAULT)
      }
    }
    void loadBots()
    return () => {
      cancelled = true
    }
  }, [listReload, onSessionExpired])

  // The owner-scoped session list is only needed for recent_session and is
  // re-read whenever that choice is made again (the previous list is dropped
  // on re-entry, see chooseChoice), so a stale or failed list is never offered.
  useEffect(() => {
    if (!botId || choice !== 'recent_session') return
    const requestedBotId = botId
    let cancelled = false
    const request = ++sessionsRequest.current
    setSessionsLoading(true)
    setSessionsError(null)
    const transient = (message: string): SessionsFailure => ({ kind: 'transient', message })
    async function loadSessions() {
      try {
        const response = await fetch(`/api/bots/${encodeURIComponent(requestedBotId)}/sessions`, {
          credentials: 'same-origin',
        })
        if (cancelled || request !== sessionsRequest.current) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (response.status === 403) {
          setSessions(null)
          setSessionsError({ kind: 'forbidden', message: SESSIONS_FORBIDDEN })
          return
        }
        if (response.status === 404) {
          setSessions(null)
          setSessionsError({ kind: 'not_found', message: SESSIONS_NOT_FOUND })
          return
        }
        if (!response.ok) {
          setSessions(null)
          setSessionsError(transient(SESSIONS_FAULT))
          return
        }
        const data = await readJsonBody(response)
        if (cancelled || request !== sessionsRequest.current) return
        const parsed = parseBotSessionList(data, parseSession)
        if (!parsed) {
          setSessions(null)
          setSessionsError(transient(SESSIONS_FAULT))
          return
        }
        setSessions(parsed)
        setSessionsError(null)
        // The chosen session must still be offered by the Server's list.
        const chosen = sessionIdRef.current
        if (chosen && !parsed.some((item) => item.id === chosen)) {
          setSessionId(null)
          emit(null)
        }
      } catch {
        if (cancelled || request !== sessionsRequest.current) return
        setSessions(null)
        setSessionsError(transient(SESSIONS_NETWORK_FAULT))
      } finally {
        if (!cancelled && request === sessionsRequest.current) setSessionsLoading(false)
      }
    }
    void loadSessions()
    return () => {
      cancelled = true
    }
  }, [botId, choice, sessionsReload, onSessionExpired, emit])

  const chosenBot = botId ? (bots?.find((item) => item.id === botId) ?? null) : null
  const chosenSession = sessionId ? (sessions?.find((item) => item.id === sessionId) ?? null) : null

  // Every change resets the dependent choices and re-reports the selection, so
  // the composer can never submit a choice the user did not make explicitly.
  function chooseBot(id: string) {
    setBotId(id)
    setChoice(null)
    setSessionId(null)
    setSessions(null)
    setSessionsError(null)
    emit(null)
  }

  function chooseChoice(next: BotSessionChoiceValue) {
    setChoice(next)
    setSessionId(null)
    // Re-entering recent_session drops the previously loaded list first: the
    // fresh read shows its own loading state instead of offering stale rows.
    setSessions(null)
    setSessionsError(null)
    if (next === 'new_session' && botId) emit({ botId, choice: 'new_session' })
    else emit(null)
  }

  function chooseSession(id: string) {
    if (!botId) return
    setSessionId(id)
    emit({ botId, choice: 'recent_session', sessionId: id })
  }

  // Used when the Server reports the Bot itself is gone: the Bot list is
  // re-read and the user starts over from it.
  function backToBotList() {
    setBotId(null)
    setChoice(null)
    setSessionId(null)
    setSessions(null)
    setSessionsError(null)
    // Drop the stale rows too: the list shows its loading state until the
    // re-read answers, so no Bot can be picked from a list that may fail to
    // reload (which would leave a list error next to a ready selection).
    setBots(null)
    setListReload((value) => value + 1)
    emit(null)
  }

  function retryBots() {
    setListReload((value) => value + 1)
  }

  function retrySessions() {
    setSessions(null)
    setSessionsError(null)
    setSessionsReload((value) => value + 1)
  }

  const botGroupLabel = `${baseId}-bot`
  const choiceGroupLabel = `${baseId}-choice`
  const sessionGroupLabel = `${baseId}-session`

  return (
    <section className={styles.root} aria-label="Bot 会话">
      <div className={styles.header}>
        <h2>用 Bot 开始对话</h2>
        <p className={styles.note}>
          选择 Bot 后明确选择新建会话或继续最近会话。发送时由服务端按 Bot
          配置重新校验目标；这里不能修改 Bot 的运行环境、实例、目录或模型。
        </p>
      </div>
      {connection === 'reconnecting' && (
        <p role="status" className={styles.notice}>
          {REALTIME_OFFLINE}
        </p>
      )}

      <BotList
        baseId={baseId}
        groupName={botGroupLabel}
        bots={bots}
        selectedBotId={botId}
        environments={environments}
        error={listError}
        canRetry={listError !== LIST_FORBIDDEN}
        onSelect={chooseBot}
        onRetry={retryBots}
      />

      {chosenBot && (
        <BotSessionChoice
          groupName={choiceGroupLabel}
          botName={chosenBot.name}
          choice={choice}
          onSelect={chooseChoice}
        />
      )}

      {chosenBot && choice === 'recent_session' && (
        <BotSessionList
          baseId={baseId}
          groupName={sessionGroupLabel}
          sessions={sessions}
          selectedSessionId={sessionId}
          loading={sessionsLoading}
          error={sessionsError}
          onSelect={chooseSession}
          onRetry={retrySessions}
          onBackToBotList={backToBotList}
        />
      )}

      {chosenBot && choice === 'new_session' && (
        <p role="status" className={styles.notice}>
          {`将用 Bot「${chosenBot.name}」新建会话；发送时服务端按其当前默认目标重新校验。`}
        </p>
      )}
      {chosenBot && choice === 'recent_session' && chosenSession?.bot_snapshot && (
        <p role="status" className={styles.notice}>
          {`将继续会话「${sessionTitle(chosenSession)}」，沿用该会话创建时的 Bot 快照（v${chosenSession.bot_snapshot.version}）。`}
          {chosenSession.bot_snapshot.memory_mode && (
            <span>续聊沿用记忆选择「{MEMORY_LABEL[chosenSession.bot_snapshot.memory_mode]}」。</span>
          )}
        </p>
      )}

      {onExit && (
        <div className={styles.rowActions}>
          <Button onClick={onExit}>改用普通目标</Button>
        </div>
      )}
    </section>
  )
}
