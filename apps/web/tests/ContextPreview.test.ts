import { expect, test } from 'vitest'
import { confirmContext, previewContext } from '../src/ContextPreview'

const target = {
  sessionId: 's1',
  device: '书房',
  systemAccount: 'dev',
  environmentId: 'env1',
  instanceId: 'i1',
  generation: 3,
}
const draft = { text: '  说明\r\n\t', version: 8 }

test('reference_only_keeps_text', () => {
  const reference = {
    kind: 'file',
    path: file.path,
    digest: file.digest,
    binding,
    diff_scope: null,
    baseline: null,
  }
  const withReference = { ...draft, references: [reference] }
  expect(previewContext({ draft: withReference, target, selection: null })).toEqual({
    ok: true,
    text: '  说明\r\n\t',
    draft,
    target,
    selection: null,
  })
})

const binding = {
  session_id: 's1',
  account: 'owner',
  environment_id: 'env1',
  instance_id: 'i1',
  system_account: 'dev',
  connection_generation: 3,
  root: '/private/project',
}
const file = {
  status: 'ready',
  contentKind: 'text',
  content: '省略\n中😀\r\n  二\t\r\n末行',
  complete: true,
  truncated: false,
  digest: 'a'.repeat(64),
  binding,
  path: 'src/a.ts',
} as const
const selection = { device: '书房', source: file, startLine: 2, endLine: 3 }
const input = { draft, target, selection }

test('selected_lines_preserve_crlf', () => {
  expect(previewContext(input)).toMatchObject({
    ok: true,
    target,
    draft,
    selection: {
      device: '书房',
      path: 'src/a.ts',
      kind: 'file',
      copy: false,
      startLine: 2,
      endLine: 3,
      digest: file.digest,
      sessionId: 's1',
      generation: 3,
      excerpt: '中😀\r\n  二\t\r\n',
    },
    text: '  说明\r\n\t\n\n{"device":"书房","path":"src/a.ts","start_line":2,"end_line":3,"kind":"file","copy":false}\n中😀\r\n  二\t\r\n',
  })
})

test('utf8_budget_exact', () => {
  // 5888 draft bytes plus 112 bytes of separators, label and excerpt.
  const text = '😀'.repeat(1472)
  const preview = previewContext({ ...input, draft: { ...draft, text } })
  expect(preview.ok && new TextEncoder().encode(preview.text).length).toBe(6000)
  expect(previewContext({ ...input, draft: { ...draft, text: text + ' ' } })).toEqual({
    ok: false,
    reason: 'too_long',
  })
})

test('stale_selection_rejected', () => {
  const preview = previewContext(input)
  if (!preview.ok) throw new Error(preview.reason)
  expect(confirmContext(preview, input)).toBe(preview)
  for (const changed of [
    { draft: { ...draft, version: 9 } },
    { draft: { ...draft, text: 'new' } },
    { target: { ...target, sessionId: 's2' } },
    { target: { ...target, generation: 4 } },
    { target: { ...target, systemAccount: 'other' } },
    { selection: null },
    { selection: { ...selection, startLine: 1 } },
    { selection: { ...selection, endLine: 4 } },
    ...[
      { digest: 'b'.repeat(64) },
      { path: 'other.ts' },
      { contentKind: 'diff' as const, scope: 'staged' as const },
      { binding: { ...binding, session_id: 's3' } },
      { binding: { ...binding, connection_generation: 4 } },
    ].map((change) => ({ selection: { ...selection, source: { ...file, ...change } } })),
  ]) {
    expect(confirmContext(preview, { ...input, ...changed })).toEqual({
      ok: false,
      reason: 'stale',
    })
  }
})

test('a cross-session diff is a text copy, even on the same device', () => {
  const diff = {
    ...file,
    contentKind: 'diff',
    scope: 'staged',
    path: '',
    content: '@@\n+新行',
    binding: { ...binding, session_id: 'child' },
  } as const
  const selected = { ...selection, source: diff, endLine: 2 }
  const copy = { ...input, selection: selected, draft: { text: '', version: 0 } }
  const preview = previewContext(copy)
  if (!preview.ok) throw new Error(preview.reason)
  expect(preview).toMatchObject({
    target,
    text: '\n\n{"device":"书房","path":"","start_line":2,"end_line":2,"kind":"diff","copy":true}\n+新行',
    selection: { sessionId: 'child', diffScope: 'staged', copy: true, excerpt: '+新行' },
  })
  expect(preview).not.toHaveProperty('references')
  expect(preview.selection).not.toHaveProperty('binding')
  expect(
    confirmContext(preview, {
      ...copy,
      selection: { ...selected, source: { ...diff, scope: 'unstaged' } },
    }),
  ).toEqual({ ok: false, reason: 'stale' })
})

test.each([
  { status: 'loading' },
  { status: 'error' },
  { content: null },
  { truncated: true },
  { complete: false },
  { contentKind: 'binary' },
  { contentKind: 'invalid_utf8' },
  { contentKind: 'diff' },
  { binding: null },
  { digest: null },
  { digest: 'broken' },
] as const)('unavailable source %o cannot be selected or confirmed', (change) => {
  const current = { ...input, selection: { ...selection, source: { ...file, ...change } } }
  expect(previewContext(current)).toEqual({ ok: false, reason: 'unavailable' })
  const preview = previewContext(input)
  if (!preview.ok) throw new Error(preview.reason)
  expect(confirmContext(preview, current)).toEqual({ ok: false, reason: 'stale' })
})

test.each([
  [0, 1],
  [2, 1],
  [-1, 1],
  [1.1, 2],
  [1, 1.5],
  [NaN, 1],
  [1, Infinity],
  [1, 3],
  [3, 3],
])('invalid lines %s to %s never clip or select a phantom last line', (startLine, endLine) => {
  const source = { ...file, content: 'A\rB\r\n\n' }
  expect(previewContext({ ...input, selection: { ...selection, startLine, endLine, source } })).toEqual({
    ok: false,
    reason: 'invalid_range',
  })
})

test('empty files have no selectable lines and blank LF lines do', () => {
  const first = { ...selection, startLine: 1, endLine: 1 }
  const line = (content: string) =>
    previewContext({ ...input, selection: { ...first, source: { ...file, content } } })
  expect(line('')).toEqual({ ok: false, reason: 'invalid_range' })
  expect(line('\n')).toMatchObject({ selection: { excerpt: '\n' } })
  expect(line('a\rb\n')).toMatchObject({ selection: { excerpt: 'a\rb\n' } })
})

test.each(['\0', '\ud800', '\udfff'])('unsendable text is rejected without replacement (%j)', (bad) => {
  const error = { ok: false, reason: 'invalid_text' }
  expect(previewContext({ ...input, draft: { ...draft, text: bad } })).toEqual(error)
  const source = { ...file, content: 'ok\n' + bad + '\n标记' }
  expect(previewContext({ ...input, selection: { ...selection, source } })).toEqual(error)
})

test('in-place edits to the input cannot rewrite the preview', () => {
  const current = { ...input, draft: { ...draft }, target: { ...target } }
  const preview = previewContext(current)
  if (!preview.ok) throw new Error(preview.reason)
  current.draft.version++
  current.target.device = '新设备'
  expect(preview.draft).toEqual(draft)
  expect(preview.target).toEqual(target)
  expect(confirmContext(preview, current)).toEqual({ ok: false, reason: 'stale' })
})

test.each([
  { environment_id: 'other' },
  { instance_id: 'other' },
  { system_account: 'other' },
  { connection_generation: 2 },
])('same-session selections require the current target binding %o', (change) => {
  const source = { ...file, binding: { ...binding, ...change } }
  expect(previewContext({ ...input, selection: { ...selection, source } })).toEqual({
    ok: false,
    reason: 'stale',
  })
})

test.each(['', '/private/project/a', '../parent', 'a/../b', 'C:\\workspace\\a'])(
  'the label cannot disclose non-workspace paths (%s)',
  (path) => {
    const source = { ...file, path }
    expect(previewContext({ ...input, selection: { ...selection, source } })).toEqual({
      ok: false,
      reason: 'unavailable',
    })
  },
)

test('cross-device copies track the source environment separately from its display name', () => {
  const child = { ...binding, session_id: 'child', environment_id: 'env2', connection_generation: 4 }
  const source = { ...file, binding: child }
  const selected = { ...selection, source, device: '工作"机' }
  const preview = previewContext({ ...input, selection: selected })
  if (!preview.ok) throw new Error(preview.reason)
  expect(preview.text).toContain('{"device":"工作\\"机","path":"src/a.ts"')
  expect(preview.selection).toMatchObject({ copy: true, generation: 4, sessionId: 'child' })
  const changed = { ...source, binding: { ...child, environment_id: 'env3' } }
  expect(confirmContext(preview, { ...input, selection: { ...selected, source: changed } })).toEqual({
    ok: false,
    reason: 'stale',
  })
})
