import { Badge, Button, CodeBlock, Empty } from '@clowder/ui'
import {
  Check,
  ChevronDown,
  ChevronRight,
  FileText,
  Folder,
  FolderOpen,
} from 'lucide-react'
import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from 'react'
import {
  REFERENCE_SHA256,
  type ChatReference,
  type ReferenceObservation,
  type ReferenceRead,
  type ReferenceTargetEntry,
} from './Chat'
import { ExcerptRange, PreviewContent, type CopyExcerpt, type RenderExcerpt } from './Excerpt'
import { FileDraft, useFileDraftGuard, validFileText, type DraftGuard } from './FileDraft'
import styles from './SessionFiles.module.css'

type ContentKind = 'text' | 'binary' | 'invalid_utf8'

interface FileBinding {
  account: string
  session_id: string
  environment_id: string
  instance_id: string
  system_account: string
  connection_generation: number
  root: string
}

interface FileNode {
  path: string | null
  parent_path: string
  name: string | null
  kind: 'file' | 'directory' | 'invalid_utf8'
  depth: number
  size_bytes: number | null
  readable: boolean
  truncated: boolean
  error: string | null
}

interface FileEnvelope {
  request_id: string
  action: 'tree' | 'read'
  ok: boolean
  binding: FileBinding | null
  path: string
  complete: boolean
  truncated: boolean
  truncation_reason: string | null
  content_kind: 'tree' | ContentKind | null
  nodes: FileNode[]
  content: string | null
  size_bytes: number | null
  digest: string | null
  error: string | null
}

type TreeStatus = 'idle' | 'loading' | 'ready' | 'cancelled' | 'error'

interface TreeState {
  status: TreeStatus
  nodes: FileNode[]
  complete: boolean
  truncated: boolean
  truncationReason: string | null
  requestId: string | null
  errorCode: string | null
}

type PreviewStatus = 'idle' | 'loading' | 'ready' | 'cancelled' | 'error'

interface PreviewState {
  status: PreviewStatus
  path: string
  contentKind: ContentKind | null
  content: string | null
  complete: boolean
  truncated: boolean
  truncationReason: string | null
  sizeBytes: number | null
  digest: string | null
  /** Session binding echoed by the envelope that produced `digest`. */
  binding: FileBinding | null
  requestId: string | null
  errorCode: string | null
  retryable: boolean
}

interface TreeRow {
  key: string
  node: FileNode
  level: number
  hasChildren: boolean
}

interface ExpectedEnvelope {
  childTarget?: SessionFilesProps['childTarget']
  action: 'tree' | 'read'
  sessionId: string
  environmentId: string
  root: string
  generation: number
  path: string
}

type FetchResult =
  | { kind: 'ok'; envelope: FileEnvelope }
  | { kind: 'error'; code: string }
  | { kind: 'cancelled' }

type PendingFocus = 'tree-status' | 'tree-cancel' | 'preview-status' | 'preview-cancel'

export interface SessionFilesProps {
  sessionId: string
  environmentId: string
  directory: string
  environmentStatus: 'online' | 'offline' | 'revoked' | null
  connectionGeneration: number | null
  connection: 'connecting' | 'connected' | 'reconnecting'
  onSessionExpired: () => void
  draftGuard?: DraftGuard
  rootSession?: Pick<ChatReference['binding'], 'instance_id' | 'system_account'>
  childTarget?: Pick<ChatReference['binding'], 'instance_id' | 'system_account'>
  onCopy?: CopyExcerpt
  renderExcerpt?: RenderExcerpt
  /** Adds a complete text preview as a draft reference; omitted hides the control. */
  onAddReference?: (reference: ChatReference) => void
  /** How the active draft relates to a candidate (`absent` / `added` / `changed`). */
  referenceStatus?: (candidate: ChatReference) => 'absent' | 'added' | 'changed'
  /** Reports the latest definitive verdict for a reference target. */
  onReferenceObserved?: (observation: ReferenceObservation, readToken?: number) => void
  /**
   * Called when a preview read starts, with the target it reads; returns the
   * composer's handle for that read, whose token the resulting verdict
   * carries so the composer can tell whether a Server refusal of the target
   * predates the read, and whose `end` the panel calls when it supersedes,
   * cancels or abandons the read.
   */
  beginReferenceRead?: (target: ReferenceTargetEntry) => ReferenceRead
  /** Reports the reference the panel currently offers to add (null for none). */
  onReferenceCandidateChange?: (candidate: ChatReference | null) => void
}

/**
 * Verdicts that make a previously referenced file unusable as sent and are
 * reported to the composer fail-closed. Besides content verdicts (unreadable,
 * missing, non-regular, invalid UTF-8, truncated tree, response too large,
 * forbidden or invalid paths) this deliberately includes binding and
 * environment verdicts (session / generation / account mismatch, protocol
 * mismatch, offline, revoked, unavailable): a reference that cannot be
 * re-verified against the current binding is not safe to send either. Only
 * transient failures (network, timeout, concurrency) and cancellations say
 * nothing about the content and are not reported.
 */
const REFERENCE_BREAKING_CODES = new Set([
  'forbidden',
  'permission_denied',
  'unreadable',
  'file_not_found',
  'non_regular_file',
  'symlink_not_allowed',
  'not_a_directory',
  'invalid_utf8',
  'tree_truncated',
  'response_too_large',
  'git_path_forbidden',
  'invalid_path',
  'invalid_request',
  'invalid_directory',
  'binding_mismatch',
  'protocol_error',
  'environment_offline',
  'environment_revoked',
  'environment_unavailable',
  'generation_mismatch',
  'target_generation_mismatch',
  'session_binding_mismatch',
  'environment_mismatch',
  'instance_not_found',
  'account_mismatch',
  'execution_account_mismatch',
  'execution_account_unavailable',
  'not_found',
])

// A failed read normally leaves the draft intact. Losing the authority or
// binding that made the original editable invalidates the preview itself.
const DRAFT_INVALIDATING_CODES = new Set([
  'unauthenticated', 'forbidden', 'permission_denied', 'not_found', 'invalid_directory',
  'binding_mismatch', 'session_binding_mismatch', 'generation_mismatch', 'target_generation_mismatch',
  'environment_revoked', 'environment_mismatch', 'instance_not_found', 'account_mismatch',
  'execution_account_mismatch', 'execution_account_unavailable',
])

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function validGeneration(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
}

function isAbortError(error: unknown): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'name' in error &&
    (error as { name?: unknown }).name === 'AbortError'
  )
}

function parseBinding(value: unknown): FileBinding | null | undefined {
  if (value === null || value === undefined) return null
  if (!isRecord(value)) return undefined
  const stringFields = [
    'account',
    'session_id',
    'environment_id',
    'instance_id',
    'system_account',
    'root',
  ] as const
  for (const field of stringFields) {
    if (typeof value[field] !== 'string') return undefined
  }
  if (!validGeneration(value.connection_generation)) return undefined
  return {
    account: value.account as string,
    session_id: value.session_id as string,
    environment_id: value.environment_id as string,
    instance_id: value.instance_id as string,
    system_account: value.system_account as string,
    connection_generation: value.connection_generation as number,
    root: value.root as string,
  }
}

function parseNode(value: unknown): FileNode | null {
  if (!isRecord(value)) return null
  if (value.path !== null && typeof value.path !== 'string') return null
  if (typeof value.parent_path !== 'string') return null
  if (value.name !== null && typeof value.name !== 'string') return null
  if (value.kind !== 'file' && value.kind !== 'directory' && value.kind !== 'invalid_utf8') {
    return null
  }
  if (
    typeof value.depth !== 'number' ||
    !Number.isSafeInteger(value.depth) ||
    value.depth < 0
  ) {
    return null
  }
  const sizeBytes = value.size_bytes
  if (
    sizeBytes !== null &&
    sizeBytes !== undefined &&
    (typeof sizeBytes !== 'number' || !Number.isSafeInteger(sizeBytes) || sizeBytes < 0)
  ) {
    return null
  }
  if (typeof value.readable !== 'boolean' || typeof value.truncated !== 'boolean') return null
  const rawError = value.error
  if (rawError !== null && rawError !== undefined && typeof rawError !== 'string') return null
  return {
    path: value.path,
    parent_path: value.parent_path,
    name: value.name,
    kind: value.kind,
    depth: value.depth,
    size_bytes: typeof sizeBytes === 'number' ? sizeBytes : null,
    readable: value.readable,
    truncated: value.truncated,
    error: typeof rawError === 'string' ? rawError : null,
  }
}

function parseFileEnvelope(value: unknown): FileEnvelope | null {
  if (!isRecord(value)) return null
  if (typeof value.request_id !== 'string' || value.request_id.length === 0) return null
  if (value.action !== 'tree' && value.action !== 'read') return null
  if (typeof value.ok !== 'boolean') return null
  if (typeof value.path !== 'string') return null
  if (typeof value.complete !== 'boolean' || typeof value.truncated !== 'boolean') return null
  const rawReason = value.truncation_reason
  if (
    rawReason !== null &&
    rawReason !== undefined &&
    (typeof rawReason !== 'string' || !['max_depth', 'max_nodes', 'max_bytes'].includes(rawReason))
  ) {
    return null
  }
  const rawKind = value.content_kind
  if (rawKind !== null && rawKind !== undefined && typeof rawKind !== 'string') return null
  const contentKind = rawKind ?? null
  if (
    contentKind !== null &&
    contentKind !== 'tree' &&
    contentKind !== 'text' &&
    contentKind !== 'binary' &&
    contentKind !== 'invalid_utf8'
  ) {
    return null
  }
  if (!Array.isArray(value.nodes)) return null
  const nodes: FileNode[] = []
  for (const entry of value.nodes) {
    const node = parseNode(entry)
    if (!node) return null
    nodes.push(node)
  }
  const rawContent = value.content
  if (rawContent !== null && rawContent !== undefined && typeof rawContent !== 'string') return null
  const rawSize = value.size_bytes
  if (
    rawSize !== null &&
    rawSize !== undefined &&
    (typeof rawSize !== 'number' || !Number.isSafeInteger(rawSize) || rawSize < 0)
  ) {
    return null
  }
  const rawDigest = value.digest
  if (rawDigest !== null && rawDigest !== undefined && typeof rawDigest !== 'string') return null
  const rawError = value.error
  if (rawError !== null && rawError !== undefined && typeof rawError !== 'string') return null
  const binding = parseBinding(value.binding)
  if (binding === undefined) return null
  return {
    request_id: value.request_id,
    action: value.action,
    ok: value.ok,
    binding,
    path: value.path,
    complete: value.complete,
    truncated: value.truncated,
    truncation_reason: typeof rawReason === 'string' ? rawReason : null,
    content_kind: contentKind as FileEnvelope['content_kind'],
    nodes,
    content: typeof rawContent === 'string' ? rawContent : null,
    size_bytes: typeof rawSize === 'number' ? rawSize : null,
    digest: typeof rawDigest === 'string' ? rawDigest : null,
    error: typeof rawError === 'string' ? rawError : null,
  }
}

function bindingMatches(binding: FileBinding | null, expected: ExpectedEnvelope): boolean {
  if (!binding) return false
  const target = expected.childTarget
  if (target && (!binding.account.trim() || binding.instance_id !== target.instance_id ||
      binding.system_account !== target.system_account)) return false
  if (binding.session_id !== expected.sessionId) return false
  if (binding.environment_id !== expected.environmentId) return false
  if (binding.connection_generation !== expected.generation) return false
  if (expected.root.length > 0 && binding.root !== expected.root) return false
  return true
}

function fallbackStatusError(status: number): string {
  switch (status) {
    case 403:
      return 'forbidden'
    case 404:
      return 'not_found'
    case 413:
      return 'response_too_large'
    case 429:
      return 'concurrency_limit_exceeded'
    case 501:
      return 'unsupported_platform'
    case 504:
      return 'timeout'
    default:
      return status >= 500 ? 'internal_error' : 'query_failed'
  }
}

async function fetchFileEnvelope(
  url: string,
  expected: ExpectedEnvelope,
  signal: AbortSignal,
): Promise<FetchResult> {
  let response: Response
  try {
    response = await fetch(url, { credentials: 'same-origin', cache: 'no-store', signal })
  } catch (error) {
    if (signal.aborted || isAbortError(error)) return { kind: 'cancelled' }
    return { kind: 'error', code: 'network_error' }
  }
  if (response.status === 401) {
    return { kind: 'error', code: 'unauthenticated' }
  }
  let data: unknown = null
  try {
    data = await response.json()
  } catch {
    // Keep the status-based fallback below when the body is not JSON.
  }
  const rawError =
    isRecord(data) && typeof data.error === 'string' && data.error.length > 0
      ? data.error
      : null
  if (!response.ok) {
    return { kind: 'error', code: rawError ?? fallbackStatusError(response.status) }
  }
  const envelope = parseFileEnvelope(data)
  if (!envelope) return { kind: 'error', code: rawError ?? 'protocol_error' }
  if (!envelope.ok) return { kind: 'error', code: envelope.error ?? rawError ?? 'query_failed' }
  if (envelope.action !== expected.action) return { kind: 'error', code: 'binding_mismatch' }
  if (envelope.path !== expected.path) return { kind: 'error', code: 'binding_mismatch' }
  if (!bindingMatches(envelope.binding, expected)) {
    return { kind: 'error', code: 'binding_mismatch' }
  }
  return { kind: 'ok', envelope }
}

function errorMessage(code: string): string {
  switch (code) {
    case 'unauthenticated':
      return '登录已失效，请重新登录。'
    case 'bearer_cookie_conflict':
      return '认证状态冲突，请重新登录。'
    case 'too_many_attempts':
      return '请求过于频繁，请稍后重试。'
    case 'forbidden':
      return '没有读取工作区文件的权限。'
    case 'not_found':
      return '会话不存在或不属于当前账号。'
    case 'instance_not_found':
      return '会话绑定的实例不存在或已变化，无法读取文件。'
    case 'account_mismatch':
    case 'execution_account_mismatch':
    case 'execution_account_unavailable':
      return '执行账号核对未通过，已拒绝读取文件。'
    case 'environment_mismatch':
      return '运行环境与当前会话绑定不一致，已拒绝读取文件。'
    case 'invalid_query':
    case 'invalid_path':
      return '请求路径或参数无效，无法读取工作区文件。'
    case 'invalid_request':
      return '文件请求无效，无法读取工作区文件。'
    case 'tree_truncated':
      return '目录层级超过深度上限，未读取或显示该目录内容。'
    case 'git_path_forbidden':
      return '.git 目录受保护，文件面板不能读取。'
    case 'environment_offline':
      return '运行环境已离线，暂时无法读取工作区文件。'
    case 'environment_revoked':
      return '运行环境已撤销，无法读取工作区文件。'
    case 'environment_unavailable':
      return '运行环境当前不可用，暂时无法读取工作区文件。'
    case 'connection_connecting':
      return '实时连接正在建立，暂时无法读取文件；连接完成后将自动重新加载。'
    case 'connection_lost':
      return '实时连接已断开，暂时无法读取文件；恢复后将自动重新加载。'
    case 'generation_mismatch':
    case 'target_generation_mismatch':
      return '运行环境连接代次已变化或缺失，已清除旧文件内容；请等待环境重新连接后重试。'
    case 'binding_mismatch':
      return '文件响应与当前会话或连接代次不一致，已停止使用该结果。'
    case 'permission_denied':
      return '没有权限读取该项，未显示内容。'
    case 'unreadable':
      return '该内容无法读取，未显示内容。'
    case 'invalid_utf8':
      return '文件名或内容不是有效的 UTF-8，无法显示。'
    case 'symlink_not_allowed':
      return '该路径是符号链接，已拒绝读取。'
    case 'non_regular_file':
      return '该路径不是常规文件，无法预览。'
    case 'not_a_directory':
      return '该路径不是目录，无法展开。'
    case 'file_not_found':
      return '文件或目录不存在，可能已被移动或删除。'
    case 'response_too_large':
      return '文件响应超过大小上限，未显示内容。'
    case 'concurrency_limit_exceeded':
      return '同时读取的文件过多，请稍后重试。'
    case 'timeout':
      return '读取超时，请稍后重试。'
    case 'unsupported_platform':
      return '当前运行环境平台暂不支持文件读取。'
    case 'target_unavailable':
    case 'target_mismatch':
      return '运行环境当前不可用或目标不一致，无法读取文件。'
    case 'session_binding_mismatch':
      return '会话工作区绑定不一致，已拒绝读取。'
    case 'invalid_directory':
      return '工作目录无效或不在允许范围内。'
    case 'internal_error':
      return '服务暂时不可用，无法读取文件，请稍后重试。'
    case 'network_error':
      return '无法连接服务器，请检查网络后重试。'
    case 'protocol_error':
      return '文件响应格式无效，已停止使用该结果。'
    default:
      return '读取文件失败，请稍后重试。'
  }
}

function shouldRetryPreview(code: string): boolean {
  return new Set([
    'network_error',
    'timeout',
    'concurrency_limit_exceeded',
    'target_unavailable',
    'target_mismatch',
    'internal_error',
    'query_failed',
    'unreadable',
  ]).has(code)
}

function truncationMessage(reason: string | null, scope: 'tree' | 'file'): string {
  if (scope === 'tree') {
    if (reason === 'max_depth') return '目录层级超过深度上限，部分子目录未显示。'
    if (reason === 'max_nodes') return '文件数量超过节点上限，部分条目未显示。'
    return '文件树结果已截断，仅显示部分条目。'
  }
  if (reason === 'max_bytes') {
    return '文件超过 512 KiB 读取上限，仅显示前 512 KiB 内容，摘要不可用。'
  }
  return '文件内容已截断，仅显示部分内容，摘要不可用。'
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} 字节`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`
}

function emptyTree(overrides: Partial<TreeState> & Pick<TreeState, 'status'>): TreeState {
  const { status, ...rest } = overrides
  return {
    nodes: [],
    complete: false,
    truncated: false,
    truncationReason: null,
    requestId: null,
    errorCode: null,
    ...rest,
    status,
  }
}

function emptyPreview(overrides: Partial<PreviewState> & Pick<PreviewState, 'status'>): PreviewState {
  const { status, ...rest } = overrides
  return {
    path: '',
    contentKind: null,
    content: null,
    complete: false,
    truncated: false,
    truncationReason: null,
    sizeBytes: null,
    digest: null,
    binding: null,
    requestId: null,
    errorCode: null,
    retryable: false,
    ...rest,
    status,
  }
}

function buildTreeRows(nodes: FileNode[], expanded: Set<string>): TreeRow[] {
  const children = new Map<string, { node: FileNode; index: number }[]>()
  nodes.forEach((node, index) => {
    const parent = node.parent_path
    const list = children.get(parent) ?? []
    list.push({ node, index })
    children.set(parent, list)
  })
  const rows: TreeRow[] = []
  const visitedDirectories = new Set<string>()
  function walk(parentPath: string, level: number) {
    const entries = children.get(parentPath) ?? []
    for (const { node, index } of entries) {
      const key = node.path ?? `invalid:${parentPath}:${index}`
      const directoryChildren =
        node.kind === 'directory' && node.path ? (children.get(node.path) ?? []) : []
      rows.push({ key, node, level, hasChildren: directoryChildren.length > 0 })
      if (
        node.kind === 'directory' &&
        node.path &&
        expanded.has(node.path) &&
        directoryChildren.length > 0 &&
        !visitedDirectories.has(node.path)
      ) {
        visitedDirectories.add(node.path)
        walk(node.path, level + 1)
      }
    }
  }
  walk('', 1)
  return rows
}

function nodeReason(node: FileNode): string | null {
  if (node.kind === 'invalid_utf8') return '文件名不是有效的 UTF-8，无法显示。'
  if (!node.readable) return errorMessage(node.error ?? 'unreadable')
  if (node.kind === 'directory' && node.truncated) return truncationMessage('max_depth', 'tree')
  return null
}

export function SessionFiles({
  sessionId,
  environmentId,
  directory,
  environmentStatus,
  connectionGeneration,
  connection,
  onSessionExpired,
  childTarget,
  rootSession,
  draftGuard,
  onCopy,
  renderExcerpt,
  onAddReference,
  referenceStatus,
  onReferenceObserved,
  beginReferenceRead,
  onReferenceCandidateChange,
}: SessionFilesProps) {
  const generationValid = validGeneration(connectionGeneration)
  const generation = generationValid ? connectionGeneration : 0
  const blocker: string | null =
    environmentStatus === 'offline'
      ? 'environment_offline'
      : environmentStatus === 'revoked'
        ? 'environment_revoked'
        : environmentStatus === null
          ? 'environment_unavailable'
          : !generationValid
            ? 'generation_mismatch'
            : connection === 'connecting'
              ? 'connection_connecting'
              : connection === 'reconnecting'
                ? 'connection_lost'
                : null

  const [tree, setTree] = useState<TreeState>(() => emptyTree({ status: 'idle' }))
  const [preview, setPreview] = useState<PreviewState>(() => emptyPreview({ status: 'idle' }))
  const { guard, canLeave } = useFileDraftGuard(draftGuard)
  const [editing, setEditing] = useState<PreviewState | null>(null)
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set())
  const [selectedPath, setSelectedPath] = useState<string | null>(null)
  const [treeReload, setTreeReload] = useState(0)
  const [generationNotice, setGenerationNotice] = useState('')
  const [activeKey, setActiveKey] = useState<string | null>(null)

  const treeEpoch = useRef(0)
  const previewEpoch = useRef(0)
  const treeController = useRef<AbortController | null>(null)
  const previewController = useRef<AbortController | null>(null)
  // The composer's handle of the preview read in flight (null without
  // `beginReferenceRead`); ended when the read is superseded, cancelled or
  // the panel goes away. A read whose verdict was reported ends by itself.
  const previewRead = useRef<ReferenceRead | null>(null)
  const treeRef = useRef<HTMLUListElement>(null)
  const treeStatusRef = useRef<HTMLDivElement>(null)
  const treeCancelRef = useRef<HTMLButtonElement>(null)
  const previewStatusRef = useRef<HTMLDivElement>(null)
  const previewCancelRef = useRef<HTMLButtonElement>(null)
  const pendingFocus = useRef<PendingFocus | null>(null)
  const previousContext = useRef({
    sessionId,
    environmentId,
    generation: generationValid ? connectionGeneration : null,
  })

  const treeRows = useMemo(() => buildTreeRows(tree.nodes, expanded), [tree.nodes, expanded])
  const effectiveActiveKey =
    activeKey && treeRows.some((row) => row.key === activeKey)
      ? activeKey
      : (treeRows[0]?.key ?? null)

  useEffect(() => {
    const current = {
      sessionId,
      environmentId,
      generation: generationValid ? connectionGeneration : null,
    }
    const previous = previousContext.current
    const changed =
      previous.sessionId !== current.sessionId ||
      previous.environmentId !== current.environmentId ||
      previous.generation !== current.generation
    if (!changed) return
    previousContext.current = current
    if (
      previous.sessionId === current.sessionId &&
      previous.environmentId === current.environmentId &&
      previous.generation !== current.generation
    ) {
      setGenerationNotice(
        previous.generation !== null && current.generation !== null
          ? `运行环境连接代次已变化（${previous.generation} → ${current.generation}），已清除旧文件内容并按新代次重新加载。`
          : '运行环境连接代次已变化，已清除旧文件内容。',
      )
    } else {
      setGenerationNotice('')
    }
  }, [sessionId, environmentId, generationValid, connectionGeneration])

  useEffect(() => {
    const target = pendingFocus.current
    if (!target) return
    if (target === 'tree-status' && tree.status === 'cancelled') {
      pendingFocus.current = null
      treeStatusRef.current?.focus({ preventScroll: true })
    } else if (target === 'tree-cancel' && tree.status === 'loading') {
      pendingFocus.current = null
      treeCancelRef.current?.focus({ preventScroll: true })
    } else if (target === 'preview-status' && preview.status === 'cancelled') {
      pendingFocus.current = null
      previewStatusRef.current?.focus({ preventScroll: true })
    } else if (target === 'preview-cancel' && preview.status === 'loading') {
      pendingFocus.current = null
      previewCancelRef.current?.focus({ preventScroll: true })
    }
  }, [tree.status, preview.status])

  useEffect(() => {
    treeController.current?.abort()
    previewController.current?.abort()
    const epoch = ++treeEpoch.current
    previewEpoch.current += 1
    setEditing(null)
    setExpanded(new Set())
    setSelectedPath(null)
    setActiveKey(null)
    setPreview(emptyPreview({ status: 'idle' }))
    if (blocker) {
      setTree(emptyTree({ status: 'error', errorCode: blocker }))
      return
    }
    setTree(emptyTree({ status: 'loading' }))
    const controller = new AbortController()
    treeController.current = controller
    const generationAtRequest = generation
    void (async () => {
      const result = await fetchFileEnvelope(
        `/api/sessions/${encodeURIComponent(sessionId)}/files/tree?expected_generation=${generationAtRequest}`,
        {
          action: 'tree',
          sessionId,
          environmentId,
          childTarget,
          root: directory,
          generation: generationAtRequest,
          path: '',
        },
        controller.signal,
      )
      if (epoch !== treeEpoch.current) return
      if (result.kind === 'cancelled') {
        setTree(emptyTree({ status: 'cancelled' }))
        return
      }
      if (result.kind === 'error') {
        setTree(emptyTree({ status: 'error', errorCode: result.code }))
        if (result.code === 'unauthenticated') onSessionExpired()
        return
      }
      const envelope = result.envelope
      setTree(
        emptyTree({
          status: 'ready',
          nodes: envelope.nodes,
          complete: envelope.complete,
          truncated: envelope.truncated,
          truncationReason: envelope.truncation_reason,
          requestId: envelope.request_id,
        }),
      )
    })()
    return () => {
      controller.abort()
      previewController.current?.abort()
      previewRead.current?.end()
      if (treeEpoch.current === epoch) treeEpoch.current += 1
      previewEpoch.current += 1
    }
  }, [
    sessionId,
    environmentId,
    directory,
    childTarget,
    generation,
    environmentStatus,
    connection,
    treeReload,
    blocker,
    onSessionExpired,
  ])

  // Only definitive verdicts reach the composer: a usable digest when the
  // preview is complete text, an "unusable" reason when the target provably
  // cannot be referenced. Cancellations, transient failures and malformed
  // responses stay silent ("unknown" is not "changed"). A verdict read from
  // the server carries the token its read started with, so the composer can
  // keep refusals that arrived while that read was in flight, and treats the
  // digest as overtaken when one of them was evicted since; a verdict taken
  // from the already loaded tree (no read of the path) carries no token
  // and clears no refusal.
  function reportReferenceObservation(
    path: string,
    verdict: { digest: string } | { reason: string },
    readToken?: number,
  ) {
    if (!onReferenceObserved) return
    const base = { sessionId, kind: 'file' as const, path, diffScope: null }
    onReferenceObserved(
      'digest' in verdict
        ? { ...base, status: 'usable', digest: verdict.digest }
        : { ...base, status: 'unusable', reason: verdict.reason },
      readToken,
    )
  }

  function readFile(path: string, signal: AbortSignal) {
    return fetchFileEnvelope(
      `/api/sessions/${encodeURIComponent(sessionId)}/files/read?expected_generation=${generation}&path=${encodeURIComponent(path)}`,
      {
        action: 'read',
        sessionId,
        environmentId,
        childTarget,
        root: directory,
        generation,
        path,
      },
      signal,
    )
  }

  async function reread(signal: AbortSignal) {
    const { path, binding } = preview
    const read = beginReferenceRead?.({ sessionId, kind: 'file', path, diffScope: null })
    function failed(code: string) {
      if (REFERENCE_BREAKING_CODES.has(code)) reportReferenceObservation(path, { reason: code }, read?.token)
      if (DRAFT_INVALIDATING_CODES.has(code)) {
        setEditing(null)
        setPreview(emptyPreview({ status: 'error', path, errorCode: code }))
        if (code === 'unauthenticated') onSessionExpired()
      }
      return { error: errorMessage(code) }
    }
    try {
      const result = await readFile(path, signal)
      if (signal.aborted || result.kind === 'cancelled') return { error: '已取消核对。' }
      if (result.kind === 'error') return failed(result.code)
      const file = result.envelope
      if (!binding || !file.binding || binding.account !== file.binding.account ||
          binding.instance_id !== file.binding.instance_id || binding.system_account !== file.binding.system_account) {
        return failed('binding_mismatch')
      }
      if (file.content_kind !== 'text' || file.content === null || !file.complete || file.truncated ||
          file.truncation_reason !== null || file.error !== null || !file.digest || !REFERENCE_SHA256.test(file.digest) ||
          !validFileText(file.content, file.size_bytes)) {
        reportReferenceObservation(path, { reason: file.truncated ? 'truncated' : 'incomplete' }, read?.token)
        return { error: '无法读取完整的 UTF-8 文本，请检查文件格式和大小。' }
      }
      reportReferenceObservation(path, { digest: file.digest }, read?.token)
      return { content: file.content }
    } finally {
      read?.end()
    }
  }

  function startPreview(path: string, focusCancel = false) {
    if (blocker) return
    previewController.current?.abort()
    previewRead.current?.end()
    const epoch = ++previewEpoch.current
    const controller = new AbortController()
    previewController.current = controller
    if (focusCancel) pendingFocus.current = 'preview-cancel'
    setPreview(emptyPreview({ status: 'loading', path }))
    const read = beginReferenceRead?.({ sessionId, kind: 'file', path, diffScope: null }) ?? null
    previewRead.current = read
    async function settlePreview() {
      const result = await readFile(path, controller.signal)
      if (epoch !== previewEpoch.current) return
      if (result.kind === 'cancelled') {
        setPreview(emptyPreview({ status: 'cancelled', path }))
        return
      }
      if (result.kind === 'error') {
        setPreview(
          emptyPreview({
            status: 'error',
            path,
            errorCode: result.code,
            retryable: shouldRetryPreview(result.code),
          }),
        )
        if (REFERENCE_BREAKING_CODES.has(result.code)) {
          reportReferenceObservation(path, { reason: result.code }, read?.token)
        }
        if (result.code === 'unauthenticated') onSessionExpired()
        return
      }
      const envelope = result.envelope
      if (envelope.content_kind === 'text' && typeof envelope.content === 'string') {
        const digest = envelope.digest
        if (envelope.complete && !envelope.truncated && typeof digest === 'string') {
          reportReferenceObservation(envelope.path, { digest }, read?.token)
        } else {
          reportReferenceObservation(
            envelope.path,
            { reason: envelope.truncated ? 'truncated' : 'incomplete' },
            read?.token,
          )
        }
        setPreview(
          emptyPreview({
            status: 'ready',
            path: envelope.path,
            contentKind: 'text',
            content: envelope.content,
            complete: envelope.complete,
            truncated: envelope.truncated,
            truncationReason: envelope.truncation_reason,
            errorCode: envelope.error,
            sizeBytes: envelope.size_bytes,
            digest,
            binding: envelope.binding,
            requestId: envelope.request_id,
          }),
        )
      } else if (
        envelope.content_kind === 'binary' ||
        envelope.content_kind === 'invalid_utf8'
      ) {
        reportReferenceObservation(envelope.path, { reason: envelope.content_kind }, read?.token)
        setPreview(
          emptyPreview({
            status: 'ready',
            path: envelope.path,
            contentKind: envelope.content_kind,
            complete: envelope.complete,
            truncated: envelope.truncated,
            truncationReason: envelope.truncation_reason,
            sizeBytes: envelope.size_bytes,
            binding: envelope.binding,
            requestId: envelope.request_id,
          }),
        )
      } else {
        setPreview(
          emptyPreview({
            status: 'error',
            path,
            errorCode: 'protocol_error',
            requestId: envelope.request_id,
          }),
        )
      }
    }
    void (async () => {
      try {
        await settlePreview()
      } finally {
        // A read that ended without reporting a verdict (cancelled, transient
        // failure, protocol error, superseded) leaves the composer's registry
        // now instead of at the panel's next read. `end` is identity-checked,
        // so a read whose verdict was delivered, or one a newer read of the
        // same target already replaced, is untouched.
        read?.end()
      }
    })()
  }

  // A verdict derived from the loaded tree (an unreadable node) reports no
  // read token: nothing was read for the path, so the composer keeps any
  // refusal it holds for the target. The unusable verdict itself still holds.
  function showNodePreviewError(path: string, code: string) {
    previewController.current?.abort()
    previewRead.current?.end()
    previewEpoch.current += 1
    setPreview(emptyPreview({ status: 'error', path, errorCode: code }))
    if (REFERENCE_BREAKING_CODES.has(code)) reportReferenceObservation(path, { reason: code })
  }

  function activateRow(row: TreeRow) {
    const { node } = row
    if (node.kind === 'invalid_utf8' || !node.path) return
    if (node.kind === 'file' || node.truncated || !node.readable) {
      if (!canLeave()) return
      setEditing(null)
    }
    if (node.kind === 'directory') {
      if (node.truncated) {
        setSelectedPath(null)
        showNodePreviewError(node.path, 'tree_truncated')
        return
      }
      if (!node.readable) {
        setSelectedPath(null)
        showNodePreviewError(node.path, node.error ?? 'unreadable')
        return
      }
      if (!row.hasChildren) return
      const path = node.path
      setExpanded((current) => {
        const next = new Set(current)
        if (next.has(path)) next.delete(path)
        else next.add(path)
        return next
      })
      return
    }
    setSelectedPath(node.path)
    if (!node.readable) {
      showNodePreviewError(node.path, node.error ?? 'unreadable')
      return
    }
    startPreview(node.path)
  }

  function toggleDirectory(path: string) {
    setExpanded((current) => {
      const next = new Set(current)
      if (next.has(path)) next.delete(path)
      else next.add(path)
      return next
    })
  }

  function handleTreeKeyDown(event: KeyboardEvent<HTMLUListElement>) {
    const target = event.target
    if (!(target instanceof HTMLButtonElement) || target.getAttribute('role') !== 'treeitem') {
      return
    }
    const container = treeRef.current
    if (!container) return
    const items = Array.from(
      container.querySelectorAll<HTMLButtonElement>('button[role="treeitem"]'),
    )
    const index = items.indexOf(target)
    if (index < 0) return
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      items[Math.min(index + 1, items.length - 1)]?.focus()
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      items[Math.max(index - 1, 0)]?.focus()
    } else if (event.key === 'Home') {
      event.preventDefault()
      items[0]?.focus()
    } else if (event.key === 'End') {
      event.preventDefault()
      items[items.length - 1]?.focus()
    } else if (event.key === 'ArrowRight') {
      const disabled = target.getAttribute('aria-disabled') === 'true'
      if (target.getAttribute('aria-expanded') === 'false' && target.dataset.path && !disabled) {
        event.preventDefault()
        toggleDirectory(target.dataset.path)
        return
      }
      const next = items[index + 1]
      if (
        next &&
        Number(next.getAttribute('aria-level')) > Number(target.getAttribute('aria-level'))
      ) {
        event.preventDefault()
        next.focus()
      }
    } else if (event.key === 'ArrowLeft') {
      if (target.getAttribute('aria-expanded') === 'true' && target.dataset.path) {
        event.preventDefault()
        toggleDirectory(target.dataset.path)
        return
      }
      const parentPath = target.dataset.parent
      if (parentPath) {
        const parent = items.find((item) => item.dataset.path === parentPath)
        if (parent) {
          event.preventDefault()
          parent.focus()
        }
      }
    }
  }

  function cancelTree() {
    treeController.current?.abort()
    treeEpoch.current += 1
    pendingFocus.current = 'tree-status'
    setTree(emptyTree({ status: 'cancelled' }))
  }

  function retryTree() {
    pendingFocus.current = 'tree-cancel'
    setTreeReload((value) => value + 1)
  }

  function cancelPreview() {
    previewController.current?.abort()
    previewRead.current?.end()
    previewEpoch.current += 1
    pendingFocus.current = 'preview-status'
    setPreview(emptyPreview({ status: 'cancelled', path: preview.path }))
  }

  function retryPreview() {
    if (!selectedPath) return
    const node = tree.nodes.find((item) => item.path === selectedPath)
    if (node && !node.readable) {
      setPreview(
        emptyPreview({
          status: 'error',
          path: selectedPath,
          errorCode: node.error ?? 'unreadable',
        }),
      )
      return
    }
    startPreview(selectedPath, true)
  }

  const treeTruncated = tree.status === 'ready' && tree.truncated
  const treeHasUnreadable =
    tree.status === 'ready' && tree.nodes.some((node) => !node.readable)
  const previewPathLabel = preview.path
  // A reference is offered only for a complete, non-truncated text result
  // whose digest came from a binding still matching the live generation.
  // Empty files qualify (their digest is the empty-byte SHA-256). Memoized on
  // the preview so the composer hears about the candidate only when it
  // changes; it protects that identity's refusal from eviction, because the
  // user can add it to the draft with one click and no read in between.
  const referenceCandidate = useMemo<ChatReference | null>(
    () =>
      preview.status === 'ready' &&
      preview.contentKind === 'text' &&
      preview.complete &&
      !preview.truncated &&
      typeof preview.digest === 'string' &&
      REFERENCE_SHA256.test(preview.digest) &&
      preview.binding !== null &&
      preview.binding.connection_generation === generation
        ? {
            kind: 'file',
            path: preview.path,
            digest: preview.digest,
            binding: preview.binding,
            diff_scope: null,
            baseline: null,
          }
        : null,
    [preview, generation],
  )
  useEffect(() => {
    onReferenceCandidateChange?.(referenceCandidate)
    return () => onReferenceCandidateChange?.(null)
  }, [onReferenceCandidateChange, referenceCandidate])
  const validText = useMemo(() =>
    preview.content !== null && validFileText(preview.content, preview.sizeBytes), [preview])
  const binding = referenceCandidate?.binding
  const editable = !childTarget && !blocker && rootSession && binding && validText &&
    !preview.truncationReason && !preview.errorCode && directory && binding.root === directory &&
    binding.account.trim() && binding.session_id === sessionId && binding.environment_id === environmentId &&
    binding.instance_id === rootSession.instance_id && binding.system_account === rootSession.system_account
  const candidateStatus =
    referenceCandidate && referenceStatus ? referenceStatus(referenceCandidate) : null

  if (childTarget && preview.status === 'error') {
    return (
      <div>
        <p role="alert">{errorMessage(preview.errorCode ?? 'query_failed')}</p>
        <Button onClick={retryTree}>重新读取子工作区</Button>
      </div>
    )
  }

  return (
    <aside id="session-files-panel" className={styles.panel} aria-label="文件面板">
      <header className={styles.header}>
        <div className={styles.titleRow}>
          <FolderOpen aria-hidden />
          <strong>文件</strong>
        </div>
        <span className={styles.generation}>
          连接代次：{generationValid ? connectionGeneration : '未知'}
        </span>
      </header>
      {directory && (
        <p className={styles.rootPath} title={directory}>
          <Folder aria-hidden />
          <code>{directory}</code>
        </p>
      )}
      {generationNotice && (
        <p role="status" className={styles.notice}>
          {generationNotice}
        </p>
      )}
      <div className={styles.body}>
        <section className={styles.treeSection} aria-label="文件树">
          {tree.status === 'loading' && (
            <div className={styles.stateBox}>
              <p role="status" aria-live="polite">
                正在加载文件树…
              </p>
              <Button
                ref={treeCancelRef}
                variant="quiet"
                aria-label="取消加载文件树"
                onClick={cancelTree}
              >
                取消
              </Button>
            </div>
          )}
          {tree.status === 'cancelled' && (
            <div ref={treeStatusRef} tabIndex={-1} className={styles.stateBox}>
              <p role="status">已取消加载文件树，未显示文件内容。</p>
              <Button onClick={retryTree}>重新加载文件树</Button>
            </div>
          )}
          {tree.status === 'error' && (
            <div ref={treeStatusRef} tabIndex={-1} className={styles.stateBox}>
              <p role="alert" className={styles.errorText}>
                {errorMessage(tree.errorCode ?? 'query_failed')}
              </p>
              {blocker === null && (
                <Button onClick={retryTree}>重试加载文件树</Button>
              )}
            </div>
          )}
          {tree.status === 'ready' && tree.nodes.length === 0 && (
            <Empty title="工作区为空">
              <span>当前会话工作目录中没有可显示的文件。</span>
            </Empty>
          )}
          {tree.status === 'ready' && tree.nodes.length > 0 && (
            <>
              {treeTruncated && (
                <p role="status" className={styles.truncationNote}>
                  <Badge tone="warning">已截断</Badge>
                  {truncationMessage(tree.truncationReason, 'tree')}
                </p>
              )}
              {!treeTruncated && treeHasUnreadable && (
                <p role="status" className={styles.truncationNote}>
                  部分条目不可读，未显示其内容。
                </p>
              )}
              <ul
                ref={treeRef}
                className={styles.tree}
                role="tree"
                aria-label="工作区文件树"
                onKeyDown={handleTreeKeyDown}
              >
                {treeRows.map((row) => {
                  const { node } = row
                  const isDirectory = node.kind === 'directory'
                  const isInvalid = node.kind === 'invalid_utf8'
                  const isSelected = node.kind === 'file' && node.path === selectedPath
                  const isExpandable = isDirectory && row.hasChildren && !node.truncated
                  const isExpanded =
                    isExpandable && node.path ? expanded.has(node.path) : false
                  const disabled =
                    isInvalid || (isDirectory && (!node.readable || node.truncated))
                  const label = isInvalid
                    ? '非 UTF-8 文件名'
                    : node.name ?? node.path ?? '未命名条目'
                  const reason = nodeReason(node)
                  return (
                    <li key={row.key} role="none">
                      <button
                        type="button"
                        role="treeitem"
                        className={styles.treeItem}
                        style={{
                          paddingInlineStart: `calc(${row.level - 1} * var(--space-3) + var(--space-2))`,
                        }}
                        aria-level={row.level}
                        aria-expanded={isExpandable ? isExpanded : undefined}
                        aria-selected={node.kind === 'file' ? isSelected : undefined}
                        aria-disabled={disabled ? true : undefined}
                        tabIndex={row.key === effectiveActiveKey ? 0 : -1}
                        title={reason ?? undefined}
                        data-key={row.key}
                        data-path={node.path ?? undefined}
                        data-parent={node.parent_path}
                        onFocus={() => setActiveKey(row.key)}
                        onClick={() => activateRow(row)}
                      >
                        {isExpandable ? (
                          isExpanded ? (
                            <ChevronDown aria-hidden />
                          ) : (
                            <ChevronRight aria-hidden />
                          )
                        ) : null}
                        {isDirectory ? <Folder aria-hidden /> : <FileText aria-hidden />}
                        <span className={styles.itemName}>{label}</span>
                        {!node.readable && !isInvalid && (
                          <Badge tone="warning">不可读</Badge>
                        )}
                        {isInvalid && (
                          <span aria-hidden="true">
                            <Badge tone="warning">非 UTF-8</Badge>
                          </span>
                        )}
                        {isDirectory && node.truncated && (
                          <Badge tone="warning">已截断</Badge>
                        )}
                        {isDirectory && !row.hasChildren && !node.truncated && node.readable && (
                          <span aria-hidden="true">
                            <Badge tone="neutral">空目录</Badge>
                          </span>
                        )}
                        {isSelected && <Check aria-hidden className={styles.selectedMark} />}
                      </button>
                    </li>
                  )
                })}
              </ul>
            </>
          )}
        </section>
        <section className={styles.previewSection} aria-label="文本预览">
          {preview.status === 'idle' && (
            <p className={styles.hint}>从文件树选择一个文本文件查看内容。</p>
          )}
          {preview.status === 'loading' && (
            <div className={styles.stateBox}>
              <p role="status" aria-live="polite">
                正在读取 {preview.path}…
              </p>
              <Button
                ref={previewCancelRef}
                variant="quiet"
                aria-label="取消加载文件"
                onClick={cancelPreview}
              >
                取消
              </Button>
            </div>
          )}
          {preview.status === 'cancelled' && (
            <div ref={previewStatusRef} tabIndex={-1} className={styles.stateBox}>
              <p role="status">
                {previewPathLabel
                  ? `已取消读取 ${previewPathLabel}，未显示文件内容。`
                  : '已取消读取，未显示文件内容。'}
              </p>
              {selectedPath && <Button onClick={retryPreview}>重新读取文件</Button>}
            </div>
          )}
          {preview.status === 'error' && (
            <div ref={previewStatusRef} tabIndex={-1} className={styles.stateBox}>
              {previewPathLabel && (
                <p className={styles.previewPath}>
                  <FileText aria-hidden />
                  <code>{previewPathLabel}</code>
                </p>
              )}
              <p role="alert" className={styles.errorText}>
                {errorMessage(preview.errorCode ?? 'query_failed')}
              </p>
              {preview.retryable && selectedPath && (
                <Button onClick={retryPreview}>重新读取文件</Button>
              )}
            </div>
          )}
          {editing === preview && editable && preview.content !== null ? (
            <FileDraft
              guard={guard}
              path={preview.path}
              original={preview.content}
              reread={reread}
              cancel={() => setEditing(null)}
            />
          ) : preview.status === 'ready' && (
            <>
              <div className={styles.previewHeader}>
                <p className={styles.previewPath}>
                  <FileText aria-hidden />
                  <code>{preview.path}</code>
                </p>
                {preview.contentKind === 'text' && (
                  <span className={styles.meta}>
                    {preview.complete && !preview.truncated ? '完整文本' : '部分内容'}
                    {preview.sizeBytes !== null
                      ? ` · ${formatBytes(preview.sizeBytes)}`
                      : ''}
                  </span>
                )}
                {editable && (
                  <Button onClick={() => setEditing(preview)}>编辑临时副本</Button>
                )}
                {referenceCandidate && onAddReference && (
                  <Button
                    variant="secondary"
                    disabled={candidateStatus === 'added'}
                    onClick={() => onAddReference(referenceCandidate)}
                  >
                    {candidateStatus === 'added'
                      ? '已加入草稿'
                      : candidateStatus === 'changed'
                        ? '更新草稿引用'
                        : '加入草稿引用'}
                  </Button>
                )}
              </div>
              {referenceCandidate && (onCopy || renderExcerpt) && preview.content && (
                <ExcerptRange source={preview} reference={referenceCandidate} render={renderExcerpt} onCopy={onCopy} />
              )}
              {preview.contentKind === 'text' && preview.truncated && (
                <p role="status" className={styles.truncationNote}>
                  <Badge tone="warning">已截断</Badge>
                  {truncationMessage(preview.truncationReason, 'file')}
                </p>
              )}
              {preview.contentKind === 'text' &&
                (preview.content !== null ? (
                  preview.content.length === 0 ? (
                    <p role="status" className={styles.hint}>
                      文件内容为空。
                    </p>
                  ) : (
                    <PreviewContent
                      label={`文件内容：${preview.path}`}
                      numberedText={referenceCandidate && (onCopy || renderExcerpt) ? preview.content : undefined}
                    >
                      <CodeBlock>{preview.content}</CodeBlock>
                    </PreviewContent>
                  )
                ) : (
                  <p role="alert" className={styles.errorText}>
                    {errorMessage('protocol_error')}
                  </p>
                ))}
              {preview.contentKind === 'binary' && (
                <div className={styles.stateBox}>
                  <p role="status">这是二进制文件，无法以文本预览。</p>
                  <p className={styles.hint}>未显示文件内容。</p>
                </div>
              )}
              {preview.contentKind === 'invalid_utf8' && (
                <div className={styles.stateBox}>
                  <p role="status">文件内容不是有效的 UTF-8 文本，无法预览。</p>
                  <p className={styles.hint}>未显示文件内容。</p>
                </div>
              )}
            </>
          )}
        </section>
      </div>
    </aside>
  )
}
