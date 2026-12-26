import type { ReferenceBinding, ReferenceDiffScope } from './Chat'

export interface PreviewInput {
  draft: { text: string; version: number }
  target: {
    sessionId: string
    device: string
    systemAccount: string
    environmentId: string
    instanceId: string
    generation: number
  }
  selection: {
    device: string
    /** The file or diff panel state after envelope and binding validation. */
    source: {
      path: string
      status: 'idle' | 'loading' | 'ready' | 'cancelled' | 'error'
      complete: boolean
      truncated: boolean
      content: string | null
      binding: ReferenceBinding | null
      contentKind: 'text' | 'diff' | 'binary' | 'invalid_utf8' | null
      scope?: ReferenceDiffScope
      digest: string | null
    }
    startLine: number
    endLine: number
  } | null
}

// Split after LF so CRLF stays intact and terminal LF adds no extra line.
export function excerptLines(content: string) {
  return content === '' ? [] : content.split(/(?<=\n)/)
}

function readSelection(
  selection: NonNullable<PreviewInput['selection']>,
  target: PreviewInput['target'],
) {
  const { device, source, startLine, endLine } = selection
  const { path, digest, binding, content } = source
  if (
    source.status !== 'ready' ||
    !source.complete ||
    source.truncated ||
    (source.contentKind !== 'text' && source.contentKind !== 'diff') ||
    (source.contentKind === 'diff') !== (source.scope !== undefined) ||
    content === null ||
    !binding ||
    !digest ||
    !/^[0-9a-f]{64}$/.test(digest)
  )
    return { ok: false, reason: 'unavailable' } as const
  if (
    path === ''
      ? source.contentKind !== 'diff'
      : path.includes('\\') || path.split('/').some((part) => !part || part === '.' || part === '..')
  )
    return { ok: false, reason: 'unavailable' } as const

  const copy = binding.session_id !== target.sessionId
  if (
    !copy &&
    (binding.environment_id !== target.environmentId ||
      binding.instance_id !== target.instanceId ||
      binding.system_account !== target.systemAccount ||
      binding.connection_generation !== target.generation)
  )
    return { ok: false, reason: 'stale' } as const

  const lines = excerptLines(content)
  if (
    !Number.isInteger(startLine) ||
    !Number.isInteger(endLine) ||
    startLine < 1 ||
    endLine < startLine ||
    endLine > lines.length
  )
    return { ok: false, reason: 'invalid_range' } as const
  const excerpt = lines.slice(startLine - 1, endLine).join('')
  return {
    device,
    path,
    startLine,
    endLine,
    digest,
    excerpt,
    kind: source.contentKind === 'diff' ? 'diff' : 'file',
    diffScope: source.scope ?? null,
    copy,
    sessionId: binding.session_id,
    environmentId: binding.environment_id,
    instanceId: binding.instance_id,
    systemAccount: binding.system_account,
    generation: binding.connection_generation,
  } as const
}

export function previewContext(input: PreviewInput) {
  // The composer draft can also contain references. Only snapshot preview fields.
  const draft = { text: input.draft.text, version: input.draft.version } as const
  const { sessionId, device, systemAccount, environmentId, instanceId, generation } = input.target
  const target = { sessionId, device, systemAccount, environmentId, instanceId, generation } as const
  const selection = input.selection && readSelection(input.selection, target)
  if (selection && 'reason' in selection) return selection
  let text = draft.text
  if (selection) {
    const { device, path, startLine, endLine, kind, copy } = selection
    const label = JSON.stringify({ device, path, start_line: startLine, end_line: endLine, kind, copy })
    text += '\n\n' + label + '\n' + selection.excerpt
  }
  // Chat rejects NUL. TextEncoder would silently replace lone UTF-16 surrogates.
  if (text.includes('\0') || /\p{Surrogate}/u.test(text)) {
    return { ok: false, reason: 'invalid_text' } as const
  }
  if (new TextEncoder().encode(text).length > 6000) return { ok: false, reason: 'too_long' } as const
  return { ok: true, draft, target, text, selection } as const
}

export type ContextPreview = Extract<ReturnType<typeof previewContext>, { ok: true }>

function unchanged<T extends object>(before: T, now: T) {
  return (Object.keys(before) as (keyof T)[]).every((key) => before[key] === now[key])
}

/** Validate against the live selection without reconstructing the message or dispatching it. */
export function confirmContext(preview: ContextPreview, current: PreviewInput) {
  const selection = current.selection && readSelection(current.selection, current.target)
  if (selection && 'reason' in selection) return { ok: false, reason: 'stale' } as const
  if (
    unchanged(preview.draft, current.draft) &&
    unchanged(preview.target, current.target) &&
    (preview.selection && selection
      ? unchanged(preview.selection, selection)
      : preview.selection === selection)
  )
    return preview
  return { ok: false, reason: 'stale' } as const
}
