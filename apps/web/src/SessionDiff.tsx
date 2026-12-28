import { Badge, Button, Empty } from '@clowder/ui'
import { FileDiff, GitBranch, GitCompare, RefreshCw } from 'lucide-react'
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  REFERENCE_SHA256,
  type ChatReference,
  type ReferenceObservation,
  type ReferenceRead,
  type ReferenceTargetEntry,
} from './Chat'
import { ExcerptRange, PreviewContent, type CopyExcerpt, type RenderExcerpt } from './Excerpt'
import styles from './SessionDiff.module.css'

type DiffScope = 'unstaged' | 'staged'
type GitChangeKind =
  | 'unmodified'
  | 'modified'
  | 'added'
  | 'deleted'
  | 'renamed'
  | 'copied'
  | 'type_changed'
  | 'unmerged'
  | 'untracked'
type GitContentKind = 'git_status' | 'diff' | 'binary' | 'invalid_utf8'

interface GitBinding {
  account: string
  session_id: string
  environment_id: string
  instance_id: string
  system_account: string
  connection_generation: number
  root: string
}

interface GitRepoInfo {
  is_worktree: boolean
  branch: string | null
  head_oid: string | null
  unborn: boolean
  clean: boolean
}

interface GitStatusEntry {
  path: string | null
  orig_path: string | null
  staged: GitChangeKind
  unstaged: GitChangeKind
  untracked: boolean
  renamed: boolean
  binary: boolean
  submodule: boolean
  invalid_utf8: boolean
}

interface GitEnvelope {
  request_id: string
  action: 'git_status' | 'git_diff'
  ok: boolean
  binding: GitBinding | null
  path: string
  complete: boolean
  truncated: boolean
  truncation_reason: string | null
  content_kind: GitContentKind | null
  repo: GitRepoInfo | null
  diff_scope: DiffScope | null
  baseline: string | null
  status_entries: GitStatusEntry[]
  content: string | null
  size_bytes: number | null
  digest: string | null
  binary: boolean
  submodule: boolean
  renamed: boolean
  error: string | null
}

type RequestStatus = 'idle' | 'loading' | 'ready' | 'cancelled' | 'error'

interface StatusState {
  status: RequestStatus
  repo: GitRepoInfo | null
  entries: GitStatusEntry[]
  truncated: boolean
  truncationReason: string | null
  errorCode: string | null
}

interface DiffState {
  status: RequestStatus
  scope: DiffScope
  path: string
  contentKind: 'diff' | 'binary' | 'invalid_utf8' | null
  content: string | null
  complete: boolean
  truncated: boolean
  truncationReason: string | null
  sizeBytes: number | null
  /** Digest of the complete text diff; null for binary / invalid UTF-8 / errors. */
  digest: string | null
  baseline: string | null
  repo: GitRepoInfo | null
  /** Session binding echoed by the envelope that produced `digest`. */
  binding: GitBinding | null
  binary: boolean
  submodule: boolean
  renamed: boolean
  errorCode: string | null
}

interface ExpectedEnvelope {
  childTarget?: SessionDiffProps['childTarget']
  action: 'git_status' | 'git_diff'
  sessionId: string
  environmentId: string
  root: string
  generation: number
  path: string
  scope: DiffScope | null
}

type FetchResult =
  | { kind: 'ok'; envelope: GitEnvelope }
  | { kind: 'error'; code: string }
  | { kind: 'cancelled' }

type PendingFocus = 'status-status' | 'status-cancel' | 'diff-status' | 'diff-cancel'

export interface SessionDiffProps {
  sessionId: string
  environmentId: string
  directory: string
  environmentStatus: 'online' | 'offline' | 'revoked' | null
  connectionGeneration: number | null
  connection: 'connecting' | 'connected' | 'reconnecting'
  onSessionExpired: () => void
  childTarget?: Pick<ChatReference['binding'], 'instance_id' | 'system_account'>
  onCopy?: CopyExcerpt
  renderExcerpt?: RenderExcerpt
  /** Adds a complete non-empty text diff as a draft reference; omitted hides the control. */
  onAddReference?: (reference: ChatReference) => void
  /** How the active draft relates to a candidate (`absent` / `added` / `changed`). */
  referenceStatus?: (candidate: ChatReference) => 'absent' | 'added' | 'changed'
  /** Reports the latest definitive verdict for a reference target. */
  onReferenceObserved?: (observation: ReferenceObservation, readToken?: number) => void
  /**
   * Called when a diff read starts, with the target it reads; returns the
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
 * Verdicts that make a previously referenced diff unusable as sent and are
 * reported to the composer fail-closed. Besides content verdicts (truncated,
 * invalid UTF-8, response too large, unreadable, not a Git repository,
 * forbidden or out-of-root Git metadata / config, forbidden or invalid paths)
 * this deliberately includes binding and environment verdicts (session /
 * generation / account mismatch, protocol mismatch, offline, revoked,
 * unavailable): a reference that cannot be re-verified against the current
 * binding is not safe to send either. Only transient failures (network,
 * timeout, concurrency, `git_unavailable`, `git_failed`) and cancellations say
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
  'response_too_large',
  'git_path_forbidden',
  'invalid_path',
  'invalid_request',
  'invalid_directory',
  'not_a_git_repository',
  'invalid_git_metadata',
  'git_config_forbidden',
  'git_metadata_outside_root',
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

const CHANGE_KINDS: GitChangeKind[] = [
  'unmodified',
  'modified',
  'added',
  'deleted',
  'renamed',
  'copied',
  'type_changed',
  'unmerged',
  'untracked',
]

const SCOPE_LABEL: Record<DiffScope, string> = {
  unstaged: '未暂存',
  staged: '已暂存',
}

const CHANGE_LABEL: Record<GitChangeKind, string> = {
  unmodified: '未修改',
  modified: '修改',
  added: '新增',
  deleted: '删除',
  renamed: '重命名',
  copied: '复制',
  type_changed: '类型变更',
  unmerged: '未合并',
  untracked: '未跟踪',
}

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

function baselineFor(scope: DiffScope): string {
  return scope === 'staged' ? 'head_to_index' : 'index_to_worktree'
}

function parseBinding(value: unknown): GitBinding | null | undefined {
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

function parseRepoInfo(value: unknown): GitRepoInfo | null | undefined {
  if (value === null || value === undefined) return null
  if (!isRecord(value)) return undefined
  if (
    typeof value.is_worktree !== 'boolean' ||
    typeof value.unborn !== 'boolean' ||
    typeof value.clean !== 'boolean'
  ) {
    return undefined
  }
  const rawBranch = value.branch
  if (
    rawBranch !== null &&
    rawBranch !== undefined &&
    typeof rawBranch !== 'string'
  ) {
    return undefined
  }
  const rawHead = value.head_oid
  if (rawHead !== null && rawHead !== undefined && typeof rawHead !== 'string') {
    return undefined
  }
  return {
    is_worktree: value.is_worktree,
    branch: typeof rawBranch === 'string' ? rawBranch : null,
    head_oid: typeof rawHead === 'string' ? rawHead : null,
    unborn: value.unborn,
    clean: value.clean,
  }
}

function parseStatusEntry(value: unknown): GitStatusEntry | null {
  if (!isRecord(value)) return null
  if (value.path !== null && typeof value.path !== 'string') return null
  const rawOrig = value.orig_path
  if (rawOrig !== null && rawOrig !== undefined && typeof rawOrig !== 'string') {
    return null
  }
  if (
    typeof value.staged !== 'string' ||
    !CHANGE_KINDS.includes(value.staged as GitChangeKind) ||
    typeof value.unstaged !== 'string' ||
    !CHANGE_KINDS.includes(value.unstaged as GitChangeKind)
  ) {
    return null
  }
  const boolFields = [
    'untracked',
    'renamed',
    'binary',
    'submodule',
    'invalid_utf8',
  ] as const
  for (const field of boolFields) {
    if (typeof value[field] !== 'boolean') return null
  }
  return {
    path: value.path,
    orig_path: typeof rawOrig === 'string' ? rawOrig : null,
    staged: value.staged as GitChangeKind,
    unstaged: value.unstaged as GitChangeKind,
    untracked: value.untracked as boolean,
    renamed: value.renamed as boolean,
    binary: value.binary as boolean,
    submodule: value.submodule as boolean,
    invalid_utf8: value.invalid_utf8 as boolean,
  }
}

function parseGitEnvelope(value: unknown): GitEnvelope | null {
  if (!isRecord(value)) return null
  if (typeof value.request_id !== 'string' || value.request_id.length === 0) return null
  if (value.action !== 'git_status' && value.action !== 'git_diff') return null
  if (typeof value.ok !== 'boolean') return null
  if (typeof value.path !== 'string') return null
  if (typeof value.complete !== 'boolean' || typeof value.truncated !== 'boolean') return null
  const rawReason = value.truncation_reason
  if (
    rawReason !== null &&
    rawReason !== undefined &&
    (typeof rawReason !== 'string' || !['max_entries', 'max_bytes'].includes(rawReason))
  ) {
    return null
  }
  const rawKind = value.content_kind
  if (
    rawKind !== null &&
    rawKind !== undefined &&
    (typeof rawKind !== 'string' ||
      !['git_status', 'diff', 'binary', 'invalid_utf8'].includes(rawKind))
  ) {
    return null
  }
  const repo = parseRepoInfo(value.repo)
  if (repo === undefined) return null
  const rawScope = value.diff_scope
  if (
    rawScope !== null &&
    rawScope !== undefined &&
    rawScope !== 'staged' &&
    rawScope !== 'unstaged'
  ) {
    return null
  }
  const rawBaseline = value.baseline
  if (
    rawBaseline !== null &&
    rawBaseline !== undefined &&
    typeof rawBaseline !== 'string'
  ) {
    return null
  }
  if (!Array.isArray(value.status_entries)) return null
  const entries: GitStatusEntry[] = []
  for (const item of value.status_entries) {
    const entry = parseStatusEntry(item)
    if (!entry) return null
    entries.push(entry)
  }
  const rawContent = value.content
  if (rawContent !== null && rawContent !== undefined && typeof rawContent !== 'string') {
    return null
  }
  const rawSize = value.size_bytes
  if (
    rawSize !== null &&
    rawSize !== undefined &&
    (typeof rawSize !== 'number' || !Number.isSafeInteger(rawSize) || rawSize < 0)
  ) {
    return null
  }
  const rawDigest = value.digest
  if (rawDigest !== null && rawDigest !== undefined && typeof rawDigest !== 'string') {
    return null
  }
  const rawError = value.error
  if (rawError !== null && rawError !== undefined && typeof rawError !== 'string') return null
  for (const field of ['binary', 'submodule', 'renamed'] as const) {
    if (value[field] !== undefined && typeof value[field] !== 'boolean') return null
  }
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
    content_kind: (rawKind ?? null) as GitEnvelope['content_kind'],
    repo,
    diff_scope: (rawScope ?? null) as GitEnvelope['diff_scope'],
    baseline: typeof rawBaseline === 'string' ? rawBaseline : null,
    status_entries: entries,
    content: typeof rawContent === 'string' ? rawContent : null,
    size_bytes: typeof rawSize === 'number' ? rawSize : null,
    digest: typeof rawDigest === 'string' ? rawDigest : null,
    binary: value.binary === true,
    submodule: value.submodule === true,
    renamed: value.renamed === true,
    error: typeof rawError === 'string' ? rawError : null,
  }
}

function bindingMatches(binding: GitBinding | null, expected: ExpectedEnvelope): boolean {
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

async function fetchGitEnvelope(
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
  const envelope = parseGitEnvelope(data)
  if (!envelope) return { kind: 'error', code: rawError ?? 'protocol_error' }
  if (!envelope.ok) return { kind: 'error', code: envelope.error ?? rawError ?? 'query_failed' }
  if (envelope.action !== expected.action) return { kind: 'error', code: 'binding_mismatch' }
  if (envelope.path !== expected.path) return { kind: 'error', code: 'binding_mismatch' }
  if (!bindingMatches(envelope.binding, expected)) {
    return { kind: 'error', code: 'binding_mismatch' }
  }
  if (!envelope.repo) return { kind: 'error', code: 'protocol_error' }
  if (expected.action === 'git_status') {
    if (envelope.diff_scope !== null) return { kind: 'error', code: 'binding_mismatch' }
    if (envelope.content_kind !== 'git_status') return { kind: 'error', code: 'protocol_error' }
  } else {
    if (envelope.diff_scope !== expected.scope) return { kind: 'error', code: 'binding_mismatch' }
    if (envelope.baseline !== baselineFor(expected.scope ?? 'unstaged')) {
      return { kind: 'error', code: 'binding_mismatch' }
    }
    if (
      envelope.content_kind !== 'diff' &&
      envelope.content_kind !== 'binary' &&
      envelope.content_kind !== 'invalid_utf8'
    ) {
      return { kind: 'error', code: 'protocol_error' }
    }
    if (envelope.content_kind === 'diff' && typeof envelope.content !== 'string') {
      return { kind: 'error', code: 'protocol_error' }
    }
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
      return '没有查看 Git 差异的权限。'
    case 'permission_denied':
      return '没有权限读取该 Git 信息，未显示差异内容。'
    case 'git_config_forbidden':
      return '仓库配置包含受限制的选项，已拒绝读取 Git 差异。'
    case 'git_metadata_outside_root':
      return 'Git 元数据位于允许范围之外，已拒绝读取。'
    case 'not_found':
      return '会话不存在或不属于当前账号。'
    case 'instance_not_found':
      return '会话绑定的实例不存在或已变化，无法读取 Git 差异。'
    case 'account_mismatch':
    case 'execution_account_mismatch':
    case 'execution_account_unavailable':
      return '执行账号核对未通过，已拒绝读取 Git 差异。'
    case 'environment_mismatch':
      return '运行环境与当前会话绑定不一致，已拒绝读取 Git 差异。'
    case 'invalid_query':
    case 'invalid_path':
      return '请求路径或参数无效，无法读取 Git 差异。'
    case 'invalid_request':
      return 'Git 请求无效，无法读取差异。'
    case 'git_path_forbidden':
      return '.git 路径受保护，不能通过该面板读取。'
    case 'environment_offline':
      return '运行环境已离线，暂时无法查看 Git 差异。'
    case 'environment_revoked':
      return '运行环境已撤销，无法查看 Git 差异。'
    case 'environment_unavailable':
      return '运行环境当前不可用，暂时无法查看 Git 差异。'
    case 'connection_connecting':
      return '实时连接正在建立，暂时无法查看 Git 差异；连接完成后将自动重新加载。'
    case 'connection_lost':
      return '实时连接已断开，暂时无法查看 Git 差异；恢复后将自动重新加载。'
    case 'generation_mismatch':
    case 'target_generation_mismatch':
      return '运行环境连接代次已变化或缺失，已清除旧 Git 结果；请等待环境重新连接后重试。'
    case 'binding_mismatch':
      return 'Git 响应与当前会话或连接代次不一致，已停止使用该结果。'
    case 'unreadable':
      return 'Git 结果无法读取，未显示差异内容。'
    case 'symlink_not_allowed':
      return '该路径是符号链接，已拒绝读取。'
    case 'non_regular_file':
      return '该路径不是常规文件，无法读取差异。'
    case 'not_a_git_repository':
      return '当前会话工作区不是 Git 仓库，无法查看差异。'
    case 'invalid_git_metadata':
      return 'Git 元数据损坏或格式无效，无法读取差异。'
    case 'git_unavailable':
      return '当前运行环境无法使用 Git，暂时无法查看差异。'
    case 'git_failed':
      return 'Git 命令执行失败，未显示差异内容。'
    case 'response_too_large':
      return 'Git 响应超过大小上限，未显示差异内容。'
    case 'concurrency_limit_exceeded':
      return '同时读取的 Git 请求过多，请稍后重试。'
    case 'timeout':
      return '读取 Git 差异超时，请稍后重试。'
    case 'unsupported_platform':
      return '当前运行环境平台暂不支持 Git 只读查询。'
    case 'target_unavailable':
    case 'target_mismatch':
      return '运行环境当前不可用或目标不一致，无法读取 Git 差异。'
    case 'session_binding_mismatch':
      return '会话工作区绑定不一致，已拒绝读取 Git 差异。'
    case 'invalid_directory':
      return '工作目录无效或不在允许范围内。'
    case 'internal_error':
      return '服务暂时不可用，无法读取 Git 差异，请稍后重试。'
    case 'network_error':
      return '无法连接服务器，请检查网络后重试。'
    case 'protocol_error':
      return 'Git 响应格式无效，已停止使用该结果。'
    default:
      return '读取 Git 差异失败，请稍后重试。'
  }
}

function statusTruncationMessage(reason: string | null): string {
  if (reason === 'max_entries') return 'Git 状态超过 1000 条上限，仅显示前 1000 条改动。'
  return 'Git 状态已截断，仅显示部分条目。'
}

function diffTruncationMessage(reason: string | null): string {
  if (reason === 'max_bytes') {
    return '差异超过 512 KiB 输出上限，仅显示前 512 KiB 内容，摘要不可用。'
  }
  return '差异内容已截断，仅显示部分内容，摘要不可用。'
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} 字节`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`
}

function emptyStatus(overrides: Partial<StatusState> & Pick<StatusState, 'status'>): StatusState {
  const { status, ...rest } = overrides
  return {
    repo: null,
    entries: [],
    truncated: false,
    truncationReason: null,
    errorCode: null,
    ...rest,
    status,
  }
}

function emptyDiff(
  overrides: Partial<DiffState> & Pick<DiffState, 'status'>,
): DiffState {
  const { status, ...rest } = overrides
  return {
    scope: 'unstaged',
    path: '',
    contentKind: null,
    content: null,
    complete: false,
    truncated: false,
    truncationReason: null,
    sizeBytes: null,
    digest: null,
    baseline: null,
    repo: null,
    binding: null,
    binary: false,
    submodule: false,
    renamed: false,
    errorCode: null,
    ...rest,
    status,
  }
}

function renderDiffLines(content: string) {
  return content.split('\n').map((line, index, lines) => {
    const isAdd = line.startsWith('+') && !line.startsWith('+++')
    const isDel = line.startsWith('-') && !line.startsWith('---')
    const isHunk = line.startsWith('@@')
    const className = isAdd
      ? styles.lineAdd
      : isDel
        ? styles.lineDel
        : isHunk
          ? styles.lineHunk
          : undefined
    return (
      <span key={index} className={className}>
        {line}
        {index < lines.length - 1 ? '\n' : ''}
      </span>
    )
  })
}

export function SessionDiff({
  sessionId,
  environmentId,
  directory,
  environmentStatus,
  connectionGeneration,
  connection,
  onSessionExpired,
  childTarget,
  onCopy,
  renderExcerpt,
  onAddReference,
  referenceStatus,
  onReferenceObserved,
  beginReferenceRead,
  onReferenceCandidateChange,
}: SessionDiffProps) {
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

  const [activeScope, setActiveScope] = useState<DiffScope>('unstaged')
  const [selection, setSelection] = useState({
    sessionId,
    environmentId,
    path: '',
  })
  const selectedPath =
    selection.sessionId === sessionId && selection.environmentId === environmentId
      ? selection.path
      : ''
  const [status, setStatus] = useState<StatusState>(() => emptyStatus({ status: 'idle' }))
  const [diff, setDiff] = useState<DiffState>(() => emptyDiff({ status: 'idle' }))
  const [reloadToken, setReloadToken] = useState(0)
  const [diffReload, setDiffReload] = useState(0)
  const [generationNotice, setGenerationNotice] = useState('')

  const statusEpoch = useRef(0)
  const diffEpoch = useRef(0)
  const statusController = useRef<AbortController | null>(null)
  const diffController = useRef<AbortController | null>(null)
  // The composer's handle of the diff read in flight (null without
  // `beginReferenceRead`); ended when the read is superseded, cancelled or
  // the panel goes away. A read whose verdict was reported ends by itself.
  const diffRead = useRef<ReferenceRead | null>(null)
  const statusStatusRef = useRef<HTMLDivElement>(null)
  const statusCancelRef = useRef<HTMLButtonElement>(null)
  const diffStatusRef = useRef<HTMLDivElement>(null)
  const diffCancelRef = useRef<HTMLButtonElement>(null)
  const pendingFocus = useRef<PendingFocus | null>(null)
  const authNotified = useRef(false)
  const previousContext = useRef({
    sessionId,
    environmentId,
    generation: generationValid ? connectionGeneration : null,
  })

  useEffect(() => {
    setSelection((current) =>
      current.sessionId === sessionId && current.environmentId === environmentId
        ? current
        : { sessionId, environmentId, path: '' },
    )
  }, [sessionId, environmentId])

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
          ? `运行环境连接代次已变化（${previous.generation} → ${current.generation}），已清除旧 Git 结果并按新代次重新加载。`
          : '运行环境连接代次已变化，已清除旧 Git 结果。',
      )
    } else {
      setGenerationNotice('')
    }
  }, [sessionId, environmentId, generationValid, connectionGeneration])

  useEffect(() => {
    const target = pendingFocus.current
    if (!target) return
    if (target === 'status-status' && status.status === 'cancelled') {
      pendingFocus.current = null
      statusStatusRef.current?.focus({ preventScroll: true })
    } else if (target === 'status-cancel' && status.status === 'loading') {
      pendingFocus.current = null
      statusCancelRef.current?.focus({ preventScroll: true })
    } else if (target === 'diff-status' && diff.status === 'cancelled') {
      pendingFocus.current = null
      diffStatusRef.current?.focus({ preventScroll: true })
    } else if (target === 'diff-cancel' && diff.status === 'loading') {
      pendingFocus.current = null
      diffCancelRef.current?.focus({ preventScroll: true })
    }
  }, [status.status, diff.status])

  function notifySessionExpired() {
    if (authNotified.current) return
    authNotified.current = true
    onSessionExpired()
  }

  // Only definitive verdicts reach the composer: a usable digest when the
  // diff is complete non-empty text, an "unusable" reason when the target
  // provably cannot be referenced. Cancellations, transient failures and
  // malformed responses stay silent ("unknown" is not "changed"). Every
  // verdict carries the token its diff read started with, so the composer can
  // keep refusals that arrived while that read was in flight, and treats the
  // digest as overtaken when one of them was evicted since.
  function reportReferenceObservation(
    path: string,
    scope: DiffScope,
    verdict: { digest: string } | { reason: string },
    readToken?: number,
  ) {
    if (!onReferenceObserved) return
    const base = { sessionId, kind: 'diff' as const, path, diffScope: scope }
    onReferenceObserved(
      'digest' in verdict
        ? { ...base, status: 'usable', digest: verdict.digest }
        : { ...base, status: 'unusable', reason: verdict.reason },
      readToken,
    )
  }

  useEffect(() => {
    statusController.current?.abort()
    const epoch = ++statusEpoch.current
    if (blocker) {
      setStatus(emptyStatus({ status: 'error', errorCode: blocker }))
      return
    }
    authNotified.current = false
    setStatus(emptyStatus({ status: 'loading' }))
    const controller = new AbortController()
    statusController.current = controller
    const generationAtRequest = generation
    void (async () => {
      const result = await fetchGitEnvelope(
        `/api/sessions/${encodeURIComponent(sessionId)}/git/status?expected_generation=${generationAtRequest}`,
        {
          action: 'git_status',
          sessionId,
          environmentId,
          childTarget,
          root: directory,
          generation: generationAtRequest,
          path: '',
          scope: null,
        },
        controller.signal,
      )
      if (epoch !== statusEpoch.current) return
      if (result.kind === 'cancelled') {
        setStatus(emptyStatus({ status: 'cancelled' }))
        return
      }
      if (result.kind === 'error') {
        setStatus(emptyStatus({ status: 'error', errorCode: result.code }))
        if (result.code === 'unauthenticated') notifySessionExpired()
        return
      }
      const envelope = result.envelope
      setStatus(
        emptyStatus({
          status: 'ready',
          repo: envelope.repo,
          entries: envelope.status_entries,
          truncated: envelope.truncated,
          truncationReason: envelope.truncation_reason,
        }),
      )
    })()
    return () => {
      controller.abort()
      if (statusEpoch.current === epoch) statusEpoch.current += 1
    }
  }, [
    sessionId,
    environmentId,
    directory,
    childTarget,
    generation,
    environmentStatus,
    connection,
    reloadToken,
    blocker,
    onSessionExpired,
  ])

  // A rejected status read must not leave a concurrent child diff available for copying.
  const awaitingStatus = Boolean(childTarget) && status.status !== 'ready'
  useEffect(() => {
    if (awaitingStatus) return
    diffController.current?.abort()
    diffRead.current?.end()
    const epoch = ++diffEpoch.current
    const scopeAtRequest = activeScope
    const pathAtRequest = selectedPath
    if (blocker) {
      setDiff(
        emptyDiff({
          status: 'error',
          scope: scopeAtRequest,
          path: pathAtRequest,
          errorCode: blocker,
        }),
      )
      return
    }
    authNotified.current = false
    setDiff(emptyDiff({ status: 'loading', scope: scopeAtRequest, path: pathAtRequest }))
    const controller = new AbortController()
    diffController.current = controller
    const generationAtRequest = generation
    const pathQuery = pathAtRequest ? `&path=${encodeURIComponent(pathAtRequest)}` : ''
    const read =
      beginReferenceRead?.({
        sessionId,
        kind: 'diff',
        path: pathAtRequest,
        diffScope: scopeAtRequest,
      }) ?? null
    diffRead.current = read
    async function settleDiff() {
      const result = await fetchGitEnvelope(
        `/api/sessions/${encodeURIComponent(sessionId)}/git/diff?expected_generation=${generationAtRequest}&scope=${scopeAtRequest}${pathQuery}`,
        {
          action: 'git_diff',
          sessionId,
          environmentId,
          childTarget,
          root: directory,
          generation: generationAtRequest,
          path: pathAtRequest,
          scope: scopeAtRequest,
        },
        controller.signal,
      )
      if (epoch !== diffEpoch.current) return
      if (result.kind === 'cancelled') {
        setDiff(
          emptyDiff({
            status: 'cancelled',
            scope: scopeAtRequest,
            path: pathAtRequest,
          }),
        )
        return
      }
      if (result.kind === 'error') {
        setDiff(
          emptyDiff({
            status: 'error',
            scope: scopeAtRequest,
            path: pathAtRequest,
            errorCode: result.code,
          }),
        )
        if (REFERENCE_BREAKING_CODES.has(result.code)) {
          reportReferenceObservation(
            pathAtRequest,
            scopeAtRequest,
            { reason: result.code },
            read?.token,
          )
        }
        if (result.code === 'unauthenticated') notifySessionExpired()
        return
      }
      const envelope = result.envelope
      const contentKind = envelope.content_kind
      if (
        contentKind === 'diff' &&
        typeof envelope.content === 'string'
      ) {
        const digest = envelope.digest
        if (!envelope.complete || envelope.truncated) {
          reportReferenceObservation(
            pathAtRequest,
            scopeAtRequest,
            { reason: envelope.truncated ? 'truncated' : 'incomplete' },
            read?.token,
          )
        } else if (envelope.content.length === 0) {
          reportReferenceObservation(
            pathAtRequest,
            scopeAtRequest,
            { reason: 'empty_diff' },
            read?.token,
          )
        } else if (typeof digest === 'string') {
          reportReferenceObservation(pathAtRequest, scopeAtRequest, { digest }, read?.token)
        } else {
          reportReferenceObservation(
            pathAtRequest,
            scopeAtRequest,
            { reason: 'incomplete' },
            read?.token,
          )
        }
        setDiff(
          emptyDiff({
            status: 'ready',
            scope: scopeAtRequest,
            path: pathAtRequest,
            contentKind: 'diff',
            content: envelope.content,
            complete: envelope.complete,
            truncated: envelope.truncated,
            truncationReason: envelope.truncation_reason,
            sizeBytes: envelope.size_bytes,
            digest,
            baseline: envelope.baseline,
            repo: envelope.repo,
            binding: envelope.binding,
            binary: envelope.binary,
            submodule: envelope.submodule,
            renamed: envelope.renamed,
          }),
        )
      } else if (contentKind === 'binary' || contentKind === 'invalid_utf8') {
        reportReferenceObservation(
          pathAtRequest,
          scopeAtRequest,
          { reason: contentKind },
          read?.token,
        )
        setDiff(
          emptyDiff({
            status: 'ready',
            scope: scopeAtRequest,
            path: pathAtRequest,
            contentKind,
            content: null,
            complete: envelope.complete,
            truncated: envelope.truncated,
            truncationReason: envelope.truncation_reason,
            sizeBytes: envelope.size_bytes,
            baseline: envelope.baseline,
            repo: envelope.repo,
            binding: envelope.binding,
            binary: envelope.binary,
            submodule: envelope.submodule,
            renamed: envelope.renamed,
          }),
        )
      } else {
        setDiff(
          emptyDiff({
            status: 'error',
            scope: scopeAtRequest,
            path: pathAtRequest,
            errorCode: 'protocol_error',
          }),
        )
      }
    }
    void (async () => {
      try {
        await settleDiff()
      } finally {
        // A read that ended without reporting a verdict (cancelled, transient
        // failure, protocol error, superseded) leaves the composer's registry
        // now instead of at the panel's next read. `end` is identity-checked,
        // so a read whose verdict was delivered, or one a newer read of the
        // same target already replaced, is untouched.
        read?.end()
      }
    })()
    return () => {
      controller.abort()
      diffRead.current?.end()
      if (diffEpoch.current === epoch) diffEpoch.current += 1
    }
  }, [
    sessionId,
    environmentId,
    directory,
    childTarget,
    generation,
    environmentStatus,
    connection,
    activeScope,
    selectedPath,
    reloadToken,
    diffReload,
    awaitingStatus,
    blocker,
    onSessionExpired,
  ])

  function selectPath(path: string) {
    setSelection({ sessionId, environmentId, path })
  }

  function cancelStatus() {
    statusController.current?.abort()
    statusEpoch.current += 1
    diffController.current?.abort()
    diffRead.current?.end()
    diffEpoch.current += 1
    pendingFocus.current = 'status-status'
    setStatus(emptyStatus({ status: 'cancelled' }))
    setDiff(emptyDiff({ status: 'cancelled', scope: activeScope, path: selectedPath }))
  }

  function retryStatus() {
    if (childTarget) {
      setStatus(emptyStatus({ status: 'loading' }))
      setDiff(emptyDiff({ status: 'idle', scope: activeScope, path: selectedPath }))
    }
    pendingFocus.current = 'status-cancel'
    setReloadToken((value) => value + 1)
  }

  function cancelDiff() {
    diffController.current?.abort()
    diffRead.current?.end()
    diffEpoch.current += 1
    pendingFocus.current = 'diff-status'
    setDiff(emptyDiff({ status: 'cancelled', scope: activeScope, path: selectedPath }))
  }

  function retryDiff() {
    pendingFocus.current = 'diff-cancel'
    setDiffReload((value) => value + 1)
  }

  const statusLabel = status.status === 'ready' ? status.repo?.branch ?? null : null
  const activePathLabel = selectedPath || '全部改动'
  // A reference is offered only for a complete, non-truncated, non-empty text
  // diff whose digest came from a binding still matching the live generation.
  // Clean worktrees and empty diffs never offer a reference. Memoized on the
  // diff so the composer hears about the candidate only when it changes; it
  // protects that identity's refusal from eviction, because the user can add
  // it to the draft with one click and no read in between.
  const referenceCandidate = useMemo<ChatReference | null>(
    () =>
      diff.status === 'ready' &&
      diff.contentKind === 'diff' &&
      diff.complete &&
      !diff.truncated &&
      diff.content !== null &&
      diff.content.length > 0 &&
      typeof diff.digest === 'string' &&
      REFERENCE_SHA256.test(diff.digest) &&
      diff.binding !== null &&
      diff.binding.connection_generation === generation
        ? {
            kind: 'diff',
            path: diff.path,
            digest: diff.digest,
            binding: diff.binding,
            diff_scope: diff.scope,
            baseline: baselineFor(diff.scope),
          }
        : null,
    [diff, generation],
  )
  useEffect(() => {
    onReferenceCandidateChange?.(referenceCandidate)
    return () => onReferenceCandidateChange?.(null)
  }, [onReferenceCandidateChange, referenceCandidate])
  const candidateStatus =
    referenceCandidate && referenceStatus ? referenceStatus(referenceCandidate) : null

  if (childTarget && !awaitingStatus && diff.status === 'error') {
    return (
      <div>
        <p role="alert">{errorMessage(diff.errorCode ?? 'query_failed')}</p>
        <Button onClick={retryStatus}>重新读取子工作区</Button>
      </div>
    )
  }

  const excerpt = referenceCandidate && (onCopy || renderExcerpt) && (
    <ExcerptRange source={diff} reference={referenceCandidate} render={renderExcerpt} onCopy={onCopy} />
  )
  return (
    <aside id={childTarget ? undefined : 'session-diff-panel'} className={styles.panel} aria-label="Git 差异面板">
      <header className={styles.header}>
        <div className={styles.titleRow}>
          <GitBranch aria-hidden />
          <strong>差异</strong>
        </div>
        {childTarget ? (
          <details className={styles.generation}>
            <summary>连接信息</summary>
            连接代次：{generationValid ? connectionGeneration : '未知'}
          </details>
        ) : (
          <span className={styles.generation}>连接代次：{generationValid ? connectionGeneration : '未知'}</span>
        )}
      </header>
      {directory && (
        <p className={styles.rootPath} title={directory}>
          <GitCompare aria-hidden />
          <code>{directory}</code>
        </p>
      )}
      {generationNotice && (
        <p role="status" className={styles.notice}>
          {generationNotice}
        </p>
      )}
      <div className={styles.toolbar}>
        <div className={styles.scopeGroup} role="group" aria-label="差异范围">
          <Button
            variant={activeScope === 'unstaged' ? 'primary' : 'secondary'}
            aria-pressed={activeScope === 'unstaged'}
            onClick={() => setActiveScope('unstaged')}
          >
            未暂存
          </Button>
          <Button
            variant={activeScope === 'staged' ? 'primary' : 'secondary'}
            aria-pressed={activeScope === 'staged'}
            onClick={() => setActiveScope('staged')}
          >
            已暂存
          </Button>
        </div>
        <Button
          variant="quiet"
          disabled={blocker !== null}
          onClick={retryStatus}
          aria-label="刷新 Git 差异"
        >
          <RefreshCw aria-hidden />
          刷新
        </Button>
      </div>
      <div className={styles.body}>
        <section className={styles.statusSection} aria-label="Git 状态">
          {status.status === 'loading' && (
            <div className={styles.stateBox}>
              <p role="status">正在加载 Git 状态…</p>
              <Button
                ref={statusCancelRef}
                variant="quiet"
                aria-label="取消加载 Git 状态"
                onClick={cancelStatus}
              >
                取消
              </Button>
            </div>
          )}
          {status.status === 'cancelled' && (
            <div ref={statusStatusRef} tabIndex={-1} className={styles.stateBox}>
              <p role="status">已取消加载 Git 状态，未显示仓库内容。</p>
              <Button onClick={retryStatus}>重新加载 Git 状态</Button>
            </div>
          )}
          {status.status === 'error' && (
            <div ref={statusStatusRef} tabIndex={-1} className={styles.stateBox}>
              <p role="alert" className={styles.errorText}>
                {errorMessage(status.errorCode ?? 'query_failed')}
              </p>
              {blocker === null && (
                <Button onClick={retryStatus}>重试加载 Git 状态</Button>
              )}
            </div>
          )}
          {status.status === 'ready' && (
            <>
              <div className={styles.repoMeta}>
                <span className={styles.repoName}>
                  <GitBranch aria-hidden />
                  <code>{statusLabel ?? (status.repo?.unborn ? '尚未创建分支' : '未知分支')}</code>
                </span>
                {status.repo?.is_worktree && <Badge tone="accent">worktree</Badge>}
                {status.repo?.unborn && <Badge tone="warning">尚无提交</Badge>}
                {status.repo?.head_oid && (
                  <code title={status.repo.head_oid}>{status.repo.head_oid.slice(0, 7)}</code>
                )}
                {status.repo?.clean && <Badge tone="success">干净</Badge>}
              </div>
              {status.repo?.clean && status.entries.length === 0 && !status.truncated ? (
                <Empty title="工作区干净">
                  <span>当前会话绑定的 Git 仓库没有未提交或未跟踪的改动。</span>
                </Empty>
              ) : (
                <>
                  {status.truncated && (
                    <p role="status" className={styles.truncationNote}>
                      <Badge tone="warning">已截断</Badge>
                      {statusTruncationMessage(status.truncationReason)}
                    </p>
                  )}
                  {status.entries.length > 0 ? (
                    <>
                      <div className={styles.listHeader}>
                        <span className={styles.meta}>{status.entries.length} 项改动</span>
                        {selectedPath && (
                          <Button variant="quiet" onClick={() => selectPath('')}>
                            查看全部改动
                          </Button>
                        )}
                      </div>
                      <ul className={styles.entryList} aria-label="Git 改动列表">
                        {status.entries.map((entry, index) => {
                          const path = entry.path
                          const disabled = path === null
                          const selected = path !== null && path === selectedPath
                          const label = path ?? '非 UTF-8 路径'
                          return (
                            <li key={path ?? `invalid:${index}`}>
                              <button
                                type="button"
                                className={styles.entry}
                                disabled={disabled}
                                aria-pressed={disabled ? undefined : selected}
                                title={
                                  path ??
                                  '路径不是有效的 UTF-8，无法显示或读取该条目的差异。'
                                }
                                onClick={() => {
                                  if (path !== null) selectPath(path)
                                }}
                              >
                                <span className={styles.entryPath}>
                                  <FileDiff aria-hidden />
                                  <code>{label}</code>
                                </span>
                                <span className={styles.entryBadges}>
                                  {entry.orig_path && (
                                    <span className={styles.origPath}>
                                      来自 <code>{entry.orig_path}</code>
                                    </span>
                                  )}
                                  {entry.untracked && <Badge tone="neutral">未跟踪</Badge>}
                                  {entry.staged !== 'unmodified' && (
                                    <Badge tone="accent">
                                      暂存：{CHANGE_LABEL[entry.staged]}
                                    </Badge>
                                  )}
                                  {entry.unstaged !== 'unmodified' && !entry.untracked && (
                                    <Badge tone="warning">
                                      未暂存：{CHANGE_LABEL[entry.unstaged]}
                                    </Badge>
                                  )}
                                  {entry.binary && <Badge tone="warning">二进制</Badge>}
                                  {entry.submodule && <Badge tone="neutral">子模块</Badge>}
                                  {entry.invalid_utf8 && <Badge tone="warning">非 UTF-8</Badge>}
                                </span>
                              </button>
                            </li>
                          )
                        })}
                      </ul>
                    </>
                  ) : (
                    <p role="status" className={styles.hint}>
                      没有可显示的改动条目。
                    </p>
                  )}
                </>
              )}
            </>
          )}
        </section>
        {status.status === 'ready' && (
          <section className={styles.diffSection} aria-label="Git 差异">
            <div className={styles.diffHeader}>
              <p className={styles.diffPath}>
                <GitCompare aria-hidden />
                <code>{activePathLabel}</code>
              </p>
              <span className={styles.meta}>
                {SCOPE_LABEL[diff.scope]}
                {diff.baseline === 'head_to_index'
                  ? ' · HEAD → 暂存区'
                  : diff.baseline === 'index_to_worktree'
                    ? ' · 暂存区 → 工作区'
                    : ''}
                {diff.status === 'ready' && diff.contentKind === 'diff'
                  ? ` · ${diff.complete && !diff.truncated ? '完整差异' : '部分差异'}`
                  : ''}
                {diff.status === 'ready' &&
                diff.contentKind === 'diff' &&
                diff.sizeBytes !== null
                  ? ` · ${formatBytes(diff.sizeBytes)}`
                  : ''}
              </span>
              {diff.status === 'ready' &&
                (diff.binary || diff.submodule || diff.renamed) && (
                  <span className={styles.entryBadges}>
                    {diff.binary && <Badge tone="warning">二进制</Badge>}
                    {diff.submodule && <Badge tone="neutral">子模块</Badge>}
                    {diff.renamed && <Badge tone="accent">重命名</Badge>}
                  </span>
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
            {!childTarget && excerpt}
            {diff.status === 'loading' && (
              <div className={styles.stateBox}>
                <p role="status">
                  {diff.path
                    ? `正在读取 ${diff.path} 的${SCOPE_LABEL[diff.scope]}差异…`
                    : `正在读取全部${SCOPE_LABEL[diff.scope]}差异…`}
                </p>
                <Button
                  ref={diffCancelRef}
                  variant="quiet"
                  aria-label="取消加载差异"
                  onClick={cancelDiff}
                >
                  取消
                </Button>
              </div>
            )}
            {diff.status === 'cancelled' && (
              <div ref={diffStatusRef} tabIndex={-1} className={styles.stateBox}>
                <p role="status">
                  {diff.path
                    ? `已取消读取 ${diff.path} 的差异，未显示差异内容。`
                    : '已取消读取差异，未显示差异内容。'}
                </p>
                <Button onClick={retryDiff}>重新读取差异</Button>
              </div>
            )}
            {diff.status === 'error' && (
              <div ref={diffStatusRef} tabIndex={-1} className={styles.stateBox}>
                <p role="alert" className={styles.errorText}>
                  {errorMessage(diff.errorCode ?? 'query_failed')}
                </p>
                {blocker === null && (
                  <Button onClick={retryDiff}>重试读取差异</Button>
                )}
              </div>
            )}
            {diff.status === 'ready' && diff.contentKind === 'binary' && (
              <div className={styles.stateBox}>
                <p role="status">该差异属于二进制文件，无法以文本显示。</p>
                <p className={styles.hint}>未显示差异内容。</p>
                {diff.truncated && (
                  <p role="status" className={styles.truncationNote}>
                    <Badge tone="warning">已截断</Badge>
                    {diffTruncationMessage(diff.truncationReason)}
                  </p>
                )}
              </div>
            )}
            {diff.status === 'ready' && diff.contentKind === 'invalid_utf8' && (
              <div className={styles.stateBox}>
                <p role="status">差异内容不是有效的 UTF-8 文本，无法显示。</p>
                <p className={styles.hint}>未显示差异内容。</p>
              </div>
            )}
            {diff.status === 'ready' && diff.contentKind === 'diff' && (
              <>
                {diff.truncated && (
                  <p role="status" className={styles.truncationNote}>
                    <Badge tone="warning">已截断</Badge>
                    {diffTruncationMessage(diff.truncationReason)}
                  </p>
                )}
                {diff.content === null ? (
                  <p role="alert" className={styles.errorText}>
                    {errorMessage('protocol_error')}
                  </p>
                ) : diff.content.length === 0 ? (
                  <div className={styles.stateBox}>
                    <p role="status">当前范围没有可显示的差异。</p>
                    {diff.repo?.clean && (
                      <p className={styles.hint}>工作区没有未提交的改动。</p>
                    )}
                  </div>
                ) : (
                  <PreviewContent
                    label={`差异内容：${diff.path || '全部改动'}`}
                    numberedText={referenceCandidate && (onCopy || renderExcerpt) ? diff.content : undefined}
                  >
                    <pre className={styles.diffCode}>
                      <code>{renderDiffLines(diff.content)}</code>
                    </pre>
                  </PreviewContent>
                )}
              </>
            )}
            {childTarget && excerpt}
          </section>
        )}
      </div>
    </aside>
  )
}
