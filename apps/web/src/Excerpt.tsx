import { Button, Input } from '@clowder/ui'
import { useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import type { ChatReference } from './Chat'
import { confirmContext, excerptLines, previewContext, type PreviewInput } from './ContextPreview'
import styles from './Excerpt.module.css'

export type ExcerptSelection = NonNullable<PreviewInput['selection']>
export type CopyExcerpt = (range: Omit<ExcerptSelection, 'device'>) => void
export type RenderExcerpt = (
  range: Omit<ExcerptSelection, 'device'>,
  cancel: () => void,
  reference: ChatReference,
) => ReactNode

export function PreviewContent({ label, numberedText, children }: {
  label: string
  numberedText?: string
  children: ReactNode
}) {
  // One decorative gutter even for large files. Generated text stays out of copied source.
  const numbers = useMemo(() => numberedText &&
    excerptLines(numberedText).map((_, index) => index + 1).join('\n'), [numberedText])
  return (
    <div className={styles.content} role="region" aria-label={label} tabIndex={0}>
      {numbers && <span aria-hidden="true" data-lines={numbers} />}
      {children}
    </div>
  )
}

export function ExcerptRange({ source, reference, render, onCopy }: {
  source: ExcerptSelection['source']
  reference: ChatReference
  render?: RenderExcerpt
  onCopy?: CopyExcerpt
}) {
  const hint = useId()
  const count = useMemo(() => excerptLines(source.content ?? '').length, [source.content])
  const [start, setStart] = useState('1')
  const [end, setEnd] = useState('1')
  const [open, setOpen] = useState(false)
  const range = { source, startLine: Number(start), endLine: Number(end) }
  return (
    <div className={styles.picker}>
      <small id={hint}>
        {onCopy ? '仅带回文本副本，需在父会话确认发送。' : '加入草稿引用仅核对版本。'}
        按左侧预览行号选取原文，共 {count} 行。
        {reference.kind === 'diff' && '请勿使用补丁中 @@ 标注的文件行号。'}
      </small>
      <div className={styles.row}>
        <Input label="起始行" aria-describedby={hint} type="number" min={1} max={count} value={start} onChange={event => setStart(event.target.value)} />
        <Input label="结束行" aria-describedby={hint} type="number" min={1} max={count} value={end} onChange={event => setEnd(event.target.value)} />
        <Button onClick={() => onCopy ? onCopy(range) : setOpen(true)}>
          {onCopy ? '带回副本并预览' : '预览片段消息'}
        </Button>
      </div>
      {open && render?.(range, () => setOpen(false), reference)}
    </div>
  )
}

const reasons = {
  unavailable: '内容不完整，请重新读取。',
  invalid_range: '请选择有效的连续行，行号从 1 开始。',
  stale: '目标、草稿或来源已变化，请重新预览。',
  invalid_text: '消息包含无效字符，请修改草稿或重新选行。',
  too_long: '消息超过 6000 字节，请缩小选取范围或修改草稿。',
}

export function ExcerptConfirmation({ input, cancel, send, error }: {
  input: PreviewInput
  cancel: () => void
  send: (text: string) => void
  error?: string
}) {
  const [preview] = useState(() => previewContext(input))
  const dialog = useRef<HTMLDialogElement>(null)
  const consumed = useRef(false)
  useLayoutEffect(() => {
    const element = dialog.current!
    element.showModal()
    return () => element.close()
  }, [])
  const result = preview.ok ? confirmContext(preview, input) : preview
  const [invalid, setInvalid] = useState('')
  const message = invalid || error || (!result.ok && reasons[result.reason ?? 'unavailable'])
  // A transient change still consumes the old confirmation, even if undone.
  if (!invalid && message) setInvalid(message)

  return (
    <dialog ref={dialog} className={styles.dialog} aria-label="确认片段消息" onCancel={cancel}>
      <h2>确认片段消息</h2>
      {message ? <p role="alert">{message}</p> : result.ok && result.selection && (
        <>
          <p>来源 · {result.selection.device} · {result.selection.kind === 'file' ? '文件' :
            result.selection.diffScope === 'staged' ? '已暂存差异' : '未暂存差异'} · {result.selection.path || '全部改动'} · 第 {result.selection.startLine}–{result.selection.endLine} 行</p>
          <p>接收方 · {result.target.device} · {result.target.systemAccount} · {result.target.sessionId}</p>
          <p>完整消息将写入对话历史并交给所选工具。</p>
          <p>{result.selection.copy
            ? '这是跨会话文本副本，接收方无法重新核对来源版本。'
            : '发送时会核对整项引用。'}</p>
          <pre aria-label="完整消息" tabIndex={0}>{result.text}</pre>
        </>
      )}
      <div className={styles.row}>
        <Button onClick={cancel}>取消发送</Button>
        {!message && result.ok && result.selection && (
          <Button variant="primary" onClick={() => {
            if (consumed.current) return
            consumed.current = true
            cancel()
            send(result.text)
          }}>确认发送</Button>
        )}
      </div>
    </dialog>
  )
}
