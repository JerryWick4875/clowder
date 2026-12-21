import { AlertDialog, Badge, Button, Empty, Input, Textarea, type Tone } from '@clowder/ui'
import { useEffect, useRef, useState, type FormEvent } from 'react'
import { TargetSelection, type ChatTarget, type TargetEnvironment } from './TargetSelection'
import styles from './BotManagement.module.css'

export type BotStatus = 'enabled' | 'disabled' | 'deleted'

export interface BotModel {
  provider_id: string
  id: string
  variant: string
}

export interface Bot {
  id: string
  name: string
  environment_id: string
  instance_id: string
  directory: string
  canonical_directory: string
  connection_generation: number
  model: BotModel
  prompt: string
  status: BotStatus
  version: number
  deleted_at: number | null
  created_at: number
  updated_at: number
}

// The server applies deny_unknown_fields to Bot payloads, so only these keys
// may ever be sent for a Bot configuration.
interface BotConfigPayload {
  name: string
  environment_id: string
  instance_id: string
  directory: string
  connection_generation: number
  model: BotModel
  prompt: string
}

// `session` changes on every open so the embedded TargetSelection remounts
// with a clean state instead of keeping a previous draft's validated target.
type Editor = { mode: 'create'; session: number } | { mode: 'edit'; bot: Bot; session: number }
type LifecycleAction = 'disable' | 'enable' | 'delete'
type WriteAction = 'create' | 'update' | LifecycleAction
type PendingWrite = { kind: 'editor' } | { kind: 'lifecycle'; id: string; action: LifecycleAction }

export interface BotManagementProps {
  environments: TargetEnvironment[] | null
  csrfToken: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  onSessionExpired: () => void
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

const EDIT_ENVIRONMENT_ERROR: Record<UnavailableEnvironment, string> = {
  offline: '该 Bot 的运行环境已离线，保存前无法通过目标校验；恢复在线后再试。',
  revoked: '该 Bot 的运行环境已撤销，保存前无法通过目标校验；请重新选择目标。',
  unknown: '该 Bot 的运行环境已不存在，保存前无法通过目标校验；请重新选择目标。',
}

const ACTION_LABEL: Record<WriteAction, string> = {
  create: '创建',
  update: '保存',
  disable: '禁用',
  enable: '启用',
  delete: '删除',
}

const BUSY_LABEL: Record<LifecycleAction, string> = {
  disable: '正在禁用…',
  enable: '正在启用…',
  delete: '正在删除…',
}

const SUCCESS_NOTICE: Record<LifecycleAction, (name: string) => string> = {
  disable: (name) => `已禁用 Bot「${name}」，不能再用于新会话；已有会话不受影响。`,
  enable: (name) => `已启用 Bot「${name}」，可以再次用于新会话。`,
  delete: (name) => `已删除 Bot「${name}」；历史会话保留，名称继续占用。`,
}

const LIST_FAULT = '服务暂时不可用，无法加载 Bot 列表，请稍后重试。'
const LIST_NETWORK_FAULT = '无法连接服务器，加载 Bot 列表失败，请检查网络后重试。'
const LIST_FORBIDDEN = '当前账号没有权限管理 Bot，无法加载 Bot 列表。'
const FORBIDDEN = '当前账号没有权限管理 Bot，操作被拒绝。'
const NOT_FOUND_LIST = 'Bot 不存在或不属于当前账号，已刷新列表。'
const NOT_FOUND_FORM =
  'Bot 或运行环境不存在或不属于当前账号，已刷新列表；请重新选择目标后再试。'
const VERSION_CONFLICT =
  '版本冲突：该 Bot 已在其他页面被修改，本次未保存、未覆盖较新的配置；列表已刷新，请取消后重新打开。'
const BOT_DELETED = '该 Bot 已删除，不能再编辑、启用或删除；已刷新列表。'
const NAME_TAKEN = '名称已被其他 Bot 占用（已删除 Bot 的名称继续占用），请换一个名称。'
const INVALID_NAME = '名称无效：需为 1–128 个字符，首尾不能有空白，且不能包含控制字符。'
const INVALID_PROMPT = '提示词无效：不能包含空字符，且最多 4096 字节。'
const INVALID_REQUEST = '请求无效，请检查输入后重试。'
const CONFLICT = '操作冲突，已刷新列表，请核对后重试。'
const RATE_LIMITED = '操作过于频繁，请稍后重试。'
const RESPONSE_UNREADABLE =
  'Bot 可能已在服务端更新，但响应无法解析；已刷新列表，请核对后重试。'
const REALTIME_OFFLINE = '实时连接已断开，运行环境目录可能已过期；重连前无法校验新的目标。'
const WRITE_BUSY_HINT = '正在提交，完成前暂不能执行其他修改。'

// Target-check failures keep the server's existing error codes.
const TARGET_ERRORS: Record<string, string> = {
  environment_offline: '运行环境已离线，无法校验 Bot 目标；恢复在线后再试。',
  environment_revoked: '运行环境已撤销，无法校验 Bot 目标，请重新选择。',
  environment_unavailable: '运行环境当前不可用或未完成配对，无法校验 Bot 目标，请稍后重试。',
  target_unavailable: '目标运行环境当前不可用或连接已断开，请稍后重试。',
  target_timeout: '目标校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。',
  target_generation_mismatch: '运行环境连接代次已变化，请重新校验目录后再保存。',
  target_mismatch: '返回结果与提交的目标不一致，已停止保存，请重新校验目录。',
  invalid_directory: '工作目录无效、不存在或不在该实例允许的范围内，请重新校验目录。',
  invalid_target: '目标配置无效，请重新选择实例、目录或模型。',
  model_unavailable: '所选模型或思考强度在该目录不可用，请重新校验并选择。',
  concurrency_limit_exceeded: '目标校验过于频繁，请稍后重试。',
}

const MAX_PROMPT_BYTES = 4096

interface WriteFailure {
  field?: 'name' | 'prompt'
  message: string
  reload?: boolean
  drop?: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function parseBotStatus(value: unknown): BotStatus | null {
  return value === 'enabled' || value === 'disabled' || value === 'deleted' ? value : null
}

function parseBotModel(value: unknown): BotModel | null {
  if (!isRecord(value)) return null
  if (
    typeof value.provider_id !== 'string' ||
    typeof value.id !== 'string' ||
    typeof value.variant !== 'string'
  ) {
    return null
  }
  return { provider_id: value.provider_id, id: value.id, variant: value.variant }
}

function parseBot(value: unknown): Bot | null {
  if (!isRecord(value)) return null
  const status = parseBotStatus(value.status)
  const model = parseBotModel(value.model)
  if (!status || !model) return null
  if (
    typeof value.id !== 'string' ||
    typeof value.name !== 'string' ||
    typeof value.environment_id !== 'string' ||
    typeof value.instance_id !== 'string' ||
    typeof value.directory !== 'string' ||
    typeof value.canonical_directory !== 'string' ||
    typeof value.prompt !== 'string' ||
    typeof value.version !== 'number' ||
    typeof value.created_at !== 'number' ||
    typeof value.updated_at !== 'number'
  ) {
    return null
  }
  if (
    typeof value.connection_generation !== 'number' ||
    !Number.isSafeInteger(value.connection_generation) ||
    value.connection_generation <= 0
  ) {
    return null
  }
  if (value.deleted_at !== null && typeof value.deleted_at !== 'number') return null
  return {
    id: value.id,
    name: value.name,
    environment_id: value.environment_id,
    instance_id: value.instance_id,
    directory: value.directory,
    canonical_directory: value.canonical_directory,
    connection_generation: value.connection_generation,
    model,
    prompt: value.prompt,
    status,
    version: value.version,
    deleted_at: value.deleted_at,
    created_at: value.created_at,
    updated_at: value.updated_at,
  }
}

function parseBotList(value: unknown): Bot[] | null {
  if (!isRecord(value) || !Array.isArray(value.bots)) return null
  const bots: Bot[] = []
  for (const entry of value.bots) {
    const bot = parseBot(entry)
    if (!bot) return null
    bots.push(bot)
  }
  return bots
}

function parseBotEnvelope(value: unknown): Bot | null {
  return isRecord(value) ? parseBot(value.bot) : null
}

// ChatTarget carries display-only fields (canonicalDirectory, deviceName,
// systemAccount, toolLabel) that the Bot API must never receive.
function configFromTarget(target: ChatTarget, name: string, prompt: string): BotConfigPayload {
  return {
    name,
    environment_id: target.environmentId,
    instance_id: target.instanceId,
    directory: target.directory,
    connection_generation: target.connectionGeneration,
    model: {
      provider_id: target.model.provider_id,
      id: target.model.id,
      variant: target.model.variant,
    },
    prompt,
  }
}

function configFromBot(bot: Bot, name: string, prompt: string): BotConfigPayload {
  return {
    name,
    environment_id: bot.environment_id,
    instance_id: bot.instance_id,
    directory: bot.directory,
    connection_generation: bot.connection_generation,
    model: { ...bot.model },
    prompt,
  }
}

function environmentState(
  environments: TargetEnvironment[] | null,
  environmentId: string,
): EnvironmentState {
  if (!environments) return 'loading'
  const found = environments.find((item) => item.id === environmentId)
  return found ? found.status : 'unknown'
}

function promptFormatError(prompt: string): string | null {
  if (prompt.includes('\0')) return INVALID_PROMPT
  if (new TextEncoder().encode(prompt).length > MAX_PROMPT_BYTES) return INVALID_PROMPT
  return null
}

function formatTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '未知'
  return new Date(seconds * 1000).toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  })
}

async function readErrorCode(response: Response): Promise<string | null> {
  try {
    const data: unknown = await response.json()
    return isRecord(data) && typeof data.error === 'string' ? data.error : null
  } catch {
    return null
  }
}

async function readJson(response: Response): Promise<unknown> {
  try {
    return await response.json()
  } catch {
    return null
  }
}

function classifyWriteError(
  status: number,
  code: string | null,
  action: WriteAction,
): WriteFailure {
  if (status === 403) return { message: FORBIDDEN }
  if (status === 404) {
    return {
      message: action === 'update' ? NOT_FOUND_FORM : NOT_FOUND_LIST,
      reload: true,
    }
  }
  // Bot-specific lifecycle and field codes win over the shared target-check
  // vocabulary, which keeps the server's existing statuses for the rest.
  switch (code) {
    case 'bot_version_conflict':
      return { message: VERSION_CONFLICT, reload: true }
    case 'bot_deleted':
      return { message: BOT_DELETED, reload: true, drop: true }
    case 'name_taken':
      return { field: 'name', message: NAME_TAKEN }
    case 'invalid_name':
      return { field: 'name', message: INVALID_NAME }
    case 'invalid_prompt':
      return { field: 'prompt', message: INVALID_PROMPT }
    default:
      break
  }
  const targetError = code ? (TARGET_ERRORS[code] ?? null) : null
  if (targetError) return { message: targetError }
  if (status === 400) {
    return { message: code === 'invalid_bot' ? 'Bot 配置无效，请检查名称、目标与模型后重试。' : INVALID_REQUEST }
  }
  if (status === 409) return { message: CONFLICT, reload: true }
  if (status === 422) return { message: INVALID_REQUEST }
  if (status === 429) return { message: RATE_LIMITED }
  return { message: `服务暂时不可用，${ACTION_LABEL[action]} Bot 失败，请稍后重试。` }
}

export function BotManagement({
  environments,
  csrfToken,
  connection,
  onSessionExpired,
}: BotManagementProps) {
  const [bots, setBots] = useState<Bot[] | null>(null)
  const [listError, setListError] = useState('')
  const [listReload, setListReload] = useState(0)
  const [editor, setEditor] = useState<Editor | null>(null)
  const [name, setName] = useState('')
  const [prompt, setPrompt] = useState('')
  const [draftTarget, setDraftTarget] = useState<ChatTarget | null>(null)
  const [revalidating, setRevalidating] = useState(false)
  const [overrideTarget, setOverrideTarget] = useState<ChatTarget | null>(null)
  const [nameError, setNameError] = useState('')
  const [promptError, setPromptError] = useState('')
  const [formError, setFormError] = useState('')
  const [listActionError, setListActionError] = useState('')
  const [notice, setNotice] = useState('')
  const [pendingWrite, setPendingWrite] = useState<PendingWrite | null>(null)
  // State updates are asynchronous, so a ref lock is what actually keeps a
  // second submit in the same tick from sending a duplicate request.
  const writeLock = useRef(false)
  const editorSession = useRef(0)
  // Latest edited bot for use inside async loaders (declared before the list
  // effect that consults it; the value is assigned on every render below).
  const editingRef = useRef<Bot | null>(null)
  const mounted = useRef(true)
  const nameInput = useRef<HTMLInputElement>(null)

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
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
          setListError(LIST_FORBIDDEN)
          return
        }
        if (!response.ok) {
          setListError(LIST_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (cancelled) return
        const parsed = parseBotList(data)
        if (!parsed) {
          setListError(LIST_FAULT)
          return
        }
        setBots(parsed)
        // A refreshed list that reports the edited bot as deleted makes the
        // open editor read-only; drop it instead of leaving a writable form.
        const open = editingRef.current
        if (open && parsed.some((item) => item.id === open.id && item.status === 'deleted')) {
          resetEditor()
        }
      } catch {
        if (cancelled) return
        setListError(LIST_NETWORK_FAULT)
      }
    }
    void loadBots()
    return () => {
      cancelled = true
    }
  }, [listReload, onSessionExpired])

  const editorOpen = editor !== null
  useEffect(() => {
    if (editorOpen) nameInput.current?.focus()
  }, [editorOpen])

  const editing = editor?.mode === 'edit' ? editor.bot : null
  editingRef.current = editing
  // Soft-deleted Bots are read-only: an editor that points at one (by snapshot
  // or by the refreshed list) is neither rendered nor allowed to submit.
  const editedBotDeleted =
    editing !== null &&
    (editing.status === 'deleted' ||
      bots?.some((item) => item.id === editing.id && item.status === 'deleted') === true)
  const realtimeUsable = connection !== 'reconnecting'
  const submitting = pendingWrite !== null
  const editorSubmitting = submitting && pendingWrite.kind === 'editor'
  const pendingLifecycle =
    pendingWrite?.kind === 'lifecycle' ? pendingWrite : null
  // Editing keeps the stored target unless the user explicitly re-validates one.
  const useExistingTarget = editing !== null && !revalidating
  const effectiveTarget = editor === null ? null : editing ? overrideTarget : draftTarget
  const canSubmit =
    editor !== null &&
    !editedBotDeleted &&
    name.trim().length > 0 &&
    (useExistingTarget || effectiveTarget !== null)
  // Unsaved input (or a freshly validated target) must not be dropped silently
  // when the user switches to another bot or starts a new one.
  const dirty =
    editor !== null &&
    (editing
      ? name !== editing.name || prompt !== editing.prompt || overrideTarget !== null
      : name !== '' || prompt !== '' || draftTarget !== null)

  function mergeBot(bot: Bot) {
    setBots((current) => {
      if (current === null) return [bot]
      return current.some((item) => item.id === bot.id)
        ? current.map((item) => (item.id === bot.id ? bot : item))
        : [bot, ...current]
    })
    if (editingRef.current?.id !== bot.id) return
    if (bot.status === 'deleted') {
      resetEditor()
      return
    }
    // A lifecycle change on the bot being edited only moves its version, so
    // the open form stays usable with the fresh expected_version.
    setEditor((current) =>
      current?.mode === 'edit' && current.bot.id === bot.id
        ? { mode: 'edit', bot, session: current.session }
        : current,
    )
  }

  function resetEditor() {
    setEditor(null)
    setName('')
    setPrompt('')
    setDraftTarget(null)
    setRevalidating(false)
    setOverrideTarget(null)
    setNameError('')
    setPromptError('')
    setFormError('')
  }

  function openCreate() {
    if (writeLock.current) return
    resetEditor()
    setListActionError('')
    setNotice('')
    setEditor({ mode: 'create', session: (editorSession.current += 1) })
  }

  function openEdit(bot: Bot) {
    if (writeLock.current || bot.status === 'deleted') return
    resetEditor()
    setListActionError('')
    setNotice('')
    setEditor({ mode: 'edit', bot, session: (editorSession.current += 1) })
    setName(bot.name)
    setPrompt(bot.prompt)
  }

  function closeEditor() {
    if (writeLock.current) return
    resetEditor()
  }

  async function runWrite(key: PendingWrite, request: () => Promise<void>) {
    if (writeLock.current) return
    writeLock.current = true
    setPendingWrite(key)
    try {
      await request()
    } finally {
      writeLock.current = false
      if (mounted.current) setPendingWrite(null)
    }
  }

  function applyFailure(failure: WriteFailure, scope: 'form' | 'list') {
    if (failure.reload) setListReload((value) => value + 1)
    if (scope === 'list') {
      setListActionError(failure.message)
      return
    }
    if (failure.drop) {
      // The editor can no longer target this Bot, so the outcome moves to the
      // list instead of vanishing together with the closed form.
      resetEditor()
      setListActionError(failure.message)
      return
    }
    setNameError(failure.field === 'name' ? failure.message : '')
    setPromptError(failure.field === 'prompt' ? failure.message : '')
    setFormError(failure.field ? '' : failure.message)
  }

  function writeRequest(
    path: string,
    method: 'POST' | 'PATCH' | 'DELETE',
    payload: unknown,
  ): Promise<Response> {
    return fetch(path, {
      method,
      credentials: 'same-origin',
      headers: {
        'Content-Type': 'application/json',
        'X-CSRF-Token': csrfToken,
      },
      body: JSON.stringify(payload),
    })
  }

  async function createBot(payload: BotConfigPayload) {
    setNameError('')
    setPromptError('')
    setFormError('')
    setListActionError('')
    setNotice('')
    try {
      const response = await writeRequest('/api/bots', 'POST', payload)
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.status === 201) {
        const bot = parseBotEnvelope(await readJson(response))
        if (!mounted.current) return
        if (!bot) {
          setFormError(RESPONSE_UNREADABLE)
          setListReload((value) => value + 1)
          return
        }
        mergeBot(bot)
        setNotice(`已创建 Bot「${bot.name}」。`)
        resetEditor()
        return
      }
      const failure = classifyWriteError(
        response.status,
        await readErrorCode(response),
        'create',
      )
      if (!mounted.current) return
      applyFailure(failure, 'form')
    } catch {
      if (!mounted.current) return
      setFormError(`无法连接服务器，${ACTION_LABEL.create} Bot 失败，请检查网络后重试。`)
    }
  }

  async function updateBot(bot: Bot, payload: BotConfigPayload & { expected_version: number }) {
    setNameError('')
    setPromptError('')
    setFormError('')
    setListActionError('')
    setNotice('')
    try {
      const response = await writeRequest(
        `/api/bots/${encodeURIComponent(bot.id)}`,
        'PATCH',
        payload,
      )
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.ok) {
        const updated = parseBotEnvelope(await readJson(response))
        if (!mounted.current) return
        if (!updated) {
          setFormError(RESPONSE_UNREADABLE)
          setListReload((value) => value + 1)
          return
        }
        mergeBot(updated)
        setNotice(`已保存 Bot「${updated.name}」的修改。`)
        resetEditor()
        return
      }
      const failure = classifyWriteError(
        response.status,
        await readErrorCode(response),
        'update',
      )
      if (!mounted.current) return
      applyFailure(failure, 'form')
    } catch {
      if (!mounted.current) return
      setFormError(`无法连接服务器，${ACTION_LABEL.update} Bot 失败，请检查网络后重试。`)
    }
  }

  async function changeLifecycle(bot: Bot, action: LifecycleAction) {
    setListActionError('')
    setNotice('')
    // disable, enable and delete all carry only expected_version; DELETE
    // sends it as a JSON body like the other mutations.
    const path =
      action === 'delete'
        ? `/api/bots/${encodeURIComponent(bot.id)}`
        : `/api/bots/${encodeURIComponent(bot.id)}/${action}`
    try {
      const response = await writeRequest(path, action === 'delete' ? 'DELETE' : 'POST', {
        expected_version: bot.version,
      })
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.ok) {
        const updated = parseBotEnvelope(await readJson(response))
        if (!mounted.current) return
        if (!updated) {
          setListActionError(RESPONSE_UNREADABLE)
          setListReload((value) => value + 1)
          return
        }
        mergeBot(updated)
        setNotice(SUCCESS_NOTICE[action](updated.name))
        return
      }
      const failure = classifyWriteError(
        response.status,
        await readErrorCode(response),
        action,
      )
      if (!mounted.current) return
      applyFailure(failure, 'list')
      if (failure.drop && editing?.id === bot.id) resetEditor()
    } catch {
      if (!mounted.current) return
      setListActionError(
        `无法连接服务器，${ACTION_LABEL[action]} Bot 失败，请检查网络后重试。`,
      )
    }
  }

  async function submitEditor(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!editor || editedBotDeleted || !canSubmit || writeLock.current) return
    const formatError = promptFormatError(prompt)
    if (formatError) {
      setPromptError(formatError)
      return
    }
    const target = effectiveTarget
    const payload =
      editing && useExistingTarget
        ? configFromBot(editing, name, prompt)
        : target
          ? configFromTarget(target, name, prompt)
          : null
    if (!payload) return
    if (editing) {
      const bot = editing
      await runWrite({ kind: 'editor' }, () =>
        updateBot(bot, { expected_version: bot.version, ...payload }),
      )
      return
    }
    await runWrite({ kind: 'editor' }, () => createBot(payload))
  }

  function environmentBadge(bot: Bot) {
    const state = environmentState(environments, bot.environment_id)
    if (state === 'loading' || state === 'online') return null
    return <Badge tone={ENVIRONMENT_TONE[state]}>{ENVIRONMENT_LABEL[state]}</Badge>
  }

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

  const editingState = editing
    ? environmentState(environments, editing.environment_id)
    : 'loading'
  const editingEnvironmentError =
    editing && editingState !== 'loading' && editingState !== 'online'
      ? EDIT_ENVIRONMENT_ERROR[editingState]
      : ''

  return (
    <div className={styles.root}>
      <header>
        <h1>Bot 管理</h1>
        <p className={styles.intro}>
          为常用任务保存 Bot 的默认运行环境、Agent 实例、工作目录、模型和提示词。保存时服务端会重新校验目标，校验失败不会写入。
        </p>
      </header>
      {connection === 'reconnecting' && (
        <p role="status" id="bot-realtime-hint" className={styles.notice}>
          {REALTIME_OFFLINE}
        </p>
      )}

      {editor && !editedBotDeleted && (
        <section className={styles.panel} aria-label={editing ? '编辑 Bot' : '创建 Bot'}>
          <h2>{editing ? `编辑 Bot「${editing.name}」` : '创建 Bot'}</h2>
          {/* TargetSelection renders its own <form>; forms must not nest (the
              inner submit would fall back to a full-page GET), so the editor
              form only owns the text fields and the submit button links to it
              via the form attribute. */}
          <form id="bot-editor-form" className={styles.form} onSubmit={submitEditor}>
            <Input
              ref={nameInput}
              label="名称"
              name="bot-name"
              autoComplete="off"
              value={name}
              onChange={(event) => setName(event.target.value)}
              disabled={editorSubmitting}
              error={nameError || undefined}
            />
            <Textarea
              label="提示词"
              name="bot-prompt"
              rows={4}
              value={prompt}
              onChange={(event) => setPrompt(event.target.value)}
              disabled={editorSubmitting}
              error={promptError || undefined}
            />
            <p className={styles.note}>提示词可留空；修改后整体替换，最多 4096 字节。</p>
          </form>
          <div className={styles.form}>
            <div className={styles.targetSection}>
              <h3>目标</h3>
              {editing ? (
                revalidating ? (
                  <>
                    <p className={styles.note}>
                      重新校验后会用新目标覆盖原配置；也可以保留原目标。
                    </p>
                    <div className={styles.rowActions}>
                      <Button
                        onClick={() => {
                          setRevalidating(false)
                          setOverrideTarget(null)
                        }}
                        disabled={editorSubmitting}
                      >
                        保留原目标
                      </Button>
                    </div>
                    <TargetSelection
                      key={editor.session}
                      environments={environments}
                      csrfToken={csrfToken}
                      connection={connection}
                      onSessionExpired={onSessionExpired}
                      onTargetChange={setOverrideTarget}
                    />
                    {!overrideTarget && (
                      <p id="bot-target-hint" className={styles.note}>
                        尚未完成新的目标校验，完成前不能保存修改。
                      </p>
                    )}
                  </>
                ) : (
                  <>
                    <div className={styles.targetSummary}>
                      <div role="region" aria-label="当前目标">
                        <dl className={styles.botDetails}>
                          <div>
                            <dt>运行环境</dt>
                            <dd>
                              <code>{editing.environment_id}</code>
                              {environmentBadge(editing)}
                            </dd>
                          </div>
                          <div>
                            <dt>实例</dt>
                            <dd>
                              <code>{editing.instance_id}</code>
                            </dd>
                          </div>
                          <div>
                            <dt>目录</dt>
                            <dd>
                              <code>{editing.directory}</code>
                            </dd>
                          </div>
                          <div>
                            <dt>实际目录</dt>
                            <dd>
                              <code>{editing.canonical_directory}</code>
                            </dd>
                          </div>
                          <div>
                            <dt>模型</dt>
                            <dd>{`${editing.model.provider_id} / ${editing.model.id} · ${editing.model.variant}`}</dd>
                          </div>
                          <div>
                            <dt>连接代次</dt>
                            <dd>{editing.connection_generation}</dd>
                          </div>
                        </dl>
                      </div>
                    </div>
                    {editingEnvironmentError && (
                      <p role="alert" className={styles.error}>
                        {editingEnvironmentError}
                      </p>
                    )}
                    <div className={styles.rowActions}>
                      <Button
                        onClick={() => setRevalidating(true)}
                        disabled={editorSubmitting || !realtimeUsable}
                        aria-describedby={!realtimeUsable ? 'bot-realtime-hint' : undefined}
                      >
                        重新校验目标
                      </Button>
                    </div>
                  </>
                )
              ) : (
                <>
                  <p className={styles.note}>
                    选择 Bot 使用的运行环境、Agent 实例、工作目录和模型；校验通过后才能创建。
                  </p>
                  <TargetSelection
                    key={editor.session}
                    environments={environments}
                    csrfToken={csrfToken}
                    connection={connection}
                    onSessionExpired={onSessionExpired}
                    onTargetChange={setDraftTarget}
                  />
                </>
              )}
            </div>

            {formError && (
              <p role="alert" className={styles.error}>
                {formError}
              </p>
            )}
            <div className={styles.rowActions}>
              <Button
                type="submit"
                form="bot-editor-form"
                variant="primary"
                busy={editorSubmitting}
                disabled={!canSubmit || submitting}
                aria-describedby={!canSubmit ? 'bot-submit-hint' : undefined}
              >
                {editing ? '保存修改' : '创建 Bot'}
              </Button>
              <Button onClick={closeEditor} disabled={submitting}>
                取消
              </Button>
            </div>
            {!canSubmit && (
              <p id="bot-submit-hint" className={styles.note}>
                {editing
                  ? revalidating
                    ? '完成新的目标校验，或保留原目标后即可保存。'
                    : '填写名称后即可保存。'
                  : '填写名称并完成目标校验后即可创建。'}
              </p>
            )}
          </div>
        </section>
      )}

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
            discardDialog('新建 Bot', openCreate)
          ) : (
            <Button variant="primary" onClick={openCreate}>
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
            <Button onClick={() => setListReload((value) => value + 1)}>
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
                        discardDialog('编辑', () => openEdit(bot))
                      ) : (
                        <Button onClick={() => openEdit(bot)}>编辑</Button>
                      )}
                      <Button
                        onClick={() => {
                          void runWrite(
                            { kind: 'lifecycle', id: bot.id, action: lifecycleAction },
                            () => changeLifecycle(bot, lifecycleAction),
                          )
                        }}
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
                          onConfirm={() => {
                            void runWrite(
                              { kind: 'lifecycle', id: bot.id, action: 'delete' },
                              () => changeLifecycle(bot, 'delete'),
                            )
                          }}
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
    </div>
  )
}
