import { Badge, Button } from '@clowder/ui'
import { useId, useState, type FormEvent } from 'react'
import styles from './App.module.css'

export type CapabilityState = 'supported' | 'unsupported' | 'blocked'
export type CapabilitySource = 'probe' | 'adapter_projection' | 'unknown'
export type InterruptCapability = 'supported' | 'unsupported' | 'unknown'

export interface CapabilityEntry {
  state: CapabilityState
  source: CapabilitySource
}

export interface ConfigOptionChoice {
  value: string
  label: string
  description: string
}

export interface ConfigOptionProjection {
  id: string
  label: string
  kind: string
  currentValue: string | null
  choices: ConfigOptionChoice[]
  source: 'native' | 'adapter_projection'
}

export interface TargetCapabilityProjection {
  tool: string
  instanceId: string
  connectionGeneration: number
  interactions: {
    permission: CapabilityEntry
    question: CapabilityEntry
  }
  supportsInterrupt: CapabilityEntry
  supportsHistoryReplay: CapabilityEntry
  supportsPermissionRejectMessage: CapabilityEntry
  supportsSteer: CapabilityEntry
  supportsToolInjection: CapabilityEntry
  supportsConfigOptions: CapabilityEntry
  configOptions: ConfigOptionProjection[]
}

export interface ParsedTargetCapabilities {
  /** Legacy `interactions` compat field, intersected with the projection when present. */
  interactions: string[] | null
  /** Effective legacy boolean, never wider than the tri-state claim. */
  supportsInterrupt: boolean
  /** Tri-state compatible field (`null` means an older Server omitted it). */
  interruptCapability: InterruptCapability | null
  projection: TargetCapabilityProjection | null
  /** The field was present but unusable; all controls must fail closed. */
  blocked: boolean
  /** Structurally malformed or bound to another target; caller must discard the response. */
  fatal: boolean
  reason: string | null
}

export interface CapabilityMatrixModel {
  tool: string
  providerId: string
  modelId: string
  variant: string
  name: string
  tools: boolean
  state: CapabilityState
  unavailableReason?: string
}

export interface CapabilityMatrixGroup {
  tool: string
  toolLabel?: string
  instanceId: string
  connectionGeneration: number
  capabilities: ParsedTargetCapabilities
  models: CapabilityMatrixModel[]
  selectedModelKey?: string | null
  onSelectModel?: (model: CapabilityMatrixModel) => void
}

export interface ConfigSubmission {
  tool: string
  instanceId: string
  connectionGeneration: number
  values: Record<string, string>
}

export interface ExpectedTargetBinding {
  tool?: string
  instanceId?: string
  connectionGeneration?: number
}

type CapabilityKey =
  | 'permission'
  | 'question'
  | 'supports_interrupt'
  | 'supports_history_replay'
  | 'supports_permission_reject_message'
  | 'supports_steer'
  | 'supports_tool_injection'
  | 'supports_config_options'

export const CAPABILITY_LABEL: Record<CapabilityKey, string> = {
  permission: '权限审批',
  question: '提问',
  supports_interrupt: '主动停止',
  supports_history_replay: '历史回放',
  supports_permission_reject_message: '拒绝说明',
  supports_steer: '追加引导',
  supports_tool_injection: '工具注入',
  supports_config_options: '配置选项',
}

export const STATE_LABEL: Record<CapabilityState, string> = {
  supported: '支持',
  unsupported: '不支持',
  blocked: '不可用',
}

const SOURCE_LABEL: Record<CapabilitySource, string> = {
  probe: '探测',
  adapter_projection: '适配器投影',
  unknown: '未知',
}

const INTERACTIVE_TOOLS = new Set(['opencode', 'codex', 'hermes'])
const MAX_CAPABILITY_STRING_CHARS = 128
const MAX_CONFIG_VALUE_CHARS = 512
const MAX_CONFIG_OPTIONS = 32
const MAX_CONFIG_OPTION_CHOICES = 64
const MAX_CONFIG_OPTION_LABEL_CHARS = 128
const MAX_CONFIG_OPTION_DESCRIPTION_CHARS = 512

const BLOCKED_ENTRY: CapabilityEntry = { state: 'blocked', source: 'unknown' }

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function validLabel(value: unknown, maxChars: number): value is string {
  if (
    typeof value !== 'string' ||
    value.length === 0 ||
    value.trim() !== value ||
    Array.from(value).length > maxChars
  ) {
    return false
  }
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return false
  }
  return true
}

function validDescription(value: unknown): value is string {
  if (typeof value !== 'string') return false
  if (Array.from(value).length > MAX_CONFIG_OPTION_DESCRIPTION_CHARS) return false
  if (value.trim() !== value) return false
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return false
  }
  return true
}

function validGeneration(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
}

function parseCapabilityEntry(value: unknown): CapabilityEntry | null {
  if (!isRecord(value)) return null
  const rawState = value.state
  const rawSource = value.source
  if (
    !validLabel(rawState, MAX_CAPABILITY_STRING_CHARS) ||
    !validLabel(rawSource, MAX_CAPABILITY_STRING_CHARS)
  ) {
    // Missing or non-string fields are structurally malformed, not future enums.
    return null
  }
  if (rawState !== 'supported' && rawState !== 'unsupported' && rawState !== 'blocked') {
    // Unknown legal wire states fold to `blocked`/`unknown`, matching the frozen protocol.
    return { ...BLOCKED_ENTRY }
  }
  if (rawSource !== 'probe' && rawSource !== 'adapter_projection' && rawSource !== 'unknown') {
    return rawState === 'blocked' ? { ...BLOCKED_ENTRY } : null
  }
  if (rawState !== 'blocked' && rawSource === 'unknown') return null
  return { state: rawState, source: rawSource }
}

function parseConfigOptionChoice(value: unknown): ConfigOptionChoice | null {
  if (!isRecord(value)) return null
  if (
    !validLabel(value.value, MAX_CAPABILITY_STRING_CHARS) ||
    !validLabel(value.label, MAX_CAPABILITY_STRING_CHARS)
  ) {
    return null
  }
  const description = value.description === undefined ? '' : value.description
  if (!validDescription(description)) return null
  return {
    value: value.value,
    label: value.label,
    description,
  }
}

function parseConfigOption(value: unknown): ConfigOptionProjection | null {
  if (!isRecord(value)) return null
  if (
    !validLabel(value.id, MAX_CAPABILITY_STRING_CHARS) ||
    !validLabel(value.label, MAX_CONFIG_OPTION_LABEL_CHARS) ||
    !validLabel(value.kind, MAX_CAPABILITY_STRING_CHARS)
  ) {
    return null
  }
  const rawCurrent = value.current_value
  let currentValue: string | null = null
  if (rawCurrent !== undefined && rawCurrent !== null) {
    if (!validLabel(rawCurrent, MAX_CONFIG_VALUE_CHARS)) return null
    currentValue = rawCurrent
  }
  if (value.source !== 'native' && value.source !== 'adapter_projection') return null
  if (!Array.isArray(value.choices) || value.choices.length > MAX_CONFIG_OPTION_CHOICES) {
    return null
  }
  const choices: ConfigOptionChoice[] = []
  const seenChoices = new Set<string>()
  for (const item of value.choices) {
    const choice = parseConfigOptionChoice(item)
    if (!choice || seenChoices.has(choice.value)) return null
    seenChoices.add(choice.value)
    choices.push(choice)
  }
  return {
    id: value.id,
    label: value.label,
    kind: value.kind,
    currentValue,
    choices,
    source: value.source,
  }
}

function parseProjection(
  value: unknown,
  expected: ExpectedTargetBinding | undefined,
): TargetCapabilityProjection | null {
  if (!isRecord(value)) return null
  if (typeof value.tool !== 'string' || !INTERACTIVE_TOOLS.has(value.tool)) return null
  if (expected?.tool !== undefined && value.tool !== expected.tool) return null
  if (!validLabel(value.instance_id, MAX_CAPABILITY_STRING_CHARS)) return null
  if (expected?.instanceId !== undefined && value.instance_id !== expected.instanceId) return null
  if (!validGeneration(value.connection_generation)) return null
  if (
    expected?.connectionGeneration !== undefined &&
    value.connection_generation !== expected.connectionGeneration
  ) {
    return null
  }
  if (!isRecord(value.interactions)) return null
  const permission = parseCapabilityEntry(value.interactions.permission)
  const question = parseCapabilityEntry(value.interactions.question)
  const supportsInterrupt = parseCapabilityEntry(value.supports_interrupt)
  const supportsHistoryReplay = parseCapabilityEntry(value.supports_history_replay)
  const supportsPermissionRejectMessage = parseCapabilityEntry(
    value.supports_permission_reject_message,
  )
  const supportsSteer = parseCapabilityEntry(value.supports_steer)
  const supportsToolInjection = parseCapabilityEntry(value.supports_tool_injection)
  const supportsConfigOptions = parseCapabilityEntry(value.supports_config_options)
  if (
    !permission ||
    !question ||
    !supportsInterrupt ||
    !supportsHistoryReplay ||
    !supportsPermissionRejectMessage ||
    !supportsSteer ||
    !supportsToolInjection ||
    !supportsConfigOptions
  ) {
    return null
  }
  if (!Array.isArray(value.config_options) || value.config_options.length > MAX_CONFIG_OPTIONS) {
    return null
  }
  if (supportsConfigOptions.state !== 'supported' && value.config_options.length > 0) return null
  const configOptions: ConfigOptionProjection[] = []
  const seenIds = new Set<string>()
  for (const item of value.config_options) {
    const option = parseConfigOption(item)
    if (!option || seenIds.has(option.id)) return null
    seenIds.add(option.id)
    configOptions.push(option)
  }
  return {
    tool: value.tool,
    instanceId: value.instance_id,
    connectionGeneration: value.connection_generation,
    interactions: { permission, question },
    supportsInterrupt,
    supportsHistoryReplay,
    supportsPermissionRejectMessage,
    supportsSteer,
    supportsToolInjection,
    supportsConfigOptions,
    configOptions,
  }
}

function failClosedCapabilities(fatal: boolean, reason: string): ParsedTargetCapabilities {
  return {
    interactions: null,
    supportsInterrupt: false,
    interruptCapability: 'unknown',
    projection: null,
    blocked: true,
    fatal,
    reason,
  }
}

/**
 * Parse the `target_capabilities` field from `POST .../target/check` or
 * `GET /api/sessions/{id}`. Missing or `null` preserves the older Server
 * compatibility window; a present projection is validated strictly and any
 * malformed or mis-bound projection fails closed.
 */
export function parseTargetCapabilities(
  value: unknown,
  expected?: ExpectedTargetBinding,
): ParsedTargetCapabilities | null {
  if (value === undefined || value === null) return null
  if (!isRecord(value)) {
    return failClosedCapabilities(true, '能力字段格式无效，已按不可用处理。')
  }
  const legacyInteractions = Array.isArray(value.interactions)
    ? value.interactions.filter((item): item is string => typeof item === 'string')
    : null
  const legacySupportsInterrupt = value.supports_interrupt === true
  const rawInterrupt = value.interrupt_capability
  const rawInterruptCapability: InterruptCapability | null =
    rawInterrupt === 'supported' ||
    rawInterrupt === 'unsupported' ||
    rawInterrupt === 'unknown'
      ? rawInterrupt
      : rawInterrupt === undefined
        ? null
        : 'unknown'
  const hasCapabilitiesField =
    Object.prototype.hasOwnProperty.call(value, 'capabilities') && value.capabilities !== undefined

  if (!hasCapabilitiesField) {
    // Older Servers: only the compat fields exist. Preserve the existing
    // behavior, including the tri-state override of the legacy boolean.
    return {
      interactions: legacyInteractions,
      supportsInterrupt:
        rawInterruptCapability === null
          ? legacySupportsInterrupt
          : rawInterruptCapability === 'supported',
      interruptCapability: rawInterruptCapability,
      projection: null,
      blocked: false,
      fatal: false,
      reason: null,
    }
  }

  if (value.capabilities === null) {
    // New Server with no authoritative record for this generation/instance.
    return failClosedCapabilities(false, '当前连接尚未确认实例能力，已按不可用处理。')
  }

  const projection = parseProjection(value.capabilities, expected)
  if (!projection) {
    return failClosedCapabilities(true, '能力投影无效或与当前目标不一致，已按不可用处理。')
  }

  const projectKinds: string[] = []
  if (projection.interactions.permission.state === 'supported') projectKinds.push('permission')
  if (projection.interactions.question.state === 'supported') projectKinds.push('question')
  // Compatibility fields may narrow but never widen the tri-state projection.
  const interactions =
    legacyInteractions === null
      ? projectKinds
      : projectKinds.filter((kind) => legacyInteractions.includes(kind))

  const projectionInterrupt: InterruptCapability =
    projection.supportsInterrupt.state === 'supported'
      ? 'supported'
      : projection.supportsInterrupt.state === 'unsupported'
        ? 'unsupported'
        : 'unknown'
  let effectiveInterrupt: InterruptCapability
  if (rawInterruptCapability === null) {
    effectiveInterrupt = projectionInterrupt
  } else if (projectionInterrupt === 'supported') {
    // An explicit unknown/unsupported compat value is stricter; never widen it.
    effectiveInterrupt = rawInterruptCapability === 'supported' ? 'supported' : rawInterruptCapability
  } else if (projectionInterrupt === 'unsupported') {
    // Contradictory legacy `supported` fails closed to unknown.
    effectiveInterrupt = rawInterruptCapability === 'supported' ? 'unknown' : 'unsupported'
  } else {
    effectiveInterrupt = 'unknown'
  }
  return {
    interactions,
    supportsInterrupt: effectiveInterrupt === 'supported',
    interruptCapability: effectiveInterrupt,
    projection,
    blocked: false,
    fatal: false,
    reason: null,
  }
}

function allCapabilitiesBlocked(projection: TargetCapabilityProjection): boolean {
  return [
    projection.interactions.permission,
    projection.interactions.question,
    projection.supportsInterrupt,
    projection.supportsHistoryReplay,
    projection.supportsPermissionRejectMessage,
    projection.supportsSteer,
    projection.supportsToolInjection,
    projection.supportsConfigOptions,
  ].every((entry) => entry.state === 'blocked')
}

/** True when no capability was confirmed; consumers must hide/disable all controls. */
export function isTargetCapabilitiesFailClosed(
  capabilities: ParsedTargetCapabilities | null,
): boolean {
  if (!capabilities) return false
  if (capabilities.blocked) return true
  return capabilities.projection !== null && allCapabilitiesBlocked(capabilities.projection)
}

export function capabilityModelKey(model: {
  tool: string
  providerId: string
  modelId: string
  variant: string
}): string {
  return JSON.stringify([model.tool, model.providerId, model.modelId, model.variant])
}

export function capabilityGroupKey(group: {
  tool: string
  instanceId: string
  connectionGeneration: number
  capabilities: ParsedTargetCapabilities
  models: CapabilityMatrixModel[]
}): string {
  return JSON.stringify([
    group.tool,
    group.instanceId,
    group.connectionGeneration,
    group.capabilities.projection?.tool ?? null,
    group.capabilities.projection?.instanceId ?? null,
    group.capabilities.projection?.connectionGeneration ?? null,
    group.capabilities.blocked,
    group.capabilities.reason,
    group.models.map((model) => [capabilityModelKey(model), model.state]),
  ])
}

export function validateConfigSubmission(
  capabilities: ParsedTargetCapabilities,
  values: Record<string, string>,
): { ok: true; values: Record<string, string> } | { ok: false; error: string } {
  if (capabilities.blocked || !capabilities.projection) {
    return { ok: false, error: '当前连接尚未确认实例能力，不能提交配置选项。' }
  }
  const projection = capabilities.projection
  if (projection.supportsConfigOptions.state !== 'supported') {
    return { ok: false, error: '当前实例不支持配置选项，不能提交。' }
  }
  if (projection.configOptions.length === 0) {
    return { ok: false, error: '当前实例未声明可编辑配置项，不能提交。' }
  }
  const knownIds = new Set(projection.configOptions.map((option) => option.id))
  for (const key of Object.keys(values)) {
    if (!knownIds.has(key)) {
      return { ok: false, error: '提交包含目录外的配置项，已拒绝。' }
    }
  }
  const accepted: Record<string, string> = {}
  for (const option of projection.configOptions) {
    if (option.choices.length === 0) {
      return { ok: false, error: `配置项「${option.label}」没有可选值，不能提交。` }
    }
    const value = values[option.id]
    if (typeof value !== 'string' || !option.choices.some((choice) => choice.value === value)) {
      return { ok: false, error: `配置项「${option.label}」的值不在可用选项内，已拒绝提交。` }
    }
    accepted[option.id] = value
  }
  return { ok: true, values: accepted }
}

function stateTone(state: CapabilityState): 'success' | 'neutral' | 'warning' {
  if (state === 'supported') return 'success'
  if (state === 'unsupported') return 'neutral'
  return 'warning'
}

function capabilityReason(key: CapabilityKey, entry: CapabilityEntry): string {
  if (entry.state === 'supported') return ''
  const label = CAPABILITY_LABEL[key]
  if (entry.state === 'unsupported') return `${label}当前不可用：实例明确声明不支持。`
  return `${label}当前不可用：能力未知或尚未确认，已按不可用处理。`
}

function CapabilityStateRow({
  capability,
  label,
  entry,
}: {
  capability: CapabilityKey
  label: string
  entry: CapabilityEntry
}) {
  const reason = capabilityReason(capability, entry)
  return (
    <li
      className={styles.capabilityMatrixItem}
      data-capability={capability}
      data-state={entry.state}
    >
      <div className={styles.capabilityMatrixRow}>
        <strong>{label}</strong>
        <Badge tone={stateTone(entry.state)}>{STATE_LABEL[entry.state]}</Badge>
        <span className={styles.capabilityMatrixSource}>{`来源：${SOURCE_LABEL[entry.source]}`}</span>
      </div>
      {reason && (
        <span className={styles.capabilityMatrixReason}>{reason}</span>
      )}
    </li>
  )
}

function ConfigOptionsForm({
  group,
  onConfigSubmit,
}: {
  group: CapabilityMatrixGroup
  onConfigSubmit?: (submission: ConfigSubmission) => void
}) {
  const projection = group.capabilities.projection
  const options = projection?.configOptions ?? []
  const baseId = useId()
  const errorId = `${baseId}-error`
  const [values, setValues] = useState<Record<string, string>>(() => {
    const initial: Record<string, string> = {}
    for (const option of options) {
      if (
        option.currentValue !== null &&
        option.choices.some((choice) => choice.value === option.currentValue)
      ) {
        initial[option.id] = option.currentValue
      } else {
        initial[option.id] = ''
      }
    }
    return initial
  })
  const [error, setError] = useState('')
  const [notice, setNotice] = useState('')
  const editable =
    group.capabilities.projection !== null &&
    group.capabilities.projection.supportsConfigOptions.state === 'supported'

  if (!editable) {
    const state = projection?.supportsConfigOptions.state === 'unsupported' ? 'unsupported' : 'blocked'
    return (
      <div className={styles.capabilityMatrixConfig} data-state={state}>
        <p className={styles.capabilityMatrixReason}>
          {state === 'unsupported'
            ? '配置选项编辑控件已隐藏：实例明确声明不支持。'
            : '配置选项编辑控件已隐藏：能力未知或尚未确认，已按不可用处理。'}
        </p>
      </div>
    )
  }
  if (options.length === 0) {
    return (
      <p className={styles.capabilityMatrixReason}>
        当前实例未声明可编辑配置项，不提供模拟选项。
      </p>
    )
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!group.capabilities) return
    const checked = validateConfigSubmission(group.capabilities, values)
    if (!checked.ok) {
      setNotice('')
      setError(checked.error)
      return
    }
    setError('')
    if (onConfigSubmit) {
      onConfigSubmit({
        tool: group.tool,
        instanceId: group.instanceId,
        connectionGeneration: group.connectionGeneration,
        values: checked.values,
      })
      setNotice('配置选项已校验并应用，仅限当前目标代次。')
    } else {
      setNotice('配置选项已校验，仅限当前目标代次；不会随当前消息提交。')
    }
  }

  return (
    <form
      className={styles.capabilityMatrixConfig}
      aria-label={`配置选项（${group.toolLabel ?? group.tool} · ${group.instanceId}）`}
      onSubmit={handleSubmit}
    >
      <strong>配置选项</strong>
      {options.map((option) => {
        const selectId = `${baseId}-${option.id}`
        return (
          <div key={option.id} className={styles.capabilityMatrixConfigField}>
            <label htmlFor={selectId}>{option.label}</label>
            <select
              id={selectId}
              value={values[option.id] ?? ''}
              aria-describedby={error ? errorId : undefined}
              onChange={(event) => {
                const next = event.target.value
                setValues((current) => ({ ...current, [option.id]: next }))
                setError('')
                setNotice('')
              }}
            >
              <option value="">请选择</option>
              {option.choices.map((choice) => (
                <option key={choice.value} value={choice.value}>
                  {choice.label}
                </option>
              ))}
            </select>
            {option.choices.map((choice) =>
              choice.description ? (
                <small key={`${option.id}-${choice.value}-desc`}>
                  {`${choice.label}：${choice.description}`}
                </small>
              ) : null,
            )}
          </div>
        )
      })}
      <Button type="submit" variant="secondary">
        应用配置选项
      </Button>
      {error && (
        <p id={errorId} role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {notice && (
        <p role="status" className={styles.note}>
          {notice}
        </p>
      )}
    </form>
  )
}

function CapabilityMatrixGroupView({
  group,
  onConfigSubmit,
}: {
  group: CapabilityMatrixGroup
  onConfigSubmit?: (submission: ConfigSubmission) => void
}) {
  const capabilities = group.capabilities
  const projection = capabilities.projection
  const toolLabel = group.toolLabel ?? group.tool
  const groupHeadingId = useId()
  const entries: Array<{ key: CapabilityKey; entry: CapabilityEntry }> = projection
    ? [
        { key: 'permission', entry: projection.interactions.permission },
        { key: 'question', entry: projection.interactions.question },
        { key: 'supports_interrupt', entry: projection.supportsInterrupt },
        { key: 'supports_history_replay', entry: projection.supportsHistoryReplay },
        {
          key: 'supports_permission_reject_message',
          entry: projection.supportsPermissionRejectMessage,
        },
        { key: 'supports_steer', entry: projection.supportsSteer },
        { key: 'supports_tool_injection', entry: projection.supportsToolInjection },
        { key: 'supports_config_options', entry: projection.supportsConfigOptions },
      ]
    : []

  return (
    <section
      className={styles.capabilityMatrixGroup}
      aria-labelledby={groupHeadingId}
      data-tool={group.tool}
      data-instance={group.instanceId}
      data-generation={group.connectionGeneration}
    >
      <div className={styles.environmentMeta}>
        <strong id={groupHeadingId}>{`${toolLabel} · ${group.instanceId}`}</strong>
        <span>{`工具：${group.tool} · 连接代次：${group.connectionGeneration}`}</span>
      </div>
      {capabilities.reason && (
        <p role="status" className={styles.capabilityMatrixReason}>
          {capabilities.reason}
        </p>
      )}
      {projection ? (
        <ul className={styles.capabilityMatrixList} aria-label="能力状态">
          {entries.map(({ key, entry }) => (
            <CapabilityStateRow
              key={key}
              capability={key}
              label={CAPABILITY_LABEL[key]}
              entry={entry}
            />
          ))}
        </ul>
      ) : (
        !capabilities.reason && (
          <p className={styles.capabilityMatrixReason}>该连接仅提供旧兼容能力字段，未提供三态投影。</p>
        )
      )}

      <div className={styles.capabilityMatrixModels}>
        <strong>模型</strong>
        {group.models.length === 0 ? (
          <p className={styles.note}>没有已确认的模型，未提供任何模拟选项。</p>
        ) : (
          <ul className={styles.capabilityMatrixList} aria-label="模型能力矩阵">
            {group.models.map((model) => {
              const key = capabilityModelKey(model)
              const selectable = model.state === 'supported' && Boolean(group.onSelectModel)
              return (
                <li
                  key={key}
                  className={styles.capabilityMatrixItem}
                  data-model-tuple={key}
                  data-tool={model.tool}
                  data-state={model.state}
                >
                  <div className={styles.capabilityMatrixRow}>
                    <strong>{model.name || model.modelId}</strong>
                    <Badge tone={stateTone(model.state)}>{STATE_LABEL[model.state]}</Badge>
                  </div>
                  <span className={styles.capabilityMatrixModelMeta}>
                    {`工具：${model.tool} · 提供方：${model.providerId} · 模型 ID：${model.modelId} · 思考强度：${model.variant}`}
                  </span>
                  {model.state === 'supported' ? (
                    selectable && (
                      <Button
                        variant={group.selectedModelKey === key ? 'primary' : 'secondary'}
                        aria-pressed={group.selectedModelKey === key}
                        onClick={() => group.onSelectModel?.(model)}
                      >
                        {`选择模型 ${model.name || model.modelId}（${model.tool} / ${model.providerId} / ${model.modelId} / ${model.variant}）`}
                      </Button>
                    )
                  ) : (
                    <span className={styles.capabilityMatrixReason}>
                      {model.unavailableReason ??
                        (model.state === 'unsupported'
                          ? '该模型当前不可用：实例明确声明不支持。'
                          : '该模型当前不可用：能力未知或尚未确认，已隐藏选择控件。')}
                    </span>
                  )}
                </li>
              )
            })}
          </ul>
        )}
      </div>

      {projection && (
        <ConfigOptionsForm
          key={`${group.tool}:${group.instanceId}:${group.connectionGeneration}:${projection.supportsConfigOptions.state}:${JSON.stringify(
            projection.configOptions.map((option) => [
              option.id,
              option.currentValue,
              option.choices.map((choice) => choice.value),
            ]),
          )}`}
          group={group}
          onConfigSubmit={onConfigSubmit}
        />
      )}
    </section>
  )
}

export function TargetCapabilityMatrix({
  groups,
  onConfigSubmit,
}: {
  groups: CapabilityMatrixGroup[]
  onConfigSubmit?: (submission: ConfigSubmission) => void
}) {
  if (groups.length === 0) return null
  return (
    <section className={styles.capabilityMatrix} aria-label="多工具能力矩阵">
      {groups.map((group) => (
        <CapabilityMatrixGroupView
          key={capabilityGroupKey(group)}
          group={group}
          onConfigSubmit={onConfigSubmit}
        />
      ))}
    </section>
  )
}
