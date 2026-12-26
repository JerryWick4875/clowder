import { Button, Table } from '@clowder/ui'
import { Copy } from 'lucide-react'
import { memo, useState, type ReactNode } from 'react'
import styles from './AgentReply.module.css'

function CopyBar({ code, language }: { code: string; language: string }) {
  const [state, setState] = useState<'idle' | 'copying' | 'copied' | 'failed'>('idle')
  const busy = state === 'copying'
  async function copy() {
    if (busy) return
    setState('copying')
    try {
      await navigator.clipboard.writeText(code)
      setState('copied')
    } catch {
      setState('failed')
    }
  }

  return (
    <div className={styles.bar}>
      <span>{language || '代码'}</span>
      <span role="status">
        {busy && '正在复制…'}
        {state === 'copied' && '已复制'}
        {state === 'failed' && '无法访问剪贴板，请手动选择代码复制'}
      </span>
      <Button variant="quiet" aria-disabled={busy} aria-busy={busy} onClick={copy}>
        <Copy aria-hidden />
        复制代码
      </Button>
    </div>
  )
}

// Produce only text and explicit React elements. Images and HTML stay literal.
function inline(line: string) {
  const parts: ReactNode[] = []
  let next = 0
  for (const match of line.matchAll(/!?\[([^[\]]+)\]\(([^()\s]+)\)|\*\*([^*]+)\*\*|`([^`]+)`/g)) {
    const [raw, label, url, strong, code] = match
    const key = match.index
    parts.push(line.slice(next, key))
    next = key + raw.length
    if (strong) {
      parts.push(<strong key={key}>{strong}</strong>)
    } else if (code) {
      parts.push(<code key={key}>{code}</code>)
    } else if (url && !raw.startsWith('!') && /^https?:\/\//i.test(url) && URL.canParse?.(url)) {
      parts.push(
        <a key={key} href={url} target="_blank" rel="noopener noreferrer">{label}</a>,
      )
    } else {
      parts.push(raw)
    }
  }
  parts.push(line.slice(next))
  return parts
}

const bullet = /^ {0,3}[-+*]\s+(.+)$/
const numbered = /^ {0,3}(\d{1,9})[.)]\s+(.+)$/

function cells(line: string) {
  return line.trim().replace(/^\||\|$/g, '').split('|').map((cell) => cell.trim())
}

function tableHeader(line: string, divider: string) {
  if (!line.includes('|') || !divider.includes('|')) return
  const columns = cells(line)
  const rules = cells(divider)
  // The shared Table uses column titles as keys. Leave ambiguous tables literal.
  if (
    columns.length === rules.length && new Set(columns).size === columns.length &&
    rules.every((rule) => /^:?-+:?$/.test(rule))
  ) return columns
}

const fence = /^ {0,3}(`{3,}|~{3,})([^\r\n]*)$/

export const AgentReply = memo(function AgentReply({ text }: { text: string }) {
  // Keep line endings on the source lines, including CRLF and trailing blank lines.
  const lines = text.split(/(?<=\n)/)
  const blocks: ReactNode[] = []
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]!.replace(/\r?\n$/, '')
    const opening = fence.exec(line)
    if (opening) {
      const marker = opening[1]!
      const start = i
      while (++i < lines.length) {
        const closing = fence.exec(lines[i]!.trimEnd())
        if (closing && closing[1]!.startsWith(marker) && !closing[2]) break
      }
      // Keep the same scroll container as the fence closes, including its horizontal offset.
      const closed = i < lines.length
      const language = opening[2]!.trim()
      const code = lines.slice(closed ? start + 1 : start, i).join('')
      blocks.push(
        <div key={start} className={styles.block}>
          {closed && <CopyBar key={code} language={language} code={code} />}
          <pre
            className={closed ? undefined : styles.pending}
            aria-label={closed ? language || '代码' : '未闭合代码块原文'}
            tabIndex={0}
          >
            {closed ? <code>{code}</code> : code}
          </pre>
        </div>,
      )
    } else if (line.trim()) {
      const start = i
      const columns = tableHeader(line, lines[i + 1] ?? '')
      const ordered = numbered.exec(line)
      if (columns) {
        const rows: ReactNode[][] = []
        i++
        while (lines[i + 1]?.includes('|') && !fence.test(lines[i + 1]!.trimEnd())) {
          const row = cells(lines[i + 1]!)
          if (row.length !== columns.length) break
          rows.push(row.map(inline))
          i++
        }
        blocks.push(<Table key={start} label="回复表格" columns={columns} rows={rows} />)
      } else if (ordered || bullet.test(line)) {
        const items = []
        const pattern = ordered ? numbered : bullet
        while (i < lines.length) {
          const match = pattern.exec(lines[i]!.replace(/\r?\n$/, ''))
          if (!match) break
          items.push(<li key={i}>{inline(match.at(-1)!)}</li>)
          i++
        }
        i--
        blocks.push(ordered
          ? <ol key={start} start={Number(ordered[1])}>{items}</ol>
          : <ul key={start}>{items}</ul>)
      } else {
        blocks.push(<p key={i}>{inline(line)}</p>)
      }
    }
  }
  return <div className={styles.reply}>{blocks}</div>
})
