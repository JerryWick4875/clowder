import { Badge, Button, ChoiceSelect, Empty, Input } from '@clowder/ui'
import { useCallback, useEffect, useEffectEvent, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import styles from './App.module.css'
import {
  TargetCapabilityMatrix,
  capabilityModelKey,
  isTargetCapabilitiesFailClosed,
  parseTargetCapabilities,
  type CapabilityMatrixModel,
  type ParsedTargetCapabilities,
} from './TargetCapabilityMatrix'

export interface ChatTarget {
  environmentId: string
  deviceName: string
  systemAccount: string
  instanceId: string
  toolLabel: string
  directory: string
  canonicalDirectory: string
  connectionGeneration: number
  model: {
    provider_id: string
    id: string
    variant: string
  }
}

export interface TargetEnvironment {
  id: string
  device_name: string
  system_account: string
  status: 'online' | 'offline' | 'revoked'
  connection_generation: number | null
}

interface InstanceView {
  id: string
  tool: string
  tool_label: string
  system_account: string
  status: string
}

interface InstanceCatalog {
  environmentId: string
  generation: number
  instances: InstanceView[]
}

interface ModelView {
  provider_id: string
  id: string
  name: string
  variants: string[]
  tools: boolean
}

interface ValidationBinding {
  environmentId: string
  instanceId: string
  directory: string
  connectionGeneration: number
}

type Validation =
  | { status: 'idle' }
  | { status: 'validating'; binding: ValidationBinding }
  | { status: 'invalid'; error: string }
  | { status: 'error'; error: string }
  | {
      status: 'valid'
      binding: ValidationBinding
      canonicalDirectory: string
      models: ModelView[]
      recheckPending: boolean
      capabilities: ParsedTargetCapabilities | null
      supportsBotPrompt: boolean
    }

const ENVIRONMENT_STATUS_LABEL: Record<TargetEnvironment['status'], string> = {
  online: '在线',
  offline: '离线',
  revoked: '已撤销',
}

const INSTANCE_STATUS_LABEL: Record<string, string> = {
  available: '可用',
  not_installed: '工具未安装',
  tool_unavailable: '工具暂时不可用',
}

// Frozen `(tool, tool_label)` pairs shared with the protocol table, Server
// validate_instance_list and Daemon AdapterFactory::tool_label().
const TOOL_LABEL_PAIRS: Readonly<Record<string, string>> = Object.freeze({
  opencode: 'OpenCode',
  codex: 'Codex',
  hermes: 'Hermes',
})

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function validInstanceId(value: unknown): value is string {
  if (typeof value !== 'string') return false
  const count = Array.from(value).length
  if (count < 1 || count > 64 || value === '.' || value === '..') return false
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    const isDigit = code >= 0x30 && code <= 0x39
    const isUpper = code >= 0x41 && code <= 0x5a
    const isLower = code >= 0x61 && code <= 0x7a
    if (
      !isDigit &&
      !isUpper &&
      !isLower &&
      code !== 0x2d &&
      code !== 0x5f &&
      code !== 0x2e
    ) {
      return false
    }
  }
  return true
}

function validGeneration(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
}

function validModelLabel(value: unknown, maxChars: number): value is string {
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

function validCanonicalDirectory(
  value: unknown,
  directory: string,
  windows: unknown,
  allowWindows: boolean,
): value is string {
  if (typeof value !== 'string' || directoryFormatError(value)) return false
  if (windows === undefined) return value.startsWith('/')
  if (
    windows !== true || !allowWindows || value !== directory ||
    !/^[a-zA-Z]:\\/.test(value) || new TextEncoder().encode(value).length > 4096
  ) return false
  return value.slice(3).split('\\').every((part) => {
    const base = part.split('.')[0]!.trimEnd()
    return part.length > 0 &&
      !/[/:?*"<>|]|[ .]$/u.test(part) &&
      !/^(?:con|prn|aux|nul|conin\$|conout\$|(?:com|lpt)[0-9¹²³])$/i.test(base)
  })
}

function parseInstances(
  value: unknown,
  expectedEnvironmentId: string,
  expectedGeneration: number,
): InstanceView[] | null {
  if (!isRecord(value) || !isRecord(value.environment)) return null
  if (value.environment.id !== expectedEnvironmentId) return null
  if (
    !validGeneration(expectedGeneration) ||
    value.environment.connection_generation !== expectedGeneration
  ) {
    return null
  }
  if (!Array.isArray(value.instances)) return null
  const instances: InstanceView[] = []
  const seenIds = new Set<string>()
  for (const entry of value.instances) {
    if (!isRecord(entry)) return null
    if (
      !validInstanceId(entry.id) ||
      seenIds.has(entry.id) ||
      typeof entry.tool !== 'string' ||
      typeof entry.tool_label !== 'string' ||
      !Object.prototype.hasOwnProperty.call(TOOL_LABEL_PAIRS, entry.tool) ||
      TOOL_LABEL_PAIRS[entry.tool] !== entry.tool_label ||
      typeof entry.system_account !== 'string' ||
      typeof entry.status !== 'string' ||
      !['available', 'not_installed', 'tool_unavailable'].includes(entry.status)
    ) {
      return null
    }
    seenIds.add(entry.id)
    instances.push({
      id: entry.id,
      tool: entry.tool,
      tool_label: entry.tool_label,
      system_account: entry.system_account,
      status: entry.status,
    })
  }
  return instances
}

function parseCheckResult(
  value: unknown,
  binding: ValidationBinding,
  expectedTool: string,
  directChat: boolean,
): {
  canonicalDirectory: string
  models: ModelView[]
  capabilities: ParsedTargetCapabilities | null
  supportsBotPrompt: boolean
} | null {
  if (!isRecord(value) || !isRecord(value.target) || !Array.isArray(value.models)) return null
  if (
    value.target.environment_id !== binding.environmentId ||
    value.target.instance_id !== binding.instanceId ||
    value.target.directory !== binding.directory ||
    !validCanonicalDirectory(
      value.target.canonical_directory, binding.directory,
      value.target.windows_direct_chat, directChat && expectedTool === 'opencode',
    ) ||
    !validGeneration(binding.connectionGeneration) ||
    value.target.connection_generation !== binding.connectionGeneration
  ) {
    return null
  }
  const models: ModelView[] = []
  const seenModels = new Set<string>()
  for (const entry of value.models) {
    if (!isRecord(entry)) return null
    if (
      typeof entry.provider_id !== 'string' ||
      typeof entry.id !== 'string' ||
      typeof entry.name !== 'string' ||
      typeof entry.tools !== 'boolean'
    ) {
      return null
    }
    if (
      !validModelLabel(entry.provider_id, 256) ||
      !validModelLabel(entry.id, 256) ||
      !validModelLabel(entry.name, 256)
    ) {
      return null
    }
    const selectionValue = JSON.stringify([entry.provider_id, entry.id])
    if (seenModels.has(selectionValue)) return null
    seenModels.add(selectionValue)
    if (entry.variants !== undefined && !Array.isArray(entry.variants)) return null
    const variants: string[] = []
    const seenVariants = new Set<string>()
    if (Array.isArray(entry.variants)) {
      for (const variant of entry.variants) {
        if (
          !validModelLabel(variant, 128) ||
          seenVariants.has(variant)
        ) {
          return null
        }
        seenVariants.add(variant)
        variants.push(variant)
      }
    }
    models.push({
      provider_id: entry.provider_id,
      id: entry.id,
      name: entry.name,
      variants,
      tools: entry.tools,
    })
  }
  let capabilities: ParsedTargetCapabilities | null = null
  if (Object.prototype.hasOwnProperty.call(value, 'target_capabilities')) {
    if (value.target_capabilities === null) {
      // An explicit null projection is not the old Server compatibility window
      // (old Servers omit the field); fail closed without guessing capabilities.
      capabilities = {
        interactions: null,
        supportsInterrupt: false,
        interruptCapability: 'unknown',
        projection: null,
        blocked: true,
        fatal: false,
        reason: '当前连接尚未确认实例能力，已按不可用处理。',
      }
    } else {
      capabilities = parseTargetCapabilities(value.target_capabilities, {
        tool: expectedTool,
        instanceId: binding.instanceId,
        connectionGeneration: binding.connectionGeneration,
      })
      if (capabilities?.fatal) return null
    }
  }
  return {
    canonicalDirectory: value.target.canonical_directory,
    models,
    capabilities,
    supportsBotPrompt: value.supports_bot_prompt === true,
  }
}

function modelSelectionValue(model: { provider_id: string; id: string }): string {
  return JSON.stringify([model.provider_id, model.id])
}

function directoryFormatError(value: string): string | null {
  if (Array.from(value).length > 4096) {
    return '工作目录过长（最多 4096 个字符），请缩短后重试。'
  }
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      return '工作目录不能包含控制字符，请检查输入。'
    }
  }
  return null
}

async function errorCode(response: Response): Promise<string> {
  try {
    const data: unknown = await response.json()
    if (isRecord(data) && typeof data.error === 'string') return data.error
  } catch {
    // Fall through to a generic failure category.
  }
  return 'query_failed'
}

type ErrorContext = 'instances' | 'check'

function errorMessage(code: string, context: ErrorContext = 'check'): string {
  switch (code) {
    case 'invalid_directory':
      return '目录无效、不存在或不在该实例允许的范围内。'
    case 'instance_not_found':
      return '该实例不存在、已移除或不属于当前运行环境，请重新选择。'
    case 'tool_not_installed':
      return 'Agent 工具未安装或不可执行，无法读取该目录的模型。'
    case 'tool_unavailable':
      return 'Agent 工具暂时不可用或启动失败，请稍后重试。'
    case 'login_unavailable':
      return 'Agent 工具未登录或上游凭据不可用，无法读取模型。'
    case 'rate_limited':
      return '上游暂时限流，请稍后重试。'
    case 'environment_offline':
      return context === 'instances'
        ? '运行环境已离线，无法读取实例列表。'
        : '运行环境已离线，无法校验目录。'
    case 'environment_revoked':
      return context === 'instances'
        ? '运行环境已撤销，无法读取实例列表。'
        : '运行环境已撤销，无法校验目录。'
    case 'target_timeout':
      return context === 'instances'
        ? '读取实例超时，目标运行环境未在时限内返回实例目录，请稍后重试。'
        : '目录校验超时，目标 Agent 工具未在时限内返回结果，请稍后重试。'
    case 'target_unavailable':
    case 'environment_unavailable':
      return context === 'instances'
        ? '目标运行环境当前不可用或连接已断开，无法读取实例，请稍后重试。'
        : '目标运行环境当前不可用或连接已断开，请稍后重试。'
    case 'target_mismatch':
      return context === 'instances'
        ? '实例目录响应与当前运行环境不一致，已停止使用该结果，请重试。'
        : '返回结果与当前选择的目标不一致，已停止使用该结果，请重新校验目录。'
    case 'target_query_failed':
      return '读取该环境的实例目录失败，请稍后重试。'
    case 'target_generation_mismatch':
      return '运行环境连接已变化，旧选择已作废，请重新选择实例并校验目录。'
    case 'execution_account_mismatch':
      return '运行环境实际系统账号与配对账号不一致，已拒绝目标探测。'
    case 'execution_account_unavailable':
      return '无法确认运行环境的实际系统账号，已拒绝目标探测。'
    default:
      return context === 'instances'
        ? '读取实例失败，请检查网络或稍后重试。'
        : '查询失败，请检查网络或稍后重试。'
  }
}

export function TargetSelection({
  environments,
  csrfToken,
  connection,
  onSessionExpired,
  onTargetChange,
  onHasSelectionChange,
  emptyContent,
  hasBotPrompt,
  directChat = false,
  renderDelegationPreview,
}: {
  environments: TargetEnvironment[] | null
  csrfToken: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  onSessionExpired: () => void
  emptyContent?: ReactNode
  directChat?: boolean
  hasBotPrompt?: boolean
  renderDelegationPreview?: (target: ChatTarget, tool: string) => ReactNode
  onTargetChange?: (target: ChatTarget | null) => void
  onHasSelectionChange?: (hasSelection: boolean) => void
}) {
  const [selectedEnvironmentId, setSelectedEnvironmentId] = useState<string | null>(null)
  const [catalog, setCatalog] = useState<InstanceCatalog | null>(null)
  const [instancesLoading, setInstancesLoading] = useState(false)
  const [instancesError, setInstancesError] = useState('')
  const [instancesReload, setInstancesReload] = useState(0)
  const [selectedInstanceId, setSelectedInstanceId] = useState<string | null>(null)
  const [directory, setDirectory] = useState('')
  const [validation, setValidation] = useState<Validation>({ status: 'idle' })
  const [selectedModel, setSelectedModel] = useState<string | null>(null)
  const [selectedVariant, setSelectedVariant] = useState<string | null>(null)

  // The environment is the first choice and clearing it resets every later one.
  const hasSelection = selectedEnvironmentId !== null
  useEffect(() => {
    onHasSelectionChange?.(hasSelection)
  }, [hasSelection, onHasSelectionChange])

  const instancesEpoch = useRef(0)
  const checkEpoch = useRef(0)
  const lastCheckedTarget = useRef<string | null>(null)
  const directoryForm = useRef<HTMLFormElement>(null)
  const activeCheck = useRef<AbortController | null>(null)
  const previousEnvironmentSignature = useRef('')
  const previousConnection = useRef(connection)
  const realtimeUsable = connection !== 'reconnecting'

  const selectedEnvironment = environments?.find((environment) => environment.id === selectedEnvironmentId) ?? null
  const selectedEnvironmentOnline = selectedEnvironment?.status === 'online'
  const selectedEnvironmentGeneration = validGeneration(
    selectedEnvironment?.connection_generation,
  )
    ? selectedEnvironment.connection_generation
    : null
  const hasValidGeneration = selectedEnvironmentGeneration !== null
  const environmentSignature = selectedEnvironment
    ? `${selectedEnvironment.id}:${selectedEnvironment.status}:${selectedEnvironmentGeneration ?? 'unknown'}`
    : ''
  const currentCatalog =
    catalog &&
    selectedEnvironment &&
    selectedEnvironment.status === 'online' &&
    selectedEnvironmentGeneration !== null &&
    realtimeUsable &&
    catalog.environmentId === selectedEnvironment.id &&
    catalog.generation === selectedEnvironmentGeneration
      ? catalog
      : null
  const instances = currentCatalog?.instances ?? null
  const selectedInstance =
    instances?.find((instance) => instance.id === selectedInstanceId) ?? null

  const invalidateSelection = useCallback(() => {
    checkEpoch.current += 1
    activeCheck.current?.abort()
    setValidation({ status: 'idle' })
    setSelectedModel(null)
    setSelectedVariant(null)
  }, [])

  const cancelPending = useEffectEvent(() => {
    if (validation.status === 'validating' || (validation.status === 'valid' && validation.recheckPending)) {
      invalidateSelection()
    }
  })
  useLayoutEffect(() => {
    window.addEventListener('offline', cancelPending)
    window.addEventListener('pagehide', cancelPending)
    return () => {
      checkEpoch.current += 1
      activeCheck.current?.abort()
      window.removeEventListener('offline', cancelPending)
      window.removeEventListener('pagehide', cancelPending)
    }
  }, [])

  // Losing the realtime channel invalidates any in-flight or previously
  // validated target; after reconnect the instance catalog is fetched again
  // and the directory must be re-validated even if the environment id is unchanged.
  useEffect(() => {
    const previous = previousConnection.current
    previousConnection.current = connection
    if (connection === 'reconnecting' && previous !== 'reconnecting') {
      instancesEpoch.current += 1
      setCatalog(null)
      setInstancesError('')
      setInstancesLoading(false)
      setSelectedInstanceId(null)
      invalidateSelection()
    }
  }, [connection, invalidateSelection])

  // Re-check whenever the selected environment disappears or its status
  // changes (offline, revoked, reconnected with a different directory state).
  useEffect(() => {
    if (environmentSignature === previousEnvironmentSignature.current) return
    previousEnvironmentSignature.current = environmentSignature
    instancesEpoch.current += 1
    invalidateSelection()
    setCatalog(null)
    setInstancesError('')
    setSelectedInstanceId(null)
  }, [environmentSignature, selectedEnvironment, invalidateSelection])

  useEffect(() => {
    if (selectedEnvironmentId && environments && !selectedEnvironment) {
      instancesEpoch.current += 1
      setSelectedEnvironmentId(null)
      setSelectedInstanceId(null)
      setDirectory('')
      setCatalog(null)
      setInstancesError('')
      invalidateSelection()
    }
  }, [selectedEnvironmentId, selectedEnvironment, environments, invalidateSelection])

  useEffect(() => {
    if (
      !selectedEnvironmentId ||
      !selectedEnvironmentOnline ||
      selectedEnvironmentGeneration === null ||
      !realtimeUsable
    ) {
      return
    }
    let cancelled = false
    const epoch = ++instancesEpoch.current
    const requestedId = selectedEnvironmentId
    const requestedGeneration = selectedEnvironmentGeneration
    setInstancesLoading(true)
    setCatalog(null)
    setInstancesError('')
    async function loadInstances() {
      try {
        const response = await fetch(
          `/api/environments/${encodeURIComponent(requestedId)}/instances`,
          { credentials: 'same-origin' },
        )
        if (cancelled || epoch !== instancesEpoch.current) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (!response.ok) {
          const code = await errorCode(response)
          if (cancelled || epoch !== instancesEpoch.current) return
          setInstancesError(errorMessage(code, 'instances'))
          return
        }
        const data: unknown = await response.json()
        if (cancelled || epoch !== instancesEpoch.current) return
        const parsed = parseInstances(data, requestedId, requestedGeneration)
        if (!parsed) {
          setInstancesError('查询失败：实例目录响应不属于当前运行环境。')
          return
        }
        setCatalog({
          environmentId: requestedId,
          generation: requestedGeneration,
          instances: parsed,
        })
      } catch {
        if (!cancelled && epoch === instancesEpoch.current) {
          setInstancesError('无法连接服务器，读取实例失败，请稍后重试。')
        }
      } finally {
        if (!cancelled && epoch === instancesEpoch.current) setInstancesLoading(false)
      }
    }
    void loadInstances()
    return () => {
      cancelled = true
    }
  }, [
    selectedEnvironmentId,
    selectedEnvironmentOnline,
    selectedEnvironmentGeneration,
    realtimeUsable,
    instancesReload,
    onSessionExpired,
  ])

  useEffect(() => {
    if (selectedInstanceId && instances && !instances.some((item) => item.id === selectedInstanceId)) {
      setSelectedInstanceId(null)
      invalidateSelection()
    }
  }, [instances, selectedInstanceId, invalidateSelection])

  function chooseEnvironment(next: string) {
    if (next === selectedEnvironmentId) return
    instancesEpoch.current += 1
    invalidateSelection()
    setSelectedEnvironmentId(next)
    setSelectedInstanceId(null)
    setDirectory('')
    setCatalog(null)
    setInstancesError('')
  }

  function chooseInstance(next: string) {
    if (next === selectedInstanceId) return
    invalidateSelection()
    setSelectedInstanceId(next)
  }

  async function validateDirectory() {
    if (!realtimeUsable || !selectedEnvironment || !selectedInstance) return
    if (!currentCatalog) return
    if (
      currentCatalog.environmentId !== selectedEnvironment.id ||
      currentCatalog.generation !== selectedEnvironmentGeneration
    ) {
      return
    }
    if (selectedEnvironment.status !== 'online' || selectedInstance.status !== 'available') return
    const connectionGeneration = selectedEnvironment.connection_generation
    if (!validGeneration(connectionGeneration)) return
    const binding: ValidationBinding = {
      environmentId: selectedEnvironment.id,
      instanceId: selectedInstance.id,
      directory,
      connectionGeneration,
    }
    if (!binding.directory.trim()) return
    const formatError = directoryFormatError(binding.directory)
    if (formatError) {
      invalidateSelection()
      setValidation({ status: 'invalid', error: formatError })
      return
    }
    // Cancelling a check does not make the same target eligible for a second automatic retry.
    const key = JSON.stringify(binding)
    const firstCheck = key !== lastCheckedTarget.current
    lastCheckedTarget.current = key
    const seq = ++checkEpoch.current
    activeCheck.current?.abort()
    const controller = new AbortController()
    activeCheck.current = controller
    const { signal } = controller
    setValidation({ status: 'validating', binding })
    setSelectedModel(null)
    setSelectedVariant(null)
    try {
      const response = await fetch(
        `/api/environments/${encodeURIComponent(binding.environmentId)}/target/check`,
        {
          method: 'POST',
          signal,
          credentials: 'same-origin',
          headers: {
            'Content-Type': 'application/json',
            'X-CSRF-Token': csrfToken,
          },
          body: JSON.stringify({
            instance_id: binding.instanceId,
            directory: binding.directory,
            connection_generation: binding.connectionGeneration,
          }),
        },
      )
      if (seq !== checkEpoch.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (!response.ok) {
        const code = await errorCode(response)
        if (seq !== checkEpoch.current) return
        if (code === 'target_generation_mismatch') {
          instancesEpoch.current += 1
          setSelectedInstanceId(null)
          setCatalog(null)
          setInstancesError('')
          invalidateSelection()
          setValidation({ status: 'error', error: errorMessage(code) })
          setInstancesReload((value) => value + 1)
          return
        }
        if (code === 'invalid_directory') {
          setValidation({ status: 'invalid', error: errorMessage(code) })
        } else {
          setValidation({ status: 'error', error: errorMessage(code) })
        }
        return
      }
      const data: unknown = await response.json()
      if (seq !== checkEpoch.current) return
      const parsed = parseCheckResult(data, binding, selectedInstance.tool, directChat)
      if (!parsed) {
        setValidation({ status: 'error', error: '查询失败：返回的目标与当前选择不一致。' })
        return
      }
      setValidation({
        status: 'valid',
        binding,
        canonicalDirectory: parsed.canonicalDirectory,
        models: parsed.models,
        recheckPending: firstCheck && parsed.models.length === 0 &&
          !isTargetCapabilitiesFailClosed(parsed.capabilities),
        capabilities: parsed.capabilities,
        supportsBotPrompt: parsed.supportsBotPrompt,
      })
    } catch {
      if (seq === checkEpoch.current) {
        setValidation({ status: 'error', error: '无法连接服务器，目录校验失败，请稍后重试。' })
      }
    }
  }

  const selectableEnvironments = (environments ?? []).filter(
    (environment) => environment.status !== 'revoked',
  )
  const environmentOptions = selectableEnvironments.map((environment) => ({
    value: environment.id,
    label: `${environment.device_name} · ${environment.system_account}`,
    detail: `${environment.id} · ${ENVIRONMENT_STATUS_LABEL[environment.status]}`,
    disabledReason: environment.status === 'online' ? undefined : '离线，无法选择',
  }))

  const instanceOptions = (instances ?? []).map((instance) => ({
    value: instance.id,
    label: `${instance.tool_label} · ${instance.id}`,
    detail: `系统账号：${instance.system_account}`,
    disabledReason:
      instance.status === 'available'
        ? undefined
        : (INSTANCE_STATUS_LABEL[instance.status] ?? '工具不可用'),
  }))

  const validationMatchesCurrent =
    (validation.status === 'valid' || validation.status === 'validating') &&
    selectedEnvironment !== null &&
    selectedInstance !== null &&
    hasValidGeneration &&
    realtimeUsable &&
    validation.binding.environmentId === selectedEnvironment.id &&
    validation.binding.instanceId === selectedInstance.id &&
    validation.binding.directory === directory &&
    validation.binding.connectionGeneration === selectedEnvironmentGeneration
  const visibleValidation =
    validation.status === 'valid' && validationMatchesCurrent ? validation : null
  const activeValidating = validation.status === 'validating' && validationMatchesCurrent

  const recheck = useEffectEvent(() => {
    if (!visibleValidation?.recheckPending) return
    // The chat workspace keeps the target form mounted behind other pages.
    if (!navigator.onLine || directoryForm.current?.closest('[hidden]')) {
      invalidateSelection()
      return
    }
    void validateDirectory()
  })
  useEffect(() => {
    if (!visibleValidation?.recheckPending) return
    const seq = checkEpoch.current
    const timer = window.setTimeout(() => {
      if (seq === checkEpoch.current) recheck()
    }, 2000)
    return () => window.clearTimeout(timer)
  }, [visibleValidation])

  const capabilitiesFailClosed = isTargetCapabilitiesFailClosed(
    visibleValidation?.capabilities ?? null,
  )
  const availableModels =
    visibleValidation && !capabilitiesFailClosed ? visibleValidation.models : []
  const emptyCatalog = visibleValidation && !capabilitiesFailClosed && availableModels.length === 0
  const modelOptions = availableModels.map((model) => ({
    value: modelSelectionValue(model),
    label: model.name || model.id,
    detail: `提供方：${model.provider_id} · 模型 ID：${model.id}`,
  }))

  const activeModel = availableModels.find(
    (model) => modelSelectionValue(model) === selectedModel,
  )
  // Delegation catalogs use an empty variant for unparameterized models.
  // Direct chat still requires its default sentinel.
  const implicitVariant = renderDelegationPreview ? '' : 'default'
  const resolvedVariant = activeModel
    ? activeModel.variants.length === 0
      ? implicitVariant
      : selectedVariant && activeModel.variants.includes(selectedVariant)
        ? selectedVariant
        : null
    : null
  const selectedModelTupleKey =
    visibleValidation &&
    selectedInstance &&
    activeModel &&
    resolvedVariant !== null
      ? capabilityModelKey({
          tool: selectedInstance.tool,
          providerId: activeModel.provider_id,
          modelId: activeModel.id,
          variant: resolvedVariant,
        })
      : null
  const showCapabilityMatrix = Boolean(
    visibleValidation?.capabilities &&
      (visibleValidation.capabilities.projection !== null ||
        visibleValidation.capabilities.blocked),
  )
  const matrixModels: CapabilityMatrixModel[] = visibleValidation
    ? visibleValidation.models.flatMap((model) =>
        (model.variants.length === 0 ? ['default'] : model.variants).map((variant) => ({
          tool: selectedInstance?.tool ?? visibleValidation.capabilities?.projection?.tool ?? 'opencode',
          providerId: model.provider_id,
          modelId: model.id,
          variant,
          name: model.name,
          tools: model.tools,
          state: capabilitiesFailClosed ? ('blocked' as const) : ('supported' as const),
        })),
      )
    : []
  const sendTarget: ChatTarget | null =
    visibleValidation &&
    selectedEnvironment &&
    selectedInstance &&
    activeModel &&
    resolvedVariant !== null
      ? {
          environmentId: selectedEnvironment.id,
          deviceName: selectedEnvironment.device_name,
          systemAccount: selectedEnvironment.system_account,
          instanceId: selectedInstance.id,
          toolLabel: selectedInstance.tool_label,
          directory: visibleValidation.binding.directory,
          canonicalDirectory: visibleValidation.canonicalDirectory,
          connectionGeneration: visibleValidation.binding.connectionGeneration,
          model: {
            provider_id: activeModel.provider_id,
            id: activeModel.id,
            variant: resolvedVariant,
          },
        }
      : null
  const targetKey = sendTarget ? JSON.stringify(sendTarget) : ''
  const targetRef = useRef<ChatTarget | null>(sendTarget)
  const onTargetChangeRef = useRef(onTargetChange)
  targetRef.current = sendTarget
  onTargetChangeRef.current = onTargetChange
  useEffect(() => {
    onTargetChangeRef.current?.(targetRef.current)
  }, [targetKey])

  const canValidate =
    Boolean(selectedEnvironment) &&
    selectedEnvironment?.status === 'online' &&
    hasValidGeneration &&
    realtimeUsable &&
    Boolean(currentCatalog) &&
    Boolean(selectedInstance) &&
    selectedInstance?.status === 'available' &&
    directory.trim().length > 0 &&
    validation.status !== 'validating'

  return (
    <section className={styles.targetPanel} aria-label={renderDelegationPreview ? '委派目标选择' : '发送前目标选择'}>
      {!renderDelegationPreview && (
        <div>
          <h2>发送前选择目标</h2>
          <p className={styles.note}>先选择设备、系统账号和 Agent 实例，再校验工作目录并选择模型。</p>
        </div>
      )}
      {connection === 'reconnecting' && (
        <p role="status" className={styles.notice}>
          实时连接已断开，目录状态可能过期；重连前请勿依赖当前选择。
        </p>
      )}
      {environments === null ? (
        <p className={styles.note}>正在加载可选运行环境…</p>
      ) : selectableEnvironments.length === 0 ? (
        <Empty title="暂无可选运行环境">
          {emptyContent ?? <span>当前没有已配对且未撤销的运行环境，接入 Daemon 后可在这里选择目标。</span>}
        </Empty>
      ) : (
        <ChoiceSelect
          label="运行环境"
          options={environmentOptions}
          value={selectedEnvironmentId}
          onChange={chooseEnvironment}
        />
      )}

      {selectedEnvironment && selectedEnvironment.status !== 'online' && (
        <p role="alert" className={styles.error}>
          {selectedEnvironment.status === 'revoked'
            ? '该运行环境已撤销，不能查询实例或目录，请选择其他在线环境。'
            : '该运行环境已离线，无法查询实例或校验目录；恢复在线后再试。'}
        </p>
      )}

      {selectedEnvironment && selectedEnvironment.status === 'online' && !hasValidGeneration && (
        <p role="alert" className={styles.error}>
          该运行环境缺少有效的连接代次，暂时不能加载实例或校验目录，请等待目录更新后重试。
        </p>
      )}

      {selectedEnvironment &&
        selectedEnvironment.status === 'online' &&
        hasValidGeneration &&
        realtimeUsable && (
          <>
            {instancesError ? (
              <div className={styles.environmentError}>
                <p role="alert" className={styles.error}>
                  {instancesError}
                </p>
                <Button onClick={() => setInstancesReload((value) => value + 1)}>重试</Button>
              </div>
            ) : instancesLoading || instances === null ? (
              <p role="status" className={styles.note}>
                正在读取该运行环境的 Agent 实例…
              </p>
            ) : instances.length === 0 ? (
              <Empty title="暂无 Agent 实例">
                <span>该运行环境未配置当前账号可用的 Agent 工具实例。</span>
              </Empty>
            ) : (
              <ChoiceSelect
                label="Agent 实例"
                options={instanceOptions}
                value={selectedInstanceId}
                onChange={chooseInstance}
              />
            )}
          </>
        )}

      {directChat && selectedInstance?.tool === 'codex' && selectedInstance.status === 'available' && (
        <p role="status" className={styles.notice}>
          Clowder 目前以只读模式启动 Codex，适合审阅代码。如需写入文件，请另行确认哪些环境支持写入。
        </p>
      )}

      {selectedEnvironment &&
        selectedEnvironment.status === 'online' &&
        selectedInstance &&
        selectedInstance.status !== 'available' && (
          <p role="alert" className={styles.error}>
            {selectedInstance.status === 'not_installed'
              ? '该实例的 Agent 工具未安装或不可执行，无法校验目录。'
              : '该实例的 Agent 工具当前不可用，无法校验目录。'}
          </p>
        )}

      {selectedEnvironment &&
        selectedEnvironment.status === 'online' &&
        hasValidGeneration &&
        realtimeUsable &&
        selectedInstance &&
        selectedInstance.status === 'available' && (
          <form
            ref={directoryForm}
            className={styles.directoryForm}
            onSubmit={(event) => {
              event.preventDefault()
              void validateDirectory()
            }}
          >
            <Input
              label="工作目录"
              name="directory"
              placeholder="输入工作目录的绝对路径"
              aria-describedby={validation.status === 'error' ? 'directory-error' : undefined}
              value={directory}
              onChange={(event) => {
                setDirectory(event.target.value)
                if (validation.status !== 'idle' && validation.status !== 'validating') {
                  invalidateSelection()
                }
              }}
              error={validation.status === 'invalid' ? validation.error : undefined}
              disabled={activeValidating}
            />
            <Button
              type="submit"
              variant={visibleValidation ? 'secondary' : 'primary'}
              busy={activeValidating}
              disabled={!canValidate}
              aria-describedby={!directory.trim() ? 'directory-hint' : undefined}
            >
              {emptyCatalog ? '重试读取模型' : '校验目录'}
            </Button>
          </form>
        )}

      {selectedInstance?.status === 'available' && !directory.trim() && (
        <p className={styles.note} id="directory-hint">输入工作目录后可校验。</p>
      )}
      {activeValidating && (
        <p role="status" className={styles.note}>
          正在校验该实例的工作目录并读取实际模型列表…
        </p>
      )}
      {validation.status === 'error' && (
        <p role="alert" className={styles.error} id="directory-error">
          {validation.error}
        </p>
      )}
      {visibleValidation && (
        <div className={styles.targetResult} aria-label="目录校验结果">
          <div className={styles.environmentMeta}>
            <span className={styles.directoryPath}>
              {`实际目录：「${visibleValidation.canonicalDirectory}」`}
            </span>
          </div>
          {hasBotPrompt && !visibleValidation.supportsBotPrompt && (
            <p role="status" className={styles.error}>
              当前目标不支持 Bot 职责说明。可保存配置，但发送前需要升级运行环境、改选目标或清空提示词。
            </p>
          )}
          {!renderDelegationPreview && showCapabilityMatrix && visibleValidation.capabilities && selectedInstance && (
            <TargetCapabilityMatrix
              groups={[
                {
                  tool:
                    visibleValidation.capabilities.projection?.tool ?? selectedInstance.tool,
                  toolLabel: selectedInstance.tool_label,
                  instanceId: selectedInstance.id,
                  connectionGeneration: visibleValidation.binding.connectionGeneration,
                  capabilities: visibleValidation.capabilities,
                  models: matrixModels,
                  selectedModelKey: selectedModelTupleKey,
                  onSelectModel: (model) => {
                    if (model.state !== 'supported') return
                    const targetModel = availableModels.find(
                      (candidate) =>
                        candidate.provider_id === model.providerId &&
                        candidate.id === model.modelId,
                    )
                    if (!targetModel) return
                    const variantAllowed =
                      targetModel.variants.length === 0
                        ? model.variant === 'default'
                        : targetModel.variants.includes(model.variant)
                    if (!variantAllowed) return
                    setSelectedModel(modelSelectionValue(targetModel))
                    setSelectedVariant(
                      targetModel.variants.length === 0 ? null : model.variant,
                    )
                  },
                },
              ]}
            />
          )}
          {availableModels.length === 0 ? (
            <p role="status" className={styles.note}>
              {capabilitiesFailClosed
                ? '当前能力未知或尚未确认，不提供模型或配置选项。'
                : visibleValidation.recheckPending
                  ? '暂未读取到可用模型，约 2 秒后自动复查一次。'
                  : '仍未读取到可用模型。请检查该实例的模型提供方配置和登录状态，再点「重试读取模型」。'}
            </p>
          ) : (
            <>
              <ChoiceSelect
                label="模型"
                options={modelOptions}
                value={selectedModel}
                onChange={(next) => {
                  setSelectedModel(next)
                  setSelectedVariant(null)
                }}
              />
              {activeModel && (
                <>
                  <p className={styles.note}>
                    {activeModel.tools
                      ? '该模型声明支持工具调用。'
                      : '该模型未声明工具调用能力，不提供相关选项。'}
                  </p>
                  {activeModel.variants.length === 0 ? (
                    <p className={styles.note}>该模型未声明思考强度选项，不提供额外参数。</p>
                  ) : (
                    <ChoiceSelect
                      label="思考强度"
                      options={activeModel.variants.map((variant) => ({
                        value: variant,
                        label: variant,
                      }))}
                      value={selectedVariant}
                      onChange={setSelectedVariant}
                    />
                  )}
                </>
              )}
            </>
          )}
        </div>
      )}

      {selectedEnvironment && (
        <details className={styles.identifiers}>
          <summary>查看环境与实例详情</summary>
          <div className={styles.targetSummary} aria-label="已选运行环境">
            <div className={styles.environmentMeta}>
              <strong>
                {selectedEnvironment.device_name} · {selectedEnvironment.system_account}
              </strong>
              <span>系统账号：{selectedEnvironment.system_account}</span>
              <code>{selectedEnvironment.id}</code>
            </div>
            <Badge
              tone={
                selectedEnvironment.status === 'online'
                  ? 'success'
                  : selectedEnvironment.status === 'revoked'
                    ? 'danger'
                    : 'warning'
              }
            >
              {ENVIRONMENT_STATUS_LABEL[selectedEnvironment.status]}
            </Badge>
          </div>
          {instances && instances.length > 0 && (
            <ul className={styles.instanceList} aria-label="实例核对">
              {instances.map((instance) => (
                <li key={instance.id}>
                  <div className={styles.environmentMeta}>
                    <strong>
                      {instance.tool_label} · {instance.id}
                    </strong>
                    <span>系统账号：{instance.system_account}</span>
                  </div>
                  <Badge tone={instance.status === 'available' ? 'success' : 'warning'}>
                    {INSTANCE_STATUS_LABEL[instance.status] ?? '工具不可用'}
                  </Badge>
                </li>
              ))}
            </ul>
          )}
          {activeModel && (
            <p className={styles.note}>
              {`已选模型：提供方 ${activeModel.provider_id} · 模型 ID ${activeModel.id}`}
            </p>
          )}
        </details>
      )}
      {sendTarget && selectedInstance && renderDelegationPreview?.(sendTarget, selectedInstance.tool)}
    </section>
  )
}
