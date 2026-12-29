import { Badge, Button, Input, Textarea } from '@clowder/ui'
import type { FormEvent, RefObject } from 'react'
import { TargetSelection, type ChatTarget, type TargetEnvironment } from './TargetSelection'
import {
  ENVIRONMENT_LABEL,
  ENVIRONMENT_TONE,
  environmentState,
  type Bot,
  type UnavailableEnvironment,
} from './botApi'
import styles from './BotManagement.module.css'

// `session` changes on every open so the embedded TargetSelection remounts
// with a clean state instead of keeping a previous draft's validated target.
export type BotEditorState = { mode: 'create'; session: number } | { mode: 'edit'; bot: Bot; session: number }

export interface BotEditorProps {
  editor: BotEditorState
  environments: TargetEnvironment[] | null
  csrfToken: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  name: string
  prompt: string
  revalidating: boolean
  overrideTarget: ChatTarget | null
  nameError: string
  promptError: string
  formError: string
  canSubmit: boolean
  submitting: boolean
  editorSubmitting: boolean
  realtimeUsable: boolean
  nameInputRef: RefObject<HTMLInputElement | null>
  onNameChange: (value: string) => void
  onPromptChange: (value: string) => void
  onDraftSelectionChange: (hasSelection: boolean) => void
  onDraftTargetChange: (target: ChatTarget | null) => void
  onOverrideTargetChange: (target: ChatTarget | null) => void
  onStartRevalidate: () => void
  onKeepExistingTarget: () => void
  onSubmit: (event: FormEvent<HTMLFormElement>) => void
  onCancel: () => void
  onSessionExpired: () => void
}

const EDIT_ENVIRONMENT_ERROR: Record<UnavailableEnvironment, string> = {
  offline: '该 Bot 的运行环境已离线，保存前无法通过目标校验；恢复在线后再试。',
  revoked: '该 Bot 的运行环境已撤销，保存前无法通过目标校验；请重新选择目标。',
  unknown: '该 Bot 的运行环境已不存在，保存前无法通过目标校验；请重新选择目标。',
}

export function BotEditor({
  editor,
  environments,
  csrfToken,
  connection,
  name,
  prompt,
  revalidating,
  overrideTarget,
  nameError,
  promptError,
  formError,
  canSubmit,
  submitting,
  editorSubmitting,
  realtimeUsable,
  nameInputRef,
  onNameChange,
  onPromptChange,
  onDraftSelectionChange,
  onDraftTargetChange,
  onOverrideTargetChange,
  onStartRevalidate,
  onKeepExistingTarget,
  onSubmit,
  onCancel,
  onSessionExpired,
}: BotEditorProps) {
  const editing = editor.mode === 'edit' ? editor.bot : null

  function environmentBadge(bot: Bot) {
    const state = environmentState(environments, bot.environment_id)
    if (state === 'loading' || state === 'online') return null
    return <Badge tone={ENVIRONMENT_TONE[state]}>{ENVIRONMENT_LABEL[state]}</Badge>
  }

  const editingState = editing
    ? environmentState(environments, editing.environment_id)
    : 'loading'
  const editingEnvironmentError =
    editing && editingState !== 'loading' && editingState !== 'online'
      ? EDIT_ENVIRONMENT_ERROR[editingState]
      : ''

  return (
    <section className={styles.panel} aria-label={editing ? '编辑 Bot' : '创建 Bot'}>
      <h2>{editing ? `编辑 Bot「${editing.name}」` : '创建 Bot'}</h2>
      {/* TargetSelection renders its own <form>; forms must not nest (the
          inner submit would fall back to a full-page GET), so the editor
          form only owns the text fields and the submit button links to it
          via the form attribute. */}
      <form id="bot-editor-form" className={styles.form} onSubmit={onSubmit}>
        <Input
          ref={nameInputRef}
          label="名称"
          name="bot-name"
          autoComplete="off"
          value={name}
          onChange={(event) => onNameChange(event.target.value)}
          disabled={editorSubmitting}
          error={nameError || undefined}
        />
        <Textarea
          label="提示词"
          name="bot-prompt"
          rows={4}
          value={prompt}
          onChange={(event) => onPromptChange(event.target.value)}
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
                {editing.memory_mode && (
                  <p className={styles.notice}>
                    更换运行环境或实例会保留记忆选择。请在「跨会话记忆」中重新核验并保存，未通过核验或新目标不支持时不能新建会话。
                  </p>
                )}
                <div className={styles.rowActions}>
                  <Button onClick={onKeepExistingTarget} disabled={editorSubmitting}>
                    保留原目标
                  </Button>
                </div>
                <TargetSelection
                  hasBotPrompt={prompt.length > 0}
                  key={editor.session}
                  environments={environments}
                  csrfToken={csrfToken}
                  connection={connection}
                  onSessionExpired={onSessionExpired}
                  onTargetChange={onOverrideTargetChange}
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
                    onClick={onStartRevalidate}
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
                hasBotPrompt={prompt.length > 0}
                key={editor.session}
                environments={environments}
                csrfToken={csrfToken}
                connection={connection}
                onSessionExpired={onSessionExpired}
                onHasSelectionChange={onDraftSelectionChange}
                onTargetChange={onDraftTargetChange}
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
          <Button onClick={onCancel} disabled={submitting}>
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
  )
}
