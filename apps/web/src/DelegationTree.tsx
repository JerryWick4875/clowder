import { Badge, Button, Empty } from '@clowder/ui'
import {
  AlertTriangle,
  Check,
  ChevronDown,
  ChevronRight,
  Network,
  RefreshCw,
} from 'lucide-react'
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from 'react'
import {
  DelegationProgress,
  parseResultSummary,
  TERMINAL_LABEL,
  type DelegationResultSummary,
  type ParentResult,
} from './DelegationProgress'
import styles from './DelegationTree.module.css'
import { DelegationTakeover } from './DelegationTakeover'
import { DelegationCancel, type ChildSnapshot } from './DelegationCancel'
import type { Pending } from './useSessionActivity'
import { DelegationSupplement, isBrowserAccountController } from './DelegationSupplement'

const DELEGATION_STATES = [
  'submitting',
  'running',
  'waiting',
  'uncertain',
  'succeeded',
  'failed',
  'cancelled',
  'incomplete',
] as const

export type DelegationLifecycleState = (typeof DELEGATION_STATES)[number]

const RESULT_DELIVERY_STATES = [
  'none',
  'pending',
  'delivering',
  'delivered',
  'uncertain',
  'failed',
] as const

export type DelegationResultDeliveryState = (typeof RESULT_DELIVERY_STATES)[number]

export type { DelegationResultSummary } from './DelegationProgress'

export interface DelegationTargetSnapshot {
  environment_id: string
  instance_id: string
  system_account: string
  directory: string
  canonical_directory: string
  provider_id: string
  model_id: string
  variant: string
}

export interface DelegationQueuedSupplement {
  queue_id: string
  seq: number
  state: string
  text: string
  controller_epoch: number
  error_code: string | null
  materialized_request_id: string | null
  created_at: number
  updated_at: number
}

export interface DelegationCancelTarget {
  delegation_id: string
  outcome: string
  error_code?: string | null
}

export interface DelegationCancelOperation {
  cancel_id: string
  scope: string
  status: string
  expected_controller_epoch: number
  error_code: string | null
  created_at: number
  updated_at: number
  targets: DelegationCancelTarget[]
}

export interface DelegationNode {
  delegation_id: string
  parent_session_id: string
  parent_delegation_id: string | null
  root_delegation_id: string
  depth: number
  caller_kind: string
  state: DelegationLifecycleState
  uncertain_reason: string | null
  needs_verification: boolean
  error_code: string | null
  result_delivery_state: DelegationResultDeliveryState
  result_summary: DelegationResultSummary | null
  target_snapshot: DelegationTargetSnapshot
  child_session_id: string | null
  child_request_id: string | null
  controller_kind: string
  controller_id: string
  controller_epoch: number
  next_action: string | null
  created_at: number
  updated_at: number
  terminal_at: number | null
  result_delivered_at: number | null
  queued_supplements: DelegationQueuedSupplement[]
  cancel_operations: DelegationCancelOperation[]
  children: DelegationNode[]
}

export interface DelegationPage {
  session_id: string
  roots: DelegationNode[]
  has_more: boolean
  next_cursor: string | null
}

export interface DelegationTreeProps {
  renderChild?: (node: ConfirmedChild, status: string, refreshing: boolean) => ReactNode
  sessionId: string
  connection: 'connecting' | 'connected' | 'reconnecting'
  environmentStatus?: 'online' | 'offline' | 'revoked' | null
  environmentStatuses?: Record<string, 'online' | 'offline' | 'revoked'>
  csrfToken?: string
  parentResults?: ParentResult[]
  locate?: { id: string }
  refreshNonce?: number
  suspended?: boolean
  onSnapshotUpdate?: (update: {
    sourceSessionId: string
    snapshots: Array<{ delegationId: string; childSessionId: string; controllerKind: string; controllerId: string; controllerEpoch: number }>
    knownChildSessionIds: string[]
    invalidateChildSessionIds?: string[]
    reason?: string
  }) => void
  onTakeoverRefresh?: () => void
  onSessionExpired: () => void
  controllerSnapshots?: Record<string, ChildSnapshot>
  tombstonedChildSessionIds?: string[]
}

export const LIFECYCLE_LABEL: Record<DelegationLifecycleState, string> = {
  submitting: '提交中',
  running: '运行中',
  waiting: '等待中',
  uncertain: '不确定',
  ...TERMINAL_LABEL,
}

const RESULT_DELIVERY_LABEL: Record<DelegationResultDeliveryState, string> = {
  none: '无',
  pending: '待投递',
  delivering: '投递中',
  delivered: '已投递',
  uncertain: '投递不确定',
  failed: '投递失败',
}

const CANCEL_SCOPE_LABEL: Record<string, string> = {
  current_turn: '当前轮次',
  child: '单个子会话',
  tree: '整棵树',
}

const CANCEL_STATUS_LABEL: Record<string, string> = {
  accepted: '已接受',
  partially_confirmed: '部分确认',
  confirmed: '已确认',
  unconfirmed: '未确认',
  failed: '失败',
}

const CANCEL_OUTCOME_LABEL: Record<string, string> = {
  pending: '等待中',
  cancelled: '已取消',
  cancelling: '正在取消',
  epoch_fenced: '代次已过期',
  unconfirmed: '未确认',
  already_terminal: '已处于终态',
  failed: '失败',
}

const MAX_TREE_DEPTH = 3
const MAX_PARSE_NESTING = 16
const TERMINAL_STATES = new Set<DelegationLifecycleState>(['succeeded', 'failed', 'cancelled', 'incomplete'])

type LoadErrorKind = 'not_found' | 'forbidden' | 'expired' | 'retryable' | 'malformed'

interface LoadError {
  kind: LoadErrorKind
  message: string
  retryable: boolean
}

type FetchOutcome =
  | { kind: 'ok'; page: DelegationPage }
  | { kind: 'error'; error: LoadError }
  | { kind: 'cancelled' }

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0
}

function isNullableString(value: unknown): value is string | null {
  return value === null || typeof value === 'string'
}

function isNullableNonEmptyString(value: unknown): value is string | null {
  return value === null || (typeof value === 'string' && value.length > 0)
}

function isNonNegativeInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
}

export function isLifecycleState(value: unknown): value is DelegationLifecycleState {
  return (
    typeof value === 'string' &&
    (DELEGATION_STATES as readonly string[]).includes(value)
  )
}

function isResultDeliveryState(value: unknown): value is DelegationResultDeliveryState {
  return (
    typeof value === 'string' &&
    (RESULT_DELIVERY_STATES as readonly string[]).includes(value)
  )
}

function isAbortError(error: unknown): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'name' in error &&
    (error as { name?: unknown }).name === 'AbortError'
  )
}

function parseTargetSnapshot(value: unknown): DelegationTargetSnapshot | null {
  if (!isRecord(value)) return null
  if (
    typeof value.environment_id !== 'string' ||
    typeof value.instance_id !== 'string' ||
    typeof value.system_account !== 'string' ||
    typeof value.directory !== 'string' ||
    typeof value.canonical_directory !== 'string' ||
    typeof value.provider_id !== 'string' ||
    typeof value.model_id !== 'string' ||
    typeof value.variant !== 'string'
  ) {
    return null
  }
  return {
    environment_id: value.environment_id,
    instance_id: value.instance_id,
    system_account: value.system_account,
    directory: value.directory,
    canonical_directory: value.canonical_directory,
    provider_id: value.provider_id,
    model_id: value.model_id,
    variant: value.variant,
  }
}

function parseQueuedSupplements(value: unknown): DelegationQueuedSupplement[] | null {
  if (!Array.isArray(value)) return null
  const expectedKeys = [
    'controller_epoch',
    'created_at',
    'error_code',
    'materialized_request_id',
    'queue_id',
    'seq',
    'state',
    'text',
    'updated_at',
  ] as const
  const items: DelegationQueuedSupplement[] = []
  for (const item of value) {
    if (!isRecord(item)) return null
    const keys = Object.keys(item)
    if (
      keys.length !== expectedKeys.length ||
      expectedKeys.some((key) => !Object.prototype.hasOwnProperty.call(item, key)) ||
      !isNonEmptyString(item.queue_id) ||
      !isNonNegativeInteger(item.seq) ||
      item.seq < 1 ||
      !isNonEmptyString(item.state) ||
      !['queued', 'dispatching', 'uncertain', 'epoch_invalidated', 'cancelled', 'failed', 'materialized'].includes(item.state) ||
      typeof item.text !== 'string' ||
      !isNonNegativeInteger(item.controller_epoch) ||
      item.controller_epoch < 1 ||
      !isNullableString(item.error_code) ||
      !isNullableString(item.materialized_request_id) ||
      !isNonNegativeInteger(item.created_at) ||
      !isNonNegativeInteger(item.updated_at)
    ) {
      return null
    }
    items.push({
      queue_id: item.queue_id,
      seq: item.seq,
      state: item.state,
      text: item.text,
      controller_epoch: item.controller_epoch,
      error_code: item.error_code,
      materialized_request_id: item.materialized_request_id,
      created_at: item.created_at,
      updated_at: item.updated_at,
    })
  }
  return items
}

function parseCancelOperations(value: unknown): DelegationCancelOperation[] | null {
  if (!Array.isArray(value)) return null
  const operations: DelegationCancelOperation[] = []
  for (const item of value) {
    if (
      !isRecord(item) ||
      !isNonEmptyString(item.cancel_id) ||
      !isNonEmptyString(item.scope) ||
      !isNonEmptyString(item.status) ||
      !isNonNegativeInteger(item.expected_controller_epoch) ||
      !isNullableString(item.error_code) ||
      !isNonNegativeInteger(item.created_at) ||
      !isNonNegativeInteger(item.updated_at) ||
      !Array.isArray(item.targets)
    ) {
      return null
    }
    const targets: DelegationCancelTarget[] = []
    for (const target of item.targets) {
      if (
        !isRecord(target) ||
        !isNonEmptyString(target.delegation_id) ||
        !isNonEmptyString(target.outcome)
      ) {
        return null
      }
      targets.push({
        delegation_id: target.delegation_id,
        outcome: target.outcome,
        error_code: isNullableString(target.error_code) ? target.error_code : undefined,
      })
    }
    operations.push({
      cancel_id: item.cancel_id,
      scope: item.scope,
      status: item.status,
      expected_controller_epoch: item.expected_controller_epoch,
      error_code: item.error_code,
      created_at: item.created_at,
      updated_at: item.updated_at,
      targets,
    })
  }
  return operations
}

function parseDelegationNode(value: unknown, nesting: number): DelegationNode | null {
  if (nesting > MAX_PARSE_NESTING || !isRecord(value)) return null
  if (
    !isNonEmptyString(value.delegation_id) ||
    !isNonEmptyString(value.parent_session_id) ||
    !isNullableNonEmptyString(value.parent_delegation_id) ||
    !isNonEmptyString(value.root_delegation_id) ||
    !isNonNegativeInteger(value.depth) ||
    value.depth < 1 ||
    !isNonEmptyString(value.caller_kind) ||
    !isLifecycleState(value.state) ||
    !isNullableString(value.uncertain_reason) ||
    typeof value.needs_verification !== 'boolean' ||
    !isNullableString(value.error_code) ||
    !isResultDeliveryState(value.result_delivery_state) ||
    !isNullableNonEmptyString(value.child_session_id) ||
    !isNullableNonEmptyString(value.child_request_id) ||
    !isNonEmptyString(value.controller_kind) ||
    !isNonEmptyString(value.controller_id) ||
    !isNonNegativeInteger(value.controller_epoch) ||
    !isNullableString(value.next_action) ||
    !isNonNegativeInteger(value.created_at) ||
    !isNonNegativeInteger(value.updated_at) ||
    !(value.terminal_at === null || isNonNegativeInteger(value.terminal_at)) ||
    !(
      value.result_delivered_at === null ||
      isNonNegativeInteger(value.result_delivered_at)
    ) ||
    !Array.isArray(value.children)
  ) {
    return null
  }
  const resultSummary = parseResultSummary(value.result_summary)
  if (resultSummary === undefined) return null
  const targetSnapshot = parseTargetSnapshot(value.target_snapshot)
  if (!targetSnapshot) return null
  const queuedSupplements = parseQueuedSupplements(value.queued_supplements)
  if (!queuedSupplements) return null
  const cancelOperations = parseCancelOperations(value.cancel_operations)
  if (!cancelOperations) return null
  const children: DelegationNode[] = []
  for (const child of value.children) {
    const parsed = parseDelegationNode(child, nesting + 1)
    if (!parsed) return null
    children.push(parsed)
  }
  return {
    delegation_id: value.delegation_id,
    parent_session_id: value.parent_session_id,
    parent_delegation_id: value.parent_delegation_id,
    root_delegation_id: value.root_delegation_id,
    depth: value.depth,
    caller_kind: value.caller_kind,
    state: value.state,
    uncertain_reason: value.uncertain_reason,
    needs_verification: value.needs_verification,
    error_code: value.error_code,
    result_delivery_state: value.result_delivery_state,
    result_summary: resultSummary,
    target_snapshot: targetSnapshot,
    child_session_id: value.child_session_id,
    child_request_id: value.child_request_id,
    controller_kind: value.controller_kind,
    controller_id: value.controller_id,
    controller_epoch: value.controller_epoch,
    next_action: value.next_action,
    created_at: value.created_at,
    updated_at: value.updated_at,
    terminal_at: value.terminal_at,
    result_delivered_at: value.result_delivered_at,
    queued_supplements: queuedSupplements,
    cancel_operations: cancelOperations,
    children,
  }
}

/**
 * Parses and validates the whole read-only page response. A single malformed
 * node rejects the entire package rather than rendering a partial guess.
 */
export function parseDelegationPage(
  data: unknown,
  expectedSessionId?: string,
): DelegationPage | null {
  if (!isRecord(data)) return null
  if (!isNonEmptyString(data.session_id)) return null
  if (expectedSessionId !== undefined && data.session_id !== expectedSessionId) {
    return null
  }
  if (!Array.isArray(data.roots)) return null
  if (typeof data.has_more !== 'boolean') return null
  if (!isNullableString(data.next_cursor)) return null
  if (
    data.has_more &&
    (typeof data.next_cursor !== 'string' || data.next_cursor.length === 0)
  ) {
    return null
  }
  const roots: DelegationNode[] = []
  for (const root of data.roots) {
    const parsed = parseDelegationNode(root, 1)
    if (!parsed || parsed.parent_session_id !== data.session_id) return null
    roots.push(parsed)
  }
  return {
    session_id: data.session_id,
    roots,
    has_more: data.has_more,
    next_cursor: data.next_cursor,
  }
}

const notFoundError: LoadError = {
  kind: 'not_found',
  message: '调用树不可用或无权查看',
  retryable: false,
}

const forbiddenError: LoadError = {
  kind: 'forbidden',
  message: '无权查看调用树。',
  retryable: false,
}

const expiredError: LoadError = {
  kind: 'expired',
  message: '登录已失效，请重新登录。',
  retryable: false,
}

const networkError: LoadError = {
  kind: 'retryable',
  message: '无法加载调用树，请稍后重试。',
  retryable: true,
}

const malformedError: LoadError = {
  kind: 'malformed',
  message: '调用树响应格式无效，未显示数据，请稍后重试。',
  retryable: true,
}

const invalidRequestError: LoadError = {
  kind: 'malformed',
  message: '调用树请求无效，无法显示。',
  retryable: true,
}

async function readDelegationById(id: string, signal: AbortSignal) {
  let data: unknown
  try {
    const response = await fetch(`/api/delegations/${encodeURIComponent(id)}/tree`, {
      credentials: 'same-origin', cache: 'no-store', signal,
    })
    if (response.status === 401) return 'expired' as const
    if (response.status === 403) return 'forbidden' as const
    if (!response.ok) return null
    data = await response.json()
  } catch {
    return null
  }
  if (signal.aborted || !isRecord(data)) return null
  const root = parseDelegationNode(data.tree, 1)
  if (!root || root.delegation_id !== data.root_delegation_id || root.depth !== 1 ||
      root.parent_delegation_id !== null) return null

  const nodes = new Map<string, DelegationNode>()
  function visit(node: DelegationNode): boolean {
    if (nodes.has(node.delegation_id) || node.root_delegation_id !== root?.delegation_id) return false
    nodes.set(node.delegation_id, node)
    return node.children.every((child) =>
      child.depth === node.depth + 1 && child.parent_delegation_id === node.delegation_id &&
      child.parent_session_id === node.child_session_id && visit(child))
  }
  if (!visit(root)) return null
  return nodes.get(id) ?? null
}

export async function readResultChild(sessionId: string, result: ParentResult, signal: AbortSignal) {
  const node = await readDelegationById(result.id, signal)
  if (!node || typeof node === 'string') return node
  if (node.parent_session_id !== sessionId || !isBoundChild(node, sessionId) ||
      node.child_session_id !== result.childId || node.child_request_id !== result.requestId ||
      node.state !== result.state) return null
  return node
}

export async function readPendingChild(
  childId: string,
  item: Pending & { delegation_id: string },
  signal: AbortSignal,
): Promise<DelegationNode | 'expired' | null> {
  let cursor: string | null = null
  const seen = new Set<string>()
  do {
    const result = await fetchDelegationPage(item.parent_session_id, cursor, signal)
    if (result.kind !== 'ok') {
      return result.kind === 'error' && result.error.kind === 'expired' ? 'expired' : null
    }
    let node = result.page.roots.find((root) => root.delegation_id === item.delegation_id)
    if (node) {
      if (node.depth !== 1 || node.parent_delegation_id !== null ||
          node.root_delegation_id !== item.delegation_id) return null
    } else if (result.page.has_more) {
      cursor = result.page.next_cursor
      if (!cursor || seen.has(cursor)) return null
      seen.add(cursor)
      continue
    } else {
      // Session pages contain only root delegations. A nested delegation
      // belongs to the ancestor's tree, accessible by the delegation ID.
      const nested = await readDelegationById(item.delegation_id, signal)
      if (!nested || nested === 'expired') return nested
      if (nested === 'forbidden' || !nested.parent_delegation_id) return null
      node = nested
    }
    return node.parent_session_id === item.parent_session_id && node.child_session_id === childId &&
      node.controller_epoch === item.controller_epoch && isBrowserAccountController(node) &&
      node.terminal_at === null && !TERMINAL_STATES.has(node.state) ? node : null
  } while (!signal.aborted)
  return null
}

async function fetchDelegationPage(
  sessionId: string,
  cursor: string | null,
  signal: AbortSignal,
): Promise<FetchOutcome> {
  const query = cursor === null ? 'limit=20' : `limit=20&cursor=${encodeURIComponent(cursor)}`
  const url = `/api/sessions/${encodeURIComponent(sessionId)}/delegations?${query}`
  let response: Response
  try {
    response = await fetch(url, {
      method: 'GET',
      credentials: 'same-origin',
      signal,
    })
  } catch (error) {
    if (signal.aborted || isAbortError(error)) return { kind: 'cancelled' }
    return { kind: 'error', error: networkError }
  }
  if (signal.aborted) return { kind: 'cancelled' }
  if (response.status === 401) return { kind: 'error', error: expiredError }
  if (response.status === 404) return { kind: 'error', error: notFoundError }
  if (response.status === 403) return { kind: 'error', error: forbiddenError }
  if (!response.ok) {
    return {
      kind: 'error',
      error: response.status === 400 ? invalidRequestError : networkError,
    }
  }
  let data: unknown
  try {
    data = await response.json()
  } catch {
    if (signal.aborted) return { kind: 'cancelled' }
    return { kind: 'error', error: malformedError }
  }
  if (signal.aborted) return { kind: 'cancelled' }
  const page = parseDelegationPage(data, sessionId)
  if (!page) return { kind: 'error', error: malformedError }
  return { kind: 'ok', page }
}

function formatTimestamp(seconds: number | null): string {
  if (seconds === null) return '无'
  if (!Number.isSafeInteger(seconds) || seconds < 0) return String(seconds)
  const date = new Date(seconds * 1000)
  if (Number.isNaN(date.getTime())) return String(seconds)
  try {
    return `${date.toLocaleString('zh-CN', { dateStyle: 'medium', timeStyle: 'short' })}（${seconds}）`
  } catch {
    return `${date.toISOString()}（${seconds}）`
  }
}

function lifecycleTone(
  state: DelegationLifecycleState,
): 'neutral' | 'accent' | 'success' | 'warning' | 'danger' {
  switch (state) {
    case 'running':
    case 'submitting':
      return 'accent'
    case 'waiting':
    case 'uncertain':
      return 'warning'
    case 'succeeded':
      return 'success'
    case 'failed':
      return 'danger'
    case 'cancelled':
    case 'incomplete':
      return 'neutral'
  }
}

function labelOrRaw(map: Record<string, string>, value: string): string {
  return map[value] ? `${map[value]}（${value}）` : value
}

function collectNodeIds(nodes: DelegationNode[], out: Set<string>): void {
  for (const node of nodes) {
    if (out.has(node.delegation_id)) continue
    out.add(node.delegation_id)
    collectNodeIds(node.children, out)
  }
}

function mergeRoots(
  existing: DelegationNode[],
  incoming: DelegationNode[],
): DelegationNode[] {
  const ids = new Set<string>()
  collectNodeIds(existing, ids)
  const next = [...existing]
  let changed = false
  for (const root of incoming) {
    if (ids.has(root.delegation_id)) continue
    ids.add(root.delegation_id)
    collectNodeIds(root.children, ids)
    next.push(root)
    changed = true
  }
  return changed ? next : existing
}

export type ConfirmedChild = DelegationNode & { child_session_id: string }

function isBoundChild(node: DelegationNode, sessionId: string): node is ConfirmedChild {
  return !!node.child_session_id && /^[A-Za-z0-9_-]+$/.test(node.child_session_id) &&
    node.child_session_id !== sessionId && node.child_session_id !== node.parent_session_id &&
    node.state !== 'submitting'
}

function hasConfirmedPath(
  node: DelegationNode,
  sessionId: string,
  roots: DelegationNode[],
  index: Map<string, DelegationNode>,
): node is ConfirmedChild {
  if (!isBoundChild(node, sessionId)) return false
  if (node.parent_delegation_id === null) {
    return roots.includes(node) && node.parent_session_id === sessionId &&
      node.depth === 1 && node.root_delegation_id === node.delegation_id
  }
  const parent = index.get(node.parent_delegation_id)
  return !!parent && parent.children.includes(node) && parent.depth + 1 === node.depth &&
    parent.child_session_id === node.parent_session_id && parent.root_delegation_id === node.root_delegation_id &&
    hasConfirmedPath(parent, sessionId, roots, index)
}

interface TreeRow {
  node: DelegationNode
  level: number
  hasChildren: boolean
  expanded: boolean
  parentId: string | null
}

function childAllowed(parent: DelegationNode, child: DelegationNode): boolean {
  if (child.delegation_id === parent.delegation_id) return false
  if (
    child.parent_delegation_id !== null &&
    child.parent_delegation_id !== parent.delegation_id
  ) {
    return false
  }
  return true
}

function buildTreeRows(
  roots: DelegationNode[],
  collapsed: Set<string>,
): TreeRow[] {
  const rows: TreeRow[] = []
  const visited = new Set<string>()

  function visit(node: DelegationNode, level: number, parentId: string | null): void {
    if (level > MAX_TREE_DEPTH) return
    if (visited.has(node.delegation_id)) return
    visited.add(node.delegation_id)
    const eligibleChildren =
      level < MAX_TREE_DEPTH
        ? node.children.filter(
            (child) => childAllowed(node, child) && !visited.has(child.delegation_id),
          )
        : []
    const expanded = !collapsed.has(node.delegation_id)
    rows.push({
      node,
      level,
      hasChildren: eligibleChildren.length > 0,
      expanded,
      parentId,
    })
    if (eligibleChildren.length > 0 && expanded) {
      for (const child of eligibleChildren) {
        visit(child, level + 1, node.delegation_id)
      }
    }
  }

  for (const root of roots) visit(root, 1, null)
  return rows
}

function buildNodeIndex(roots: DelegationNode[]): Map<string, DelegationNode> {
  const index = new Map<string, DelegationNode>()
  const visited = new Set<string>()

  function visit(node: DelegationNode, level: number): void {
    if (level > MAX_TREE_DEPTH) return
    if (visited.has(node.delegation_id)) return
    visited.add(node.delegation_id)
    index.set(node.delegation_id, node)
    if (level >= MAX_TREE_DEPTH) return
    for (const child of node.children) {
      if (childAllowed(node, child)) visit(child, level + 1)
    }
  }

  for (const root of roots) visit(root, 1)
  return index
}

function DetailField({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </>
  )
}

function offlineNotice(
  connection: DelegationTreeProps['connection'],
  environmentStatus: DelegationTreeProps['environmentStatus'],
): string | null {
  const parts: string[] = []
  if (environmentStatus === 'offline') {
    parts.push('目标环境离线，调用树仍可只读查看，Web 接管入口已禁用。')
  } else if (environmentStatus === 'revoked') {
    parts.push('目标环境已撤销，调用树仍可只读查看，Web 接管入口已禁用。')
  }
  if (connection === 'connecting') {
    parts.push('实时连接正在建立，当前仅显示服务端只读快照，可能不是最新状态。')
  } else if (connection === 'reconnecting') {
    parts.push('实时连接已断开，当前仅显示服务端只读快照，可能不是最新状态。')
  }
  return parts.length > 0 ? parts.join(' ') : null
}

export function DelegationTree({
  sessionId,
  connection,
  environmentStatus = null,
  onSessionExpired,
  environmentStatuses = {},
  csrfToken = '',
  renderChild,
  onSnapshotUpdate,
  onTakeoverRefresh,
  parentResults = [],
  locate,
  refreshNonce = 0,
  suspended,
  controllerSnapshots = {},
  tombstonedChildSessionIds = [],
}: DelegationTreeProps) {
  const [technical, setTechnical] = useState(false)
  const [awaitingSnapshot, setAwaitingSnapshot] = useState(false)
  const checking = suspended || awaitingSnapshot
  const [roots, setRoots] = useState<DelegationNode[]>([])
  const [takeoverUnavailable, setTakeoverUnavailable] = useState(false)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<LoadError | null>(null)
  const [loadingMore, setLoadingMore] = useState(false)
  const [loadMoreError, setLoadMoreError] = useState<LoadError | null>(null)
  const [hasMore, setHasMore] = useState(false)
  const [nextCursor, setNextCursor] = useState<string | null>(null)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  useEffect(() => {
    if (locate) setSelectedId(locate.id)
  }, [locate])
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set())
  const [refreshCount, setRefreshCount] = useState(0)
  const [verifiedResults, setVerifiedResults] = useState<Set<number>>(() => new Set())
  // A replay of the same result sequences must not reset pagination.
  const loadNonce = [refreshCount, ...parentResults.map((result) => result.seq)].join(',')
  const refreshQueuedRef = useRef(false)
  const refreshWaitersRef = useRef<Array<(ok: boolean) => void>>([])
  const [activeKey, setActiveKey] = useState<string | null>(null)
  const staleControllerRefs = useRef(new Map<string, { childSessionId: string | null; controllerKind: string; controllerId: string; controllerEpoch: number }>())
  const [staleControllerVersion, setStaleControllerVersion] = useState(0)

  const epochRef = useRef(0)
  const sessionRef = useRef(sessionId)
  const initialControllerRef = useRef<AbortController | null>(null)
  const loadMoreControllerRef = useRef<AbortController | null>(null)
  const loadMoreInFlightRef = useRef(false)
  const onSessionExpiredRef = useRef(onSessionExpired)
  onSessionExpiredRef.current = onSessionExpired
  const onSnapshotUpdateRef = useRef(onSnapshotUpdate)
  onSnapshotUpdateRef.current = onSnapshotUpdate
  const treeRef = useRef<HTMLUListElement>(null)
  const knownChildIdsRef = useRef<string[]>([])
  const rootsRef = useRef(roots)
  rootsRef.current = roots
  const broadcastSourceRef = useRef(
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID()
      : `tree-${Math.random().toString(36).slice(2)}`,
  )
  const previousConnectionRef = useRef(connection)
  useEffect(() => {
    setTakeoverUnavailable(false)
  }, [sessionId])
  const reportProjection = useCallback((page: DelegationPage, invalidReason?: string) => {
    const snapshots: Array<{ delegationId: string; childSessionId: string; controllerKind: string; controllerId: string; controllerEpoch: number }> = []
    const known: string[] = []
    const invalid: string[] = []
    const seenDelegations = new Set<string>()
    const staleInvalid: string[] = []
    let staleChanged = false
    const walk = (nodes: DelegationNode[]) => {
      for (const node of nodes) {
        seenDelegations.add(node.delegation_id)
        const stale = staleControllerRefs.current.get(node.delegation_id)
        if (stale) {
          if (node.controller_kind !== stale.controllerKind || node.controller_id !== stale.controllerId || node.controller_epoch !== stale.controllerEpoch) {
            if (stale.childSessionId) staleInvalid.push(stale.childSessionId)
            staleControllerRefs.current.delete(node.delegation_id)
            staleChanged = true
          } else {
            staleChanged = true
          }
        }
        if (node.child_session_id) {
          known.push(node.child_session_id)
          if (!TERMINAL_STATES.has(node.state) && node.controller_epoch >= 1 && Number.isSafeInteger(node.controller_epoch)) {
            snapshots.push({ delegationId: node.delegation_id, childSessionId: node.child_session_id, controllerKind: node.controller_kind, controllerId: node.controller_id, controllerEpoch: node.controller_epoch })
          } else invalid.push(node.child_session_id)
        }
        walk(node.children)
      }
    }
    walk(page.roots)
    for (const [delegationId, stale] of staleControllerRefs.current) {
      if (!seenDelegations.has(delegationId)) {
        if (stale.childSessionId) staleInvalid.push(stale.childSessionId)
        staleControllerRefs.current.delete(delegationId)
        staleChanged = true
      }
    }
    if (staleChanged) setStaleControllerVersion((value) => value + 1)
    if (!onSnapshotUpdateRef.current) return
    const accumulated = Array.from(new Set([...knownChildIdsRef.current, ...known]))
    knownChildIdsRef.current = accumulated
    const invalidated = Array.from(new Set([...(invalidReason ? accumulated : invalid), ...staleInvalid]))
    onSnapshotUpdateRef.current({ sourceSessionId: sessionId, snapshots, knownChildSessionIds: accumulated, invalidateChildSessionIds: invalidated, reason: invalidReason ?? (staleInvalid.length > 0 ? 'stale_controller_epoch' : invalid.length > 0 ? 'terminal_or_invalid_epoch' : undefined) })
  }, [sessionId])

  const enqueueSharedRefresh = useCallback((waiter: (ok: boolean) => void) => {
    refreshWaitersRef.current.push(waiter)
    if (refreshQueuedRef.current) return
    refreshQueuedRef.current = true
    queueMicrotask(() => {
      refreshQueuedRef.current = false
      setRefreshCount((value) => value + 1)
    })
  }, [])

  const refreshTree = useCallback((): Promise<void> => {
    return new Promise<void>((resolve) => {
      enqueueSharedRefresh(() => resolve())
    })
  }, [enqueueSharedRefresh])

  const refreshTreeForSupplement = useCallback((): Promise<void> => {
    return new Promise<void>((resolve, reject) => {
      enqueueSharedRefresh((ok) => {
        if (ok) resolve()
        else reject(new Error('delegation_refresh_failed'))
      })
    })
  }, [enqueueSharedRefresh])
  useEffect(() => {
    const previous = previousConnectionRef.current
    previousConnectionRef.current = connection
    if (suspended === undefined && connection === 'connected' && previous !== 'connected') {
      void refreshTree()
    }
  }, [connection, refreshTree, suspended])
  const finishRefresh = useCallback((ok: boolean) => {
    const waiters = refreshWaitersRef.current.splice(0)
    waiters.forEach((notify) => notify(ok))
  }, [])

  useEffect(() => {
    const refresh = () => {
      if (document.visibilityState === 'hidden') return
      refreshTree()
    }
    window.addEventListener('focus', refresh)
    if (suspended === undefined) document.addEventListener('visibilitychange', refresh)
    let channel: BroadcastChannel | null = null
    if (typeof BroadcastChannel !== 'undefined') {
      channel = new BroadcastChannel('clowder-delegations')
      channel.addEventListener('message', (event: MessageEvent<unknown>) => {
        const value = event.data
        if (!isRecord(value) || typeof value.delegation_id !== 'string') return
        if (value.source === broadcastSourceRef.current) return
        const index = buildNodeIndex(rootsRef.current)
        if (!index.has(value.delegation_id)) return
        const node = index.get(value.delegation_id)
        if (node?.child_session_id) {
          onSnapshotUpdateRef.current?.({ sourceSessionId: sessionId, snapshots: [], knownChildSessionIds: [node.child_session_id], invalidateChildSessionIds: [node.child_session_id], reason: 'broadcast' })
        }
        refreshTree()
      })
    }
    return () => {
      window.removeEventListener('focus', refresh)
      document.removeEventListener('visibilitychange', refresh)
      channel?.close()
    }
  }, [refreshTree, sessionId, suspended])

  const clearLoaded = useCallback(() => {
    setRoots([])
    setSelectedId(null)
    setCollapsed(new Set())
    setActiveKey(null)
    setHasMore(false)
    setNextCursor(null)
    setLoadMoreError(null)
  }, [])

  useEffect(() => {
    if (suspended) {
      setAwaitingSnapshot(true)
      return
    }
    if (sessionRef.current !== sessionId) {
      sessionRef.current = sessionId
      staleControllerRefs.current.clear()
      setStaleControllerVersion((value) => value + 1)
      clearLoaded()
      setLoadingMore(false)
    }
    const epoch = ++epochRef.current
    initialControllerRef.current?.abort()
    loadMoreControllerRef.current?.abort()
    loadMoreControllerRef.current = null
    loadMoreInFlightRef.current = false
    setLoadingMore(false)
    setLoadMoreError(null)
    setError(null)
    setLoading(true)
    const controller = new AbortController()
    initialControllerRef.current = controller

    async function load(): Promise<void> {
      let outcome = await fetchDelegationPage(sessionId, null, controller.signal)
      // A newly confirmed delegation may be beyond the first page. Read that
      // one root without walking the entire history or changing the cursor.
      if (locate && outcome.kind === 'ok' && outcome.page.has_more &&
          !outcome.page.roots.some(root => root.delegation_id === locate.id)) {
        const root = await readDelegationById(locate.id, controller.signal)
        if (root === 'expired') outcome = { kind: 'error', error: expiredError }
        else if (root === 'forbidden') outcome = { kind: 'error', error: forbiddenError }
        else if (root?.parent_session_id === sessionId && root.depth === 1 &&
                 root.parent_delegation_id === null && root.caller_kind === 'http_browser') {
          outcome.page.roots.push(root)
        }
      }
      if (
        outcome.kind === 'cancelled' ||
        controller.signal.aborted ||
        epoch !== epochRef.current
      ) {
        return
      }
      if (outcome.kind === 'error') {
        setLoading(false)
        setError(outcome.error)
        if (
          outcome.error.kind === 'expired' ||
          outcome.error.kind === 'not_found' ||
          outcome.error.kind === 'forbidden'
        ) {
          clearLoaded()
        } else if (outcome.error.kind === 'malformed') {
          clearLoaded()
        }
        if (outcome.error.kind === 'expired') onSessionExpiredRef.current()
        onSnapshotUpdateRef.current?.({ sourceSessionId: sessionId, snapshots: [], knownChildSessionIds: knownChildIdsRef.current, invalidateChildSessionIds: knownChildIdsRef.current, reason: outcome.error.kind })
        finishRefresh(false)
        return
      }
      setAwaitingSnapshot(false)
      setRoots(outcome.page.roots)
      setVerifiedResults(new Set(parentResults.map((result) => result.seq)))
      setHasMore(outcome.page.has_more)
      setNextCursor(outcome.page.next_cursor)
      setLoading(false)
      reportProjection(outcome.page)
      finishRefresh(true)
    }

    void load()
    return () => {
      controller.abort()
      loadMoreControllerRef.current?.abort()
      if (initialControllerRef.current === controller) {
        initialControllerRef.current = null
      }
      if (epoch === epochRef.current) epochRef.current += 1
    }
  }, [sessionId, loadNonce, clearLoaded, locate, refreshNonce, finishRefresh, reportProjection, suspended])

  const requestMore = useCallback(
    async (cursor: string): Promise<void> => {
      if (checking || loadMoreInFlightRef.current) return
      const epoch = epochRef.current
      const controller = new AbortController()
      loadMoreControllerRef.current?.abort()
      loadMoreControllerRef.current = controller
      loadMoreInFlightRef.current = true
      setLoadingMore(true)
      setLoadMoreError(null)
      try {
        const outcome = await fetchDelegationPage(sessionId, cursor, controller.signal)
        if (
          outcome.kind === 'cancelled' ||
          controller.signal.aborted ||
          epoch !== epochRef.current
        ) {
          return
        }
        if (outcome.kind === 'error') {
          if (outcome.error.kind === 'expired') {
            clearLoaded()
            setError(outcome.error)
            onSessionExpiredRef.current()
          } else if (
            outcome.error.kind === 'not_found' ||
            outcome.error.kind === 'forbidden'
          ) {
            clearLoaded()
            setError(outcome.error)
          } else {
            setLoadMoreError(outcome.error)
          }
          onSnapshotUpdate?.({ sourceSessionId: sessionId, snapshots: [], knownChildSessionIds: knownChildIdsRef.current, invalidateChildSessionIds: knownChildIdsRef.current, reason: outcome.error.kind })
          return
        }
        setRoots((current) => mergeRoots(current, outcome.page.roots))
        setHasMore(outcome.page.has_more)
        setNextCursor(outcome.page.next_cursor)
        reportProjection(outcome.page)
      } finally {
        if (loadMoreControllerRef.current === controller) {
          loadMoreControllerRef.current = null
        }
        if (epoch === epochRef.current) {
          loadMoreInFlightRef.current = false
          setLoadingMore(false)
        }
      }
    },
    [checking, clearLoaded, reportProjection, sessionId, onSnapshotUpdate],
  )

  const rows = useMemo(() => buildTreeRows(roots, collapsed), [roots, collapsed])
  const nodeIndex = useMemo(() => buildNodeIndex(roots), [roots])
  // An older tree can survive a failed refresh. Keep its controls separate
  // from the new parent projection until a successful read catches up.
  const pendingResults = new Map(
    parentResults.filter((result) => !verifiedResults.has(result.seq)).map((result) => [result.id, result]),
  )
  const selectedResult = selectedId ? pendingResults.get(selectedId) : undefined
  const selectedNode = selectedId ? (nodeIndex.get(selectedId) ?? null) : null
  const selectedChildSessionIds = useMemo(() => {
    if (!selectedNode) return []
    const ids: string[] = []
    const collect = (node: DelegationNode) => {
      if (node.child_session_id) ids.push(node.child_session_id)
      node.children.forEach(collect)
    }
    collect(selectedNode)
    return Array.from(new Set(ids))
  }, [selectedNode])
  const tombstones = useMemo(() => new Set(tombstonedChildSessionIds), [tombstonedChildSessionIds])
  const staleBlocked = useMemo(() => {
    void staleControllerVersion
    return new Set(Array.from(staleControllerRefs.current.values()).flatMap((item) => item.childSessionId ? [item.childSessionId] : []))
  }, [staleControllerVersion, tombstonedChildSessionIds])
  const unsettledScopes = useMemo(() => {
    const hasUnsettled = (node: DelegationNode, scope?: 'child' | 'tree'): boolean => node.cancel_operations.some((operation) => (scope === undefined || operation.scope === scope) && operation.targets.some((target) => target.outcome === 'pending' || target.outcome === 'cancelling'))
    const selectedUnsettled = selectedNode ? hasUnsettled(selectedNode, 'child') : false
    const walkTree = (node: DelegationNode): boolean => hasUnsettled(node, 'tree') || node.children.some(walkTree)
    const walkAny = (node: DelegationNode): boolean => hasUnsettled(node) || node.children.some(walkAny)
    const selectedRoot = selectedNode ? (roots.find((root) => root.delegation_id === selectedNode.root_delegation_id) ?? selectedNode) : null
    const allUnsettled = selectedRoot ? walkAny(selectedRoot) : false
    const selectedTreeUnsettled = selectedNode ? walkTree(selectedNode) : false
    return { current_turn: allUnsettled, child: selectedUnsettled, tree: selectedTreeUnsettled }
  }, [roots, selectedNode])
  const notice = offlineNotice(connection, environmentStatus)
  const effectiveActiveKey =
    activeKey && rows.some((row) => row.node.delegation_id === activeKey)
      ? activeKey
      : selectedId && rows.some((row) => row.node.delegation_id === selectedId)
        ? selectedId
        : (rows[0]?.node.delegation_id ?? null)

  function toggleNode(delegationId: string): void {
    setCollapsed((current) => {
      const next = new Set(current)
      if (next.has(delegationId)) next.delete(delegationId)
      else next.add(delegationId)
      return next
    })
  }

  function handleTreeKeyDown(event: KeyboardEvent<HTMLUListElement>): void {
    const container = treeRef.current
    if (!container) return
    const target =
      event.target instanceof HTMLElement
        ? event.target.closest<HTMLButtonElement>('button[role="treeitem"]')
        : null
    if (!target) return
    const items = Array.from(
      container.querySelectorAll<HTMLButtonElement>('button[role="treeitem"]'),
    )
    const position = items.indexOf(target)
    if (position < 0) return
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      items[Math.min(position + 1, items.length - 1)]?.focus()
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      items[Math.max(position - 1, 0)]?.focus()
    } else if (event.key === 'Home') {
      event.preventDefault()
      items[0]?.focus()
    } else if (event.key === 'End') {
      event.preventDefault()
      items[items.length - 1]?.focus()
    } else if (event.key === 'ArrowRight') {
      const delegationId = target.dataset.delegationId
      if (target.getAttribute('aria-expanded') === 'false' && delegationId) {
        event.preventDefault()
        toggleNode(delegationId)
        return
      }
      const next = items[position + 1]
      if (
        next &&
        Number(next.getAttribute('aria-level')) > Number(target.getAttribute('aria-level'))
      ) {
        event.preventDefault()
        next.focus()
      }
    } else if (event.key === 'ArrowLeft') {
      const delegationId = target.dataset.delegationId
      if (target.getAttribute('aria-expanded') === 'true' && delegationId) {
        event.preventDefault()
        toggleNode(delegationId)
        return
      }
      const parentId = target.dataset.parentId
      if (parentId) {
        const parent = items.find((item) => item.dataset.delegationId === parentId)
        if (parent) {
          event.preventDefault()
          parent.focus()
        }
      }
    }
  }

  return (
    <aside id="session-delegations-panel" className={styles.panel} aria-label="调用树面板">
      <header className={styles.header}>
        <div className={styles.titleRow}>
          <Network aria-hidden />
          <strong>调用树</strong>
        </div>
        <Badge tone="neutral">调用树只读查看</Badge>
        <Button variant="quiet" aria-expanded={technical} onClick={() => setTechnical(!technical)}>{technical ? '折叠' : '展开'}技术详情</Button>
        {selectedNode && renderChild && !error && !takeoverUnavailable && (
          hasConfirmedPath(selectedNode, sessionId, roots, nodeIndex)
            ? renderChild(selectedNode, LIFECYCLE_LABEL[selectedNode.state], loading || checking)
            : <span className={styles.hint}>尚未确认子会话。</span>
        )}
      </header>
      {notice && (
        <p role="status" className={styles.offlineNotice}>
          <Badge tone="warning">
            {environmentStatus === 'offline' || environmentStatus === 'revoked'
              ? '离线只读'
              : '只读快照'}
          </Badge>
          <span>{notice}</span>
        </p>
      )}
      <div className={styles.body}>
        <section className={styles.treeSection} aria-label="调用树列表">
          {loading && roots.length === 0 && (
            <div role="status" aria-busy="true" className={styles.stateBox}>
              <p>正在加载调用树…</p>
            </div>
          )}
          {loading && roots.length > 0 && (
            <p role="status" className={styles.hint}>
              正在刷新调用树…
            </p>
          )}
          {error && (
            <div className={styles.stateBox}>
              <p role="alert" className={styles.errorText}>
                <AlertTriangle aria-hidden />
                {error.message}
              </p>
              {error.retryable && (
                <Button
                  busy={loading}
                  onClick={() => setRefreshCount((value) => value + 1)}
                >
                  <RefreshCw aria-hidden />
                  重试加载调用树
                </Button>
              )}
            </div>
          )}
          {!loading && !error && roots.length === 0 && parentResults.length === 0 && (
            <Empty title="暂无调用">
              <span>当前会话还没有调用树记录。若刚派发过任务，结果仍未知，请稍后刷新。</span>
            </Empty>
          )}
          {!loading && !error && !locate && !selectedId && (roots.length > 0 || parentResults.length > 0) && (
            <p className={styles.hint}>若未找到本次委派，结果仍未知。请稍后刷新，避免重复派发。</p>
          )}
          {rows.length > 0 && (
            <ul
              ref={treeRef}
              className={styles.tree}
              role="tree"
              aria-label="调用树"
              onKeyDown={handleTreeKeyDown}
            >
              {rows.map((row) => {
                const { node } = row
                const selected = node.delegation_id === selectedId
                const pending = pendingResults.get(node.delegation_id)
                const state = pending?.state ?? node.state
                const summary = pending ? pending.summary : node.result_summary
                return (
                  <li key={node.delegation_id} role="none">
                    <div
                      className={styles.nodeRow}
                      style={{
                        paddingInlineStart: `calc(${row.level - 1} * var(--space-3))`,
                      }}
                    >
                      {row.hasChildren ? (
                        <button
                          type="button"
                          className={styles.toggle}
                          aria-label={`${row.expanded ? '折叠' : '展开'} ${node.delegation_id}`}
                          aria-expanded={row.expanded}
                          onClick={() => toggleNode(node.delegation_id)}
                        >
                          {row.expanded ? (
                            <ChevronDown aria-hidden />
                          ) : (
                            <ChevronRight aria-hidden />
                          )}
                        </button>
                      ) : (
                        <span className={styles.toggleSpacer} aria-hidden="true" />
                      )}
                      <button
                        type="button"
                        role="treeitem"
                        className={styles.treeItem}
                        aria-level={row.level}
                        aria-expanded={row.hasChildren ? row.expanded : undefined}
                        aria-selected={selected}
                        tabIndex={node.delegation_id === effectiveActiveKey ? 0 : -1}
                        data-delegation-id={node.delegation_id}
                        data-parent-id={row.parentId ?? undefined}
                        onFocus={() => setActiveKey(node.delegation_id)}
                        onClick={() => setSelectedId(node.delegation_id)}
                      >
                        <span className={styles.nodeMain}>
                          <span className={styles.nodeId}>{node.delegation_id}</span>
                          <Badge tone={lifecycleTone(state)}>
                            {LIFECYCLE_LABEL[state]}
                          </Badge>
                          {pending && <Badge tone="warning">快照待核对</Badge>}
                          <span className={styles.hint}>
                            {pending ? '已回传到父会话' : node.result_delivery_state === 'none'
                              ? '结果尚未回传'
                              : '结果' + RESULT_DELIVERY_LABEL[node.result_delivery_state]}
                          </span>
                          {selected && <Check aria-hidden className={styles.selectedMark} />}
                        </span>
                        {!selected && (
                          <span className={styles.summaryText}>
                            <span>{summary?.text || '暂无结果摘要。'}</span>
                            {summary?.truncated && <Badge tone="warning">摘要已截断</Badge>}
                          </span>
                        )}
                        <span className={styles.nodeMeta}>
                          <span>{node.target_snapshot.instance_id} · {node.target_snapshot.canonical_directory}</span>
                          {node.needs_verification && (
                            <Badge tone="warning">待核对</Badge>
                          )}
                        </span>
                        <span className={styles.nodeMeta} hidden={!technical}>
                          <span>深度 {node.depth}</span>
                          {node.next_action !== null && (
                            <span>下一步 {node.next_action}</span>
                          )}
                          <span>
                            控制器 {node.controller_kind} / {node.controller_id} / epoch{' '}
                            {node.controller_epoch}
                          </span>
                          <span>queued_supplements：{node.queued_supplements.length}</span>
                          <span>cancel_operations：{node.cancel_operations.length}</span>
                          <span>创建于 {formatTimestamp(node.created_at)}</span>
                        </span>
                      </button>
                    </div>
                  </li>
                )
              })}
            </ul>
          )}
          <DelegationProgress results={parentResults.filter((result) => !nodeIndex.has(result.id))} />
          {loadMoreError && (
            <div className={styles.stateBox}>
              <p role="alert" className={styles.errorText}>
                <AlertTriangle aria-hidden />
                {loadMoreError.message}
              </p>
              {loadMoreError.retryable && nextCursor && (
                <Button
                  busy={loadingMore}
                  onClick={() => {
                    if (nextCursor) void requestMore(nextCursor)
                  }}
                >
                  <RefreshCw aria-hidden />
                  重试加载更多
                </Button>
              )}
            </div>
          )}
          {!loadMoreError && hasMore && nextCursor && roots.length > 0 && (
            <div className={styles.loadMoreRow}>
              <Button
                busy={loadingMore}
                onClick={() => {
                  if (nextCursor) void requestMore(nextCursor)
                }}
              >
                加载更多
              </Button>
            </div>
          )}
        </section>
        <section className={styles.detailSection} role="region" aria-label="子会话详情与控制权接管">
          <h3 className={styles.detailTitle}>子会话详情与控制权接管</h3>
          {!selectedNode ? (
            <p className={styles.hint}>
              {locate && selectedId === locate.id && !loading
                ? '尚未读到本次委派，请刷新委派进度。'
                : '从调用树选择一个节点查看只读详情。'}
            </p>
          ) : selectedResult ? (
            <DelegationProgress results={[selectedResult]} />
          ) : (
            <div className={styles.detailContent}>
              <dl className={styles.detailList} hidden={!technical}>
                <DetailField label="delegation_id">
                  <code>{selectedNode.delegation_id}</code>
                </DetailField>
                <DetailField label="parent_delegation_id">
                  {selectedNode.parent_delegation_id ?? '无（根节点）'}
                </DetailField>
                <DetailField label="root_delegation_id">
                  <code>{selectedNode.root_delegation_id}</code>
                </DetailField>
                <DetailField label="depth">{selectedNode.depth}</DetailField>
                <DetailField label="lifecycle state">
                  {LIFECYCLE_LABEL[selectedNode.state]}（{selectedNode.state}）
                </DetailField>
                <DetailField label="uncertain_reason">
                  {selectedNode.uncertain_reason ?? '无'}
                </DetailField>
                <DetailField label="needs_verification">
                  {selectedNode.needs_verification ? '是' : '否'}
                </DetailField>
                <DetailField label="error_code">
                  {selectedNode.error_code ?? '无'}
                </DetailField>
                <DetailField label="result_delivery_state">
                  {RESULT_DELIVERY_LABEL[selectedNode.result_delivery_state]}（
                  {selectedNode.result_delivery_state}）
                </DetailField>
                <DetailField label="next_action">
                  {selectedNode.next_action ?? '无'}
                </DetailField>
                <DetailField label="controller">
                  <span>
                    {selectedNode.controller_kind} / {selectedNode.controller_id} / epoch{' '}
                    {selectedNode.controller_epoch}
                  </span>
                </DetailField>
                <DetailField label="child_session_id">
                  {selectedNode.child_session_id === null ? (
                    '未确认'
                  ) : (
                    <code>{selectedNode.child_session_id}</code>
                  )}
                </DetailField>
                <DetailField label="child_request_id">
                  {selectedNode.child_request_id === null ? (
                    '未确认'
                  ) : (
                    <code>{selectedNode.child_request_id}</code>
                  )}
                </DetailField>
                {(
                  [
                    ['created_at', selectedNode.created_at],
                    ['updated_at', selectedNode.updated_at],
                    ['terminal_at', selectedNode.terminal_at],
                    ['result_delivered_at', selectedNode.result_delivered_at],
                  ] as const
                ).map(([label, value]) => (
                  <DetailField key={label} label={label}>
                    {formatTimestamp(value)}
                  </DetailField>
                ))}
              </dl>
              <section className={styles.detailGroup} aria-label="result_summary">
                <h4>委派结果</h4>
                {selectedNode.result_summary === null ? (
                  <p className={styles.hint}>暂无结果摘要。</p>
                ) : (
                  <>
                    <p className={styles.summaryText}>
                      {selectedNode.result_summary.text.length === 0 ? (
                        <span className={styles.hint}>（空摘要）</span>
                      ) : (
                        selectedNode.result_summary.text
                      )}
                    </p>
                    <div className={styles.inlineMeta}>
                      <span hidden={!technical}>truncated：{selectedNode.result_summary.truncated ? '是' : '否'}</span>
                      {selectedNode.result_summary.truncated && (
                        <Badge tone="warning">已截断</Badge>
                      )}
                      <span hidden={!technical}>
                        error_code：{selectedNode.result_summary.error_code ?? '无'}
                      </span>
                    </div>
                  </>
                )}
              </section>
              <section className={styles.detailGroup} aria-label="target_snapshot" hidden={!technical}>
                <h4>target_snapshot</h4>
                <dl className={styles.detailList}>
                  <DetailField label="environment_id">
                    {selectedNode.target_snapshot.environment_id || '（空）'}
                  </DetailField>
                  <DetailField label="instance_id">
                    {selectedNode.target_snapshot.instance_id || '（空）'}
                  </DetailField>
                  <DetailField label="system_account">
                    {selectedNode.target_snapshot.system_account || '（空）'}
                  </DetailField>
                  <DetailField label="directory">
                    <code>{selectedNode.target_snapshot.directory || '（空）'}</code>
                  </DetailField>
                  <DetailField label="canonical_directory">
                    <code>{selectedNode.target_snapshot.canonical_directory || '（空）'}</code>
                  </DetailField>
                  <DetailField label="provider_id">
                    {selectedNode.target_snapshot.provider_id || '（空）'}
                  </DetailField>
                  <DetailField label="model_id">
                    {selectedNode.target_snapshot.model_id || '（空）'}
                  </DetailField>
                  <DetailField label="variant">
                    {selectedNode.target_snapshot.variant || '（空）'}
                  </DetailField>
                </dl>
              </section>
              {csrfToken && (
                <DelegationTakeover
                  key={selectedNode.delegation_id}
                  node={selectedNode}
                  childSessionId={selectedNode.child_session_id}
                  csrfToken={csrfToken}
                  checking={checking}
                  connection={connection}
                  targetStatus={environmentStatuses[selectedNode.target_snapshot.environment_id]}
                  pageDisabledBy404={takeoverUnavailable}
                  onUnavailable={() => setTakeoverUnavailable(true)}
                  onSessionExpired={onSessionExpired}
                  broadcastSource={broadcastSourceRef.current}
                  onRefresh={() => { refreshTree(); onTakeoverRefresh?.() }}
                  onConflict={(reason) => {
                    if (selectedNode.child_session_id) {
                      onSnapshotUpdate?.({ sourceSessionId: sessionId, snapshots: [], knownChildSessionIds: [selectedNode.child_session_id], invalidateChildSessionIds: [selectedNode.child_session_id], reason })
                    }
                  }}
                />
              )}
              {csrfToken && (
                <DelegationCancel
                  key={`cancel-${selectedNode.delegation_id}`}
                  node={selectedNode}
                  isRoot={selectedNode.parent_delegation_id === null}
                  targetStatus={environmentStatuses[selectedNode.target_snapshot.environment_id] ?? null}
                  checking={checking}
                  connection={connection}
                  csrfToken={csrfToken}
                  childSnapshot={selectedNode.child_session_id ? controllerSnapshots[selectedNode.child_session_id] ?? null : null}
                  snapshotBlockedReason={selectedNode.child_session_id && tombstones.has(selectedNode.child_session_id)
                    ? '子会话控制权快照已失效，请刷新调用树。'
                    : selectedNode.child_session_id && staleBlocked.has(selectedNode.child_session_id)
                      ? '控制权状态待核实，请先接管控制权。'
                      : undefined}
                  unsettledScopes={unsettledScopes}
                  onRefresh={() => refreshTree()}
                  onSessionExpired={onSessionExpired}
                  onControllerConflict={(event) => {
                    if (event.reason === 'stale_controller_epoch') {
                      staleControllerRefs.current.set(selectedNode.delegation_id, {
                        childSessionId: selectedNode.child_session_id,
                        controllerKind: selectedNode.controller_kind,
                        controllerId: selectedNode.controller_id,
                        controllerEpoch: selectedNode.controller_epoch,
                      })
                      setStaleControllerVersion((value) => value + 1)
                      return refreshTree()
                    }
                    const invalidate = event.invalidateChildSessionIds?.length
                      ? event.invalidateChildSessionIds
                      : (event.child_session_id ? [event.child_session_id] : selectedChildSessionIds)
                    onSnapshotUpdate?.({ sourceSessionId: sessionId, snapshots: [], knownChildSessionIds: invalidate, invalidateChildSessionIds: invalidate, reason: event.reason })
                  }}
                  broadcastSource={broadcastSourceRef.current}
                />
              )}
              <div className={styles.supplementGroup}>
                <DelegationSupplement
                  technical={technical}
                  key={`supplement-${selectedNode.delegation_id}`}
                  node={selectedNode}
                  targetEnvironmentId={selectedNode.target_snapshot.environment_id || null}
                  environmentStatuses={environmentStatuses}
                  checking={checking}
                  connection={connection}
                  csrfToken={csrfToken}
                  childSnapshot={selectedNode.child_session_id ? controllerSnapshots[selectedNode.child_session_id] ?? null : null}
                  tombstonedChildSessionIds={tombstonedChildSessionIds}
                  onRefresh={refreshTreeForSupplement}
                  onSessionExpired={onSessionExpired}
                  onControllerConflict={(event) => {
                    if (event.reason === 'stale_controller_epoch') {
                      staleControllerRefs.current.set(selectedNode.delegation_id, {
                        childSessionId: selectedNode.child_session_id,
                        controllerKind: selectedNode.controller_kind,
                        controllerId: selectedNode.controller_id,
                        controllerEpoch: selectedNode.controller_epoch,
                      })
                      setStaleControllerVersion((value) => value + 1)
                      return refreshTree()
                    }
                    const invalidate = event.invalidateChildSessionIds?.length
                      ? event.invalidateChildSessionIds
                      : (event.child_session_id ? [event.child_session_id] : selectedChildSessionIds)
                    onSnapshotUpdate?.({
                      sourceSessionId: sessionId,
                      snapshots: [],
                      knownChildSessionIds: invalidate,
                      invalidateChildSessionIds: invalidate,
                      reason: event.reason,
                    })
                  }}
                  broadcastSource={broadcastSourceRef.current}
                />
              </div>
              <section className={styles.detailGroup} aria-label="cancel_operations" hidden={!technical}>
                <h4>cancel_operations</h4>
                {selectedNode.cancel_operations.length === 0 ? (
                  <p className={styles.hint}>无取消操作记录。</p>
                ) : (
                  <ul className={styles.recordList} aria-label="cancel_operations 列表">
                    {selectedNode.cancel_operations.map((operation) => (
                      <li key={operation.cancel_id} className={styles.recordItem}>
                        <div className={styles.inlineMeta}>
                          <code>{operation.cancel_id}</code>
                          <span>
                            scope {labelOrRaw(CANCEL_SCOPE_LABEL, operation.scope)}
                          </span>
                          <span>
                            status {labelOrRaw(CANCEL_STATUS_LABEL, operation.status)}
                          </span>
                          <span>expected_controller_epoch {operation.expected_controller_epoch}</span>
                          <span>error_code：{operation.error_code ?? '无'}</span>
                        </div>
                        {operation.targets.length === 0 ? (
                          <p className={styles.hint}>无 targets。</p>
                        ) : (
                          <ul className={styles.targetList} aria-label="cancel targets">
                            {operation.targets.map((target) => (
                              <li key={target.delegation_id}>
                                <code>{target.delegation_id}</code>
                                <span>
                                  {' '}
                                  outcome {labelOrRaw(CANCEL_OUTCOME_LABEL, target.outcome)}
                                </span>
                              </li>
                            ))}
                          </ul>
                        )}
                        <div className={styles.inlineMeta}>
                          <span>created_at：{formatTimestamp(operation.created_at)}</span>
                          <span>updated_at：{formatTimestamp(operation.updated_at)}</span>
                        </div>
                      </li>
                    ))}
                  </ul>
                )}
              </section>
            </div>
          )}
        </section>
      </div>
    </aside>
  )
}
