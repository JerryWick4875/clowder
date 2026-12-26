import { Badge, Button, Empty, type Tone } from '@clowder/ui'
import { useCallback, useEffect, useId, useRef, useState } from 'react'
import { RefreshCw, ChevronLeft } from 'lucide-react'
import {
  parseSession,
  type BotChatSelection,
  type BotSessionChoice,
  type ChatSession,
} from './Chat'
import type { Bot as BotRecord, BotStatus } from './BotManagement'
import type { TargetEnvironment } from './TargetSelection'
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

// The picker only reads the Bot fields it shows; the lifecycle DTO itself is
// owned by BotManagement and the Server.
type PickerBot = Pick<
  BotRecord,
  'id' | 'name' | 'status' | 'environment_id' | 'instance_id' | 'directory' | 'model'
>

type BlockedStatus = Exclude<BotStatus, 'enabled'>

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

type EnvironmentState = 'loading' | 'online' | 'offline' | 'revoked' | 'unknown'
type UnavailableEnvironment = Exclude<EnvironmentState, 'loading' | 'online'>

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

const LIST_FAULT = '服务暂时不可用，无法加载 Bot 列表，请稍后重试。'
const LIST_NETWORK_FAULT = '无法连接服务器，加载 Bot 列表失败，请检查网络后重试。'
const LIST_FORBIDDEN = '当前账号没有权限访问 Bot，无法加载 Bot 列表。'
const SESSIONS_FAULT = '服务暂时不可用，无法加载历史会话，请稍后重试。'
const SESSIONS_NETWORK_FAULT = '无法连接服务器，加载历史会话失败，请检查网络后重试。'
const SESSIONS_FORBIDDEN = '当前账号没有权限读取该 Bot 的历史会话。'
const SESSIONS_NOT_FOUND = 'Bot 不存在或不属于当前账号，无法读取历史会话；请重新选择 Bot。'
const REALTIME_OFFLINE = '实时连接已断开，运行环境状态可能已过期；恢复后再发送。'
const NO_SNAPSHOT = '服务端未提供该会话的 Bot 快照，无法从这里继续。'

/**
 * History list failures split by what the user can do next: `transient`
 * keeps the retry, `forbidden` only explains, `not_found` offers to pick
 * the Bot again. Mirrors the Bot list, where 403 has no retry either.
 */
type SessionsFailure =
  | { kind: 'transient'; message: string }
  | { kind: 'forbidden'; message: string }
  | { kind: 'not_found'; message: string }

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function parsePickerBot(value: unknown): PickerBot | null {
  if (!isRecord(value)) return null
  if (value.status !== 'enabled' && value.status !== 'disabled' && value.status !== 'deleted') {
    return null
  }
  const model = isRecord(value.model) ? value.model : null
  if (
    !model ||
    typeof model.provider_id !== 'string' ||
    typeof model.id !== 'string' ||
    typeof model.variant !== 'string'
  ) {
    return null
  }
  if (
    typeof value.id !== 'string' ||
    typeof value.name !== 'string' ||
    typeof value.environment_id !== 'string' ||
    typeof value.instance_id !== 'string' ||
    typeof value.directory !== 'string'
  ) {
    return null
  }
  return {
    id: value.id,
    name: value.name,
    status: value.status,
    environment_id: value.environment_id,
    instance_id: value.instance_id,
    directory: value.directory,
    model: { provider_id: model.provider_id, id: model.id, variant: model.variant },
  }
}

function parseBotList(value: unknown): PickerBot[] | null {
  if (!isRecord(value) || !Array.isArray(value.bots)) return null
  const bots: PickerBot[] = []
  for (const entry of value.bots) {
    const bot = parsePickerBot(entry)
    if (!bot) return null
    bots.push(bot)
  }
  return bots
}

function parseBotSessionList(value: unknown): ChatSession[] | null {
  if (!isRecord(value) || !Array.isArray(value.sessions)) return null
  const sessions: ChatSession[] = []
  for (const entry of value.sessions) {
    // The Bot session list reuses the chat session DTO, including the flat
    // `bot_snapshot`; a session that does not parse is a fault, not an empty list.
    const session = parseSession(entry)
    if (!session) return null
    sessions.push(session)
  }
  return sessions
}

function environmentState(
  environments: TargetEnvironment[] | null,
  environmentId: string,
): EnvironmentState {
  if (!environments) return 'loading'
  const found = environments.find((item) => item.id === environmentId)
  return found ? found.status : 'unknown'
}

// A body that is not JSON is a malformed response (a service-side fault),
// not a transport failure; the callers' parsers already reject `null`.
async function readJsonBody(response: Response): Promise<unknown> {
  try {
    return await response.json()
  } catch {
    return null
  }
}

function sessionTitle(session: ChatSession): string {
  return session.first_message?.trim() || '尚无消息'
}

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
  const [choice, setChoice] = useState<BotSessionChoice | null>(null)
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
        const parsed = parseBotSessionList(data)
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

  function chooseChoice(next: BotSessionChoice) {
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

      {listError ? (
        <div className={styles.loadFailure}>
          <p role="alert" className={styles.error}>
            {listError}
          </p>
          {listError !== LIST_FORBIDDEN && (
            <Button onClick={() => setListReload((value) => value + 1)}>重试加载 Bot 列表</Button>
          )}
        </div>
      ) : bots === null ? (
        <p role="status" className={styles.inlineStatus}>
          正在加载 Bot 列表…
        </p>
      ) : bots.length === 0 ? (
        <Empty title="暂无 Bot">
          <span>先在「Bot 管理」保存一个 Bot，再从这里开始对话。</span>
        </Empty>
      ) : (
        <fieldset className={styles.group}>
          <legend>Bot</legend>
          <ul className={styles.options}>
            {bots.map((bot) => {
              const blocked: BlockedStatus | null =
                bot.status === 'enabled' ? null : bot.status
              const environment = environmentState(environments, bot.environment_id)
              const environmentUnavailable: UnavailableEnvironment | null =
                environment === 'loading' || environment === 'online' ? null : environment
              const blockedId = `${baseId}-${bot.id}-blocked`
              const environmentId = `${baseId}-${bot.id}-environment`
              const describedBy = [blocked ? blockedId : '', environmentUnavailable ? environmentId : '']
                .filter(Boolean)
                .join(' ') || undefined
              return (
                <li key={bot.id}>
                  <label className={styles.optionRow} data-status={bot.status}>
                    <input
                      type="radio"
                      name={botGroupLabel}
                      value={bot.id}
                      checked={bot.id === botId}
                      disabled={blocked !== null}
                      aria-describedby={describedBy}
                      onChange={() => chooseBot(bot.id)}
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
      )}

      {chosenBot && (
        <fieldset className={styles.group}>
          <legend>会话</legend>
          <ul className={styles.options}>
            <li>
              <label className={styles.optionRow}>
                <input
                  type="radio"
                  name={choiceGroupLabel}
                  value="new_session"
                  checked={choice === 'new_session'}
                  onChange={() => chooseChoice('new_session')}
                />
                <span className={styles.optionBody}>
                  <span className={styles.optionTitle}>
                    <strong>新建会话</strong>
                  </span>
                  <span className={styles.optionMeta}>
                    按 Bot「{chosenBot.name}」当前默认目标新建会话，发送前由服务端重新校验。
                  </span>
                </span>
              </label>
            </li>
            <li>
              <label className={styles.optionRow}>
                <input
                  type="radio"
                  name={choiceGroupLabel}
                  value="recent_session"
                  checked={choice === 'recent_session'}
                  onChange={() => chooseChoice('recent_session')}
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
      )}

      {chosenBot && choice === 'recent_session' && (
        <fieldset className={styles.group}>
          <legend>历史会话</legend>
          {sessionsError ? (
            <div className={styles.loadFailure}>
              <p role="alert" className={styles.error}>
                {sessionsError.message}
              </p>
              {sessionsError.kind === 'not_found' && (
                <Button onClick={backToBotList}>
                  <ChevronLeft aria-hidden />
                  重新选择 Bot
                </Button>
              )}
              {sessionsError.kind === 'transient' && (
                <Button onClick={retrySessions}>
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
            <ul className={styles.options} aria-busy={sessionsLoading || undefined}>
              {sessions.map((session) => {
                const missingSnapshot = session.bot_snapshot === null
                const snapshotId = `${baseId}-${session.id}-snapshot`
                return (
                  <li key={session.id}>
                    <label className={styles.optionRow}>
                      <input
                        type="radio"
                        name={sessionGroupLabel}
                        value={session.id}
                        checked={session.id === sessionId}
                        disabled={missingSnapshot}
                        aria-describedby={missingSnapshot ? snapshotId : undefined}
                        onChange={() => chooseSession(session.id)}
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
      )}

      {chosenBot && choice === 'new_session' && (
        <p role="status" className={styles.notice}>
          {`将用 Bot「${chosenBot.name}」新建会话；发送时服务端按其当前默认目标重新校验。`}
        </p>
      )}
      {chosenBot && choice === 'recent_session' && chosenSession?.bot_snapshot && (
        <p role="status" className={styles.notice}>
          {`将继续会话「${sessionTitle(chosenSession)}」，沿用该会话创建时的 Bot 快照（v${chosenSession.bot_snapshot.version}）。`}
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
