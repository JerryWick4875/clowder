import { expect, test } from 'vitest'
import { fileDraftDiff } from '../src/fileDraftDiff'

test('按实际行数限制两侧文本，末尾换行不另算一行，原文未变时无需对齐', () => {
  const limit = '\r\n'.repeat(2000)
  expect(fileDraftDiff(limit, limit.slice(2))).toEqual({
    changes: [{ side: 'removed', number: 2000, line: '\r\n' }], limit: 'lines',
  })
  expect(fileDraftDiff(limit + 'x', '')).toEqual({ limit: 'lines' })
  expect(fileDraftDiff('', '\n'.repeat(524288))).toEqual({ limit: 'lines' })
  expect(fileDraftDiff(limit + 'x', limit + 'x')).toEqual({ changes: [] })
})

test('展示预算只计算增删行的 UTF-8 字节，含原始换行，超过 512 KiB 不返回部分结果', () => {
  const removed = 'x'.repeat(524283) + '\r\n'
  const shared = 'z\n'
  const exact = fileDraftDiff(shared + removed, shared + '中')
  expect(exact.limit).toBe('bytes')
  expect(exact.changes).toHaveLength(2)
  expect(fileDraftDiff(shared + removed, shared + '中\n')).toEqual({ limit: 'bytes' })
  expect(fileDraftDiff('', 'a\nb\n').changes).toEqual([
    { side: 'added', number: 1, line: 'a\n' },
    { side: 'added', number: 2, line: 'b\n' },
  ])
})
