import { useEffect, useRef, useState, type FormEvent } from 'react'
import { BotEditor, type BotEditorState } from './BotEditor'
import { BotManagementList } from './BotManagementList'
import type { ChatTarget, TargetEnvironment } from './TargetSelection'
import {
  ACTION_LABEL,
  classifyWriteError,
  configFromBot,
  configFromTarget,
  LIST_FAULT,
  LIST_FORBIDDEN,
  LIST_NETWORK_FAULT,
  parseBotEnvelope,
  parseBotList,
  promptFormatError,
  readErrorCode,
  readJson,
  RESPONSE_UNREADABLE,
  SUCCESS_NOTICE,
  writeBotRequest,
  type Bot,
  type BotConfigPayload,
  type LifecycleAction,
  type ReminderInput,
  type RowAction,
  type WriteFailure,
} from './botApi'
import styles from './BotManagement.module.css'

export type { Bot, BotModel, BotStatus } from './botApi'

export interface BotManagementProps {
  environments: TargetEnvironment[] | null
  csrfToken: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  onSessionExpired: () => void
}

type PendingWrite = { kind: 'editor' } | { kind: 'lifecycle'; id: string; action: RowAction }

const REALTIME_OFFLINE = '实时连接已断开，运行环境目录可能已过期；重连前无法校验新的目标。'

export function BotManagement({
  environments,
  csrfToken,
  connection,
  onSessionExpired,
}: BotManagementProps) {
  const [bots, setBots] = useState<Bot[] | null>(null)
  const [listError, setListError] = useState('')
  const [listReload, setListReload] = useState(0)
  const [editor, setEditor] = useState<BotEditorState | null>(null)
  const [name, setName] = useState('')
  const [prompt, setPrompt] = useState('')
  const [hasDraftSelection, setHasDraftSelection] = useState(false)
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
  // Guard target choices from the start, before there is a valid target to submit.
  const dirty =
    editor !== null &&
    (editing
      ? name !== editing.name || prompt !== editing.prompt || revalidating
      : name !== '' || prompt !== '' || hasDraftSelection)

  function mergeBot(bot: Bot, previousVersion?: number) {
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
    // A row action may follow a conflict and list refresh. Never advance a
    // stale draft to a version whose configuration the user has not seen.
    setEditor((current) =>
      current?.mode === 'edit' && current.bot.id === bot.id && current.bot.version === previousVersion
        ? { mode: 'edit', bot, session: current.session }
        : current,
    )
  }

  function resetEditor() {
    setEditor(null)
    setName('')
    setPrompt('')
    setHasDraftSelection(false)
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

  async function createBot(payload: BotConfigPayload) {
    setNameError('')
    setPromptError('')
    setFormError('')
    setListActionError('')
    setNotice('')
    try {
      const response = await writeBotRequest('/api/bots', 'POST', csrfToken, payload)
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
      const response = await writeBotRequest(
        `/api/bots/${encodeURIComponent(bot.id)}`,
        'PATCH',
        csrfToken,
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

  async function changeBot(bot: Bot, change: LifecycleAction | ReminderInput) {
    const action = typeof change === 'string' ? change : 'reminder'
    setListActionError('')
    setNotice('')
    const path =
      action === 'delete'
        ? `/api/bots/${encodeURIComponent(bot.id)}`
        : `/api/bots/${encodeURIComponent(bot.id)}/${action}`
    try {
      const response = await writeBotRequest(path, action === 'delete' ? 'DELETE' : 'POST', csrfToken, {
        expected_version: bot.version,
        ...(typeof change === 'string' ? {} : change),
      })
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.ok) {
        const updated = parseBotEnvelope(await readJson(response))
        if (!mounted.current) return
        if (!updated || (action === 'reminder' && !updated.reminder)) {
          setListActionError(RESPONSE_UNREADABLE)
          setListReload((value) => value + 1)
          return
        }
        mergeBot(updated, bot.version)
        setNotice(action === 'reminder'
          ? `已保存「${updated.name}」的每日提醒。`
          : SUCCESS_NOTICE[action](updated.name))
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

  return (
    <div className={styles.root}>
      <header>
        <h1>Bot 管理</h1>
        <p className={styles.intro}>
          为常用任务保存 Bot 的默认运行环境、Agent 实例、工作目录、模型和提示词。保存默认配置时服务端会重新校验目标，校验失败不会写入。每日提醒可单独设置。
        </p>
      </header>
      {connection === 'reconnecting' && (
        <p role="status" id="bot-realtime-hint" className={styles.notice}>
          {REALTIME_OFFLINE}
        </p>
      )}

      {editor && !editedBotDeleted && (
        <BotEditor
          editor={editor}
          environments={environments}
          csrfToken={csrfToken}
          connection={connection}
          name={name}
          prompt={prompt}
          revalidating={revalidating}
          overrideTarget={overrideTarget}
          nameError={nameError}
          promptError={promptError}
          formError={formError}
          canSubmit={canSubmit}
          submitting={submitting}
          editorSubmitting={editorSubmitting}
          realtimeUsable={realtimeUsable}
          nameInputRef={nameInput}
          onNameChange={setName}
          onPromptChange={setPrompt}
          onDraftSelectionChange={setHasDraftSelection}
          onDraftTargetChange={setDraftTarget}
          onOverrideTargetChange={setOverrideTarget}
          onStartRevalidate={() => setRevalidating(true)}
          onKeepExistingTarget={() => {
            setRevalidating(false)
            setOverrideTarget(null)
          }}
          onSubmit={submitEditor}
          onCancel={closeEditor}
          onSessionExpired={onSessionExpired}
        />
      )}

      <BotManagementList
        bots={bots}
        connected={connection === 'connected'}
        environments={environments}
        listError={listError}
        listActionError={listActionError}
        notice={notice}
        dirty={dirty}
        submitting={submitting}
        pendingLifecycle={pendingLifecycle}
        onRetryLoad={() => setListReload((value) => value + 1)}
        onOpenCreate={openCreate}
        onOpenEdit={openEdit}
        onRowAction={(bot, change) => {
          void runWrite(
            { kind: 'lifecycle', id: bot.id, action: typeof change === 'string' ? change : 'reminder' },
            () => changeBot(bot, change),
          )
        }}
      />
    </div>
  )
}
