import { Badge, Button } from '@clowder/ui'
import { memo, useCallback, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState, type RefObject } from 'react'
import { fileDraftDiff } from './fileDraftDiff'
import styles from './SessionFiles.module.css'

const maxBytes = 512 * 1024
const encoder = new TextEncoder()

// Match the read contract. TextEncoder would replace unpaired surrogates.
export function validFileText(text: string, size?: number | null) {
  if (text.length > maxBytes || text.includes('\0') || /\p{Surrogate}/u.test(text)) return false
  const bytes = encoder.encode(text).length
  return bytes <= maxBytes && (size === undefined || bytes === size)
}

function normalize(text: string) {
  return text.replace(/\r\n?/g, '\n')
}

// A textarea only exposes LF. Keep both untouched spans byte-for-byte,
// including mixed endings. Use the file's first ending for new lines.
function edit(raw: string, previous: string, next: string, caret: number, ending: string) {
  if (!raw.includes('\r') && ending === '\n') return next
  // Anchor the suffix at the caret first so inserting a duplicate line
  // does not consume the original line and swap their endings.
  let tail = 0
  while (tail < next.length - caret && tail < previous.length &&
    previous[previous.length - tail - 1] === next[next.length - tail - 1]) tail++
  let start = 0
  while (start < caret && start < previous.length - tail && previous[start] === next[start]) start++
  let left = 0
  for (let i = 0; i < start; i++) left += raw.startsWith('\r\n', left) ? 2 : 1
  let right = raw.length
  for (let i = 0; i < tail; i++) right -= raw[right - 1] === '\n' && raw[right - 2] === '\r' ? 2 : 1
  const replaced = raw.slice(left, right).match(/\r\n?|\n/g)
  let index = 0
  const insert = next.slice(start, next.length - tail).replace(/\n/g, () => replaced?.[index++] ?? ending)
  return raw.slice(0, left) + insert + raw.slice(right)
}

interface DraftHistory {
  changes: { at: number; before: Uint8Array; after: Uint8Array; delta: number }[]
  cursor: number
}

// Only mixed endings need information that the browser's LF-only history loses.
// Bound both the number of splices and the total size of the changed fragments.
function remember(history: DraftHistory, previous: string, next: string, delta: number) {
  if (previous === next) return
  let at = 0
  while (previous[at] === next[at]) at++
  let tail = 0
  while (tail < Math.min(previous.length, next.length) - at &&
    previous[previous.length - tail - 1] === next[next.length - tail - 1]) tail++
  // Encode whole code points into independent buffers. String slices may
  // otherwise keep the entire backing file alive for one small edit.
  if (/[\uD800-\uDBFF]/.test(previous.charAt(at - 1))) at--
  if (/[\uDC00-\uDFFF]/.test(previous.charAt(previous.length - tail))) tail--
  const { changes } = history
  changes.length = history.cursor
  changes.push({
    at,
    delta,
    before: encoder.encode(previous.slice(at, previous.length - tail)),
    after: encoder.encode(next.slice(at, next.length - tail)),
  })
  let remaining = 4 * maxBytes
  for (let i = changes.length - 1; i >= 0; i--) {
    const change = changes[i]!
    remaining -= change.before.length + change.after.length
    if (remaining < 0 || changes.length - i > 1024) {
      changes.splice(0, i + 1)
      break
    }
  }
  history.cursor = changes.length
}

function replay(history: DraftHistory, raw: string, length: number, target: string, undo: boolean) {
  const decoder = new TextDecoder('utf-8', { ignoreBOM: true })
  let cursor = history.cursor
  // One browser undo or redo can combine several input events.
  while (undo ? cursor > 0 : cursor < history.changes.length) {
    const { at, before, after, delta } = history.changes[undo ? cursor - 1 : cursor]!
    cursor += undo ? -1 : 1
    length += undo ? -delta : delta
    const remove = decoder.decode(undo ? after : before)
    const insert = decoder.decode(undo ? before : after)
    raw = raw.slice(0, at) + insert + raw.slice(at + remove.length)
    if (length === target.length && normalize(raw) === target) {
      history.cursor = cursor
      return raw
    }
  }
  return null
}

export type DraftGuard = RefObject<boolean | null>

export function useFileDraftGuard(parent?: DraftGuard) {
  const local = useRef<boolean>(false)
  const guard = parent ?? local
  const canLeave = useCallback(() => !guard.current || window.confirm(
    '临时副本尚未保存。确定放弃修改并离开吗？选择“取消”留在当前页继续编辑。',
  ), [guard])
  return { guard, canLeave }
}

type CheckResult = { content: string } | { error: string }

export function FileDraft({ path, original, cancel, guard, reread }: {
  guard: DraftGuard
  path: string
  original: string
  cancel: () => void
  reread: (signal: AbortSignal) => Promise<CheckResult>
}) {
  const editor = useRef<HTMLTextAreaElement>(null)
  const [view, setView] = useState<'edit' | 'draft' | 'disk'>('edit')
  const [check, setCheck] = useState<CheckResult | 'loading' | null>(null)
  const request = useRef<AbortController | null>(null)
  const disk = check && check !== 'loading' && 'content' in check ? check.content : null
  const [text, setText] = useState(original)
  const [error, setError] = useState('')
  const initial = useMemo(() => normalize(original), [original])
  const value = useMemo(() => normalize(text), [text])
  const ending = useMemo(() => original.match(/\r\n?|\n/)?.[0] ?? '\n', [original])
  const mixed = useMemo(() => initial.replaceAll('\n', ending) !== original, [initial, ending, original])
  const history = useRef<DraftHistory>({ changes: [], cursor: 0 })
  const dirty = text !== original

  useLayoutEffect(() => () => request.current?.abort(), [])

  async function checkFile() {
    if (check === 'loading') {
      request.current?.abort()
      setCheck(null)
      return
    }
    if (view === 'disk') setView('edit')
    setCheck('loading')
    const controller = new AbortController()
    request.current = controller
    const result = await reread(controller.signal)
    if (!controller.signal.aborted) setCheck(result)
  }

  function change(input: HTMLTextAreaElement, inputType: string) {
    const limit = '仅支持不含空字符且不超过 512 KiB 的 UTF-8 文本。'
    if (input.value.length > maxBytes) return setError(limit)
    if (mixed && (inputType === 'historyUndo' || inputType === 'historyRedo')) {
      const restored = replay(history.current, text, value.length, input.value, inputType === 'historyUndo')
      if (restored === null) return setError('无法核对历史换行，已保留当前修改。')
      setError('')
      setText(restored)
      return
    }
    const next = input.value === initial
      ? original
      : edit(text, value, input.value, input.selectionStart, ending)
    if (!validFileText(next)) return setError(limit)
    // Removing the text between a bare CR and LF would collapse two lines.
    if (normalize(next) !== input.value) return setError('两处换行会合并，请同时选中它们再修改。')
    if (mixed) remember(history.current, text, next, input.value.length - value.length)
    setError('')
    setText(next)
  }

  // Keep the textarea mounted so selection and native undo survive a round trip.
  useEffect(() => {
    if (view === 'edit') editor.current?.focus()
  }, [view])

  // Only expose the leave decision to the surrounding navigation, never the text.
  useImperativeHandle(guard, () => dirty, [dirty])
  useEffect(() => {
    if (!dirty) return
    const warn = (event: BeforeUnloadEvent) => event.preventDefault()
    window.addEventListener('beforeunload', warn)
    return () => window.removeEventListener('beforeunload', warn)
  }, [dirty])
  return (
    <>
      <div className={styles.previewHeader}>
        <p className={styles.previewPath}><code>{path}</code></p>
        <Button onClick={() => setView(view === 'draft' ? 'edit' : 'draft')}>
          {view === 'draft' ? '返回编辑' : '查看改动'}
        </Button>
        <Button onClick={cancel}>取消编辑</Button>
      </div>
      <div className={styles.previewHeader} role="status">
        <span className={styles.meta}>临时副本 · 仅在本页，不写入文件</span>
        {dirty && <Badge tone="warning">尚未保存</Badge>}
      </div>
      <div className={styles.previewHeader}>
        <Button onClick={checkFile}>{check === 'loading' ? '取消核对' : '核对磁盘内容'}</Button>
        {disk !== null && disk !== original && (
          <Button onClick={() => setView(view === 'disk' ? 'edit' : 'disk')}>
            {view === 'disk' ? '返回编辑' : '查看磁盘改动'}
          </Button>
        )}
      </div>
      {check === 'loading' && <p role="status">正在重新读取文件…</p>}
      {disk !== null && <p role="status">本次读取的内容与原文{disk === original ? '相同' : '不同'}。</p>}
      {check && check !== 'loading' && 'error' in check && (
        <p className={styles.errorText} role="alert">本次无法核对。{check.error}</p>
      )}
      {error && (
        <p className={styles.errorText} role="alert">
          本次输入未采用。{error}
        </p>
      )}
      <textarea
        className={styles.editor}
        aria-label="临时副本"
        autoComplete="off"
        autoCapitalize="off"
        spellCheck={false}
        ref={editor}
        hidden={view !== 'edit'}
        value={value}
        onChange={event => change(event.currentTarget, (event.nativeEvent as InputEvent).inputType)}
      />
      {view === 'draft' && <DraftDiff original={original} draft={text} label="临时副本" />}
      {view === 'disk' && disk !== null && <DraftDiff original={original} draft={disk} label="本次磁盘内容" />}
    </>
  )
}

const DraftDiff = memo(function DraftDiff({ original, draft, label }: { original: string; draft: string; label: string }) {
  const { changes, limit } = fileDraftDiff(original, draft)
  const boundary = limit === 'bytes' ? '增删行合计 512 KiB' : '每份文本 2000 行'
  if (!changes) return (
    <p className={styles.truncationNote} role="status">
      超出预览上限（{boundary}），未显示改动。可返回编辑。
    </p>
  )
  if (!changes.length) return <p role="status">与读取时的原文相同。</p>
  return (
    <section className={styles.draftDiff} aria-label={`读取时原文与${label}的改动`}>
      <p className={styles.meta}>− 读取时原文　+ {label}（仅显示改动行）</p>
      {limit && <p role="status">已达到预览上限（{boundary}），改动已完整显示。</p>}
      <ul tabIndex={0} aria-label="改动行">
        {changes.map(({ side, number, line }) => {
          const ending = line.endsWith('\r\n') ? 'CRLF' : line.endsWith('\r') ? 'CR' : line.endsWith('\n') ? 'LF' : '末尾无换行'
          return (
            <li key={side + number} className={styles[side]}>
              <span>{side === 'removed' ? '−' : '+'} {number} </span>
              <code>{line.replace(/\r?\n$|\r$/, '')}</code>
              <span className={styles.meta}> {ending}</span>
            </li>
          )
        })}
      </ul>
    </section>
  )
})
