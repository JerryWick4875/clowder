interface Change {
  side: 'removed' | 'added'
  number: number
  line: string
}

// At most 2001 × 2001 cells (under 8 MiB) and 4000 rendered rows.
const maxLines = 2000
const maxDiffBytes = 512 * 1024

function lines(text: string) {
  const result: string[] = []
  let start = 0
  for (const match of text.matchAll(/\r\n?|\n/g)) {
    if (result.length === maxLines) return null
    const end = match.index + match[0].length
    result.push(text.slice(start, end))
    start = end
  }
  if (start < text.length) result.push(text.slice(start))
  return result.length <= maxLines ? result : null
}

export function fileDraftDiff(original: string, draft: string): {
  changes?: Change[]
  limit?: 'lines' | 'bytes'
} {
  if (original === draft) return { changes: [] }
  const before = lines(original)
  const after = lines(draft)
  if (!before || !after) return { limit: 'lines' }

  // Intern complete lines (including endings) so each comparison costs O(1).
  const ids = new Map<string, number>()
  function id(line: string) {
    if (!ids.has(line)) ids.set(line, ids.size)
    return ids.get(line)!
  }
  const left = before.map(id)
  const right = after.map(id)
  // Longest common subsequence length for each pair of suffixes.
  const lengths = Array.from({ length: before.length + 1 }, () => new Uint16Array(after.length + 1))
  for (let i = before.length - 1; i >= 0; i--) {
    const row = lengths[i]!
    const next = lengths[i + 1]!
    for (let j = after.length - 1; j >= 0; j--) {
      row[j] = left[i] === right[j] ? 1 + next[j + 1]! : Math.max(next[j]!, row[j + 1]!)
    }
  }
  const changes: Change[] = []
  let i = 0
  let j = 0
  while (i < before.length || j < after.length) {
    if (left[i] === right[j]) {
      i++
      j++
    } else if (j === after.length || (i < before.length && lengths[i + 1]![j]! >= lengths[i]![j + 1]!)) {
      changes.push({ side: 'removed', number: i + 1, line: before[i++]! })
    } else {
      changes.push({ side: 'added', number: j + 1, line: after[j++]! })
    }
  }
  const bytes = new TextEncoder().encode(changes.map(change => change.line).join('')).length
  if (bytes > maxDiffBytes) return { limit: 'bytes' }
  if (bytes === maxDiffBytes) return { changes, limit: 'bytes' }
  return { changes, limit: Math.max(before.length, after.length) === maxLines ? 'lines' : undefined }
}
