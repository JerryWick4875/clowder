import type { ReactNode } from 'react'
import { Badge } from '@clowder/ui'
import styles from './DelegationProgress.module.css'

export interface DelegationResultSummary {
  text: string
  truncated: boolean
  error_code: string | null
}

export const TERMINAL_LABEL = {
  succeeded: '已完成',
  failed: '失败',
  cancelled: '已取消',
  incomplete: '未确认完成',
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

export function parseResultSummary(value: unknown): DelegationResultSummary | null | undefined {
  if (value === null) return null
  if (
    !isRecord(value) ||
    typeof value.text !== 'string' ||
    typeof value.truncated !== 'boolean' ||
    !(value.error_code === null || typeof value.error_code === 'string')
  ) return undefined
  return { text: value.text, truncated: value.truncated, error_code: value.error_code }
}

export interface ParentResult {
  childId: string | null
  requestId: string
  id: string
  seq: number
  created_at?: number
  state: keyof typeof TERMINAL_LABEL
  summary: DelegationResultSummary | null
}

function isTerminal(value: unknown): value is ParentResult['state'] {
  return typeof value === 'string' && Object.hasOwn(TERMINAL_LABEL, value)
}

// The server records the child request ID, which has no matching parent turn.
export function parentResults(events: { event: unknown; request_id: string; seq: number; created_at?: number }[]) {
  const results = new Map<string, ParentResult>()
  for (const { event, seq, created_at, request_id } of events) {
    if (!isRecord(event) || event.kind !== 'delegation_result') continue
    const { delegation_id: id, state } = event
    if (typeof id !== 'string' || !id || !isTerminal(state)) continue
    const summary = parseResultSummary(event.summary)
    const childId = typeof event.child_session_id === 'string' ? event.child_session_id : null
    if (summary !== undefined) results.set(id, { id, seq, created_at, state, summary, childId, requestId: request_id })
  }
  return [...results.values()].sort((a, b) => a.seq - b.seq)
}

function earlierServerTime(result?: number, request?: number): boolean {
  return result !== undefined && request !== undefined &&
    Number.isSafeInteger(result) && Number.isSafeInteger(request) &&
    result > 0 && result < request
}

// A parent turn renders as one block. Place earlier results before the
// block containing newer output, preserving the server's request order.
export function withParentResults<T extends { request_id: string; created_at?: number }>(
  requests: T[],
  events: { request_id: string; seq: number }[],
  results: ParentResult[],
): (T | ParentResult[])[] {
  if (!results.length) return requests
  const lastSeq = new Map(events.map((event) => [event.request_id, event.seq]))
  const timeline: (T | ParentResult[])[] = []
  let next = 0
  let nextKnown = 0
  for (const [index, request] of requests.entries()) {
    // Missing events never let a timestamp override a later turn's sequence.
    nextKnown = Math.max(nextKnown, index)
    while (nextKnown < requests.length && !lastSeq.has(requests[nextKnown]!.request_id)) nextKnown += 1
    const seq = nextKnown < requests.length ? lastSeq.get(requests[nextKnown]!.request_id) : undefined
    const start = next
    while (next < results.length) {
      const result = results[next]!
      if (seq !== undefined && result.seq >= seq) break
      if (nextKnown !== index && !earlierServerTime(result.created_at, request.created_at)) break
      next += 1
    }
    if (next > start) timeline.push(results.slice(start, next))
    timeline.push(request)
  }
  if (next < results.length) timeline.push(results.slice(next))
  return timeline
}

export function DelegationProgress({ results, renderDiff }: {
  results: ParentResult[]
  renderDiff?: (result: ParentResult) => ReactNode
}) {
  if (!results.length) return null
  return (
    <section className={styles.progress} aria-label="委派结果">
      <strong>委派结果</strong>
      {results.map(result => {
        const { id, state, summary } = result
        return (
          <article key={id}>
            <header>
              <details><summary>委派编号</summary><code>{id}</code></details>
              <Badge tone={state === 'succeeded' ? 'success' : state === 'failed' ? 'danger' : 'neutral'}>
                {TERMINAL_LABEL[state]}
              </Badge>
              <span>已回传到父会话</span>
            </header>
            <p>{summary?.text || '暂无结果摘要。'}</p>
            {summary?.truncated && <Badge tone="warning">摘要已截断</Badge>}
            {renderDiff?.(result)}
          </article>
        )
      })}
      <small>这里显示回传时的结果。摘要不会自动发送给父 Agent，最新进度请查看调用树。</small>
    </section>
  )
}
