import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { SessionFiles, type SessionFilesProps } from '../src/SessionFiles'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

const defaultProps: SessionFilesProps = {
  sessionId: 'clw_ses_a',
  environmentId: 'env_laptop_alice',
  directory: '/work/project',
  environmentStatus: 'online',
  connectionGeneration: 7,
  connection: 'connected',
  onSessionExpired: vi.fn(),
}

interface BindingOverrides {
  session_id?: string
  environment_id?: string
  connection_generation?: number
  root?: string
}

function bindingFor(overrides: BindingOverrides = {}) {
  return {
    account: 'alice',
    session_id: overrides.session_id ?? defaultProps.sessionId,
    environment_id: overrides.environment_id ?? defaultProps.environmentId,
    instance_id: 'opencode-work',
    system_account: 'alice',
    connection_generation: overrides.connection_generation ?? 7,
    root: overrides.root ?? defaultProps.directory,
  }
}

function fileNode(overrides: Record<string, unknown> = {}) {
  const path = typeof overrides.path === 'string' ? overrides.path : 'README.md'
  const parent =
    typeof overrides.parent_path === 'string'
      ? overrides.parent_path
      : path.includes('/')
        ? path.slice(0, path.lastIndexOf('/'))
        : ''
  const name =
    typeof overrides.name === 'string'
      ? overrides.name
      : path.slice(path.lastIndexOf('/') + 1)
  return {
    path,
    parent_path: parent,
    name,
    kind: 'file',
    depth: 1,
    size_bytes: 12,
    readable: true,
    truncated: false,
    error: null,
    ...overrides,
  }
}

function directoryNode(path: string, overrides: Record<string, unknown> = {}) {
  return fileNode({
    path,
    parent_path: path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '',
    name: path.slice(path.lastIndexOf('/') + 1),
    kind: 'directory',
    depth: 1,
    size_bytes: null,
    ...overrides,
  })
}

function treeBody(nodes: unknown[], overrides: Record<string, unknown> = {}) {
  return {
    request_id: 'fil_tree_1',
    action: 'tree',
    ok: true,
    binding: bindingFor(),
    path: '',
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'tree',
    nodes,
    content: null,
    size_bytes: null,
    digest: null,
    error: null,
    ...overrides,
  }
}

function readBody(path: string, overrides: Record<string, unknown> = {}) {
  const content = typeof overrides.content === 'string' ? overrides.content : 'file content\n'
  return {
    request_id: 'fil_read_1',
    action: 'read',
    ok: true,
    binding: bindingFor(),
    path,
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'text',
    nodes: [],
    content,
    size_bytes: content.length,
    digest: 'a'.repeat(64),
    error: null,
    ...overrides,
  }
}

function errorBody(action: 'tree' | 'read', code: string, overrides: Record<string, unknown> = {}) {
  return {
    request_id: 'fil_error_1',
    action,
    ok: false,
    binding: null,
    path: '',
    complete: false,
    truncated: false,
    truncation_reason: null,
    content_kind: null,
    nodes: [],
    content: null,
    size_bytes: null,
    digest: null,
    error: code,
    ...overrides,
  }
}

function readPathFromUrl(input: RequestInfo | URL): string {
  const url = new URL(String(input), 'https://localhost')
  return url.searchParams.get('path') ?? ''
}

test('文件树加载、展开、选择并预览文本，使用同源凭据与可访问名称', async () => {
  const user = userEvent.setup()
  const treeGate = deferred<Response>()
  const readGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return treeGate.promise
    }
    if (
      url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=src%2Fmain.rs'
    ) {
      return readGate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionFiles {...defaultProps} />)
  expect(screen.getByText('正在加载文件树…')).toBeTruthy()
  expect(screen.getByRole('button', { name: '取消加载文件树' })).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(1)
  expect(fetchMock.mock.calls[0]?.[1]).toMatchObject({ credentials: 'same-origin' })
  expect(fetchMock.mock.calls[0]?.[1]?.signal).toBeTruthy()

  await act(async () => {
    treeGate.resolve(
      json(
        200,
        treeBody([
          directoryNode('src'),
          fileNode({ path: 'src/main.rs', parent_path: 'src', name: 'main.rs', depth: 2 }),
          fileNode({ path: 'README.md', size_bytes: 10 }),
        ]),
      ),
    )
  })

  const tree = await screen.findByRole('tree', { name: '工作区文件树' })
  expect(tree).toBeTruthy()
  const src = screen.getByRole('treeitem', { name: 'src' })
  expect(src.getAttribute('aria-expanded')).toBe('false')
  expect(src.getAttribute('title')).toBeNull()
  const readme = screen.getByRole('treeitem', { name: 'README.md' })
  expect(readme.getAttribute('title')).toBeNull()
  expect(screen.queryByRole('treeitem', { name: 'main.rs' })).toBeNull()

  await user.click(src)
  expect(src.getAttribute('aria-expanded')).toBe('true')
  const main = screen.getByRole('treeitem', { name: 'main.rs' })
  expect(main.getAttribute('aria-selected')).toBe('false')
  await user.click(main)
  expect(main.getAttribute('aria-selected')).toBe('true')
  expect(screen.getByText('正在读取 src/main.rs…')).toBeTruthy()
  expect(screen.getByRole('button', { name: '取消加载文件' })).toBeTruthy()

  await act(async () => {
    readGate.resolve(
      json(
        200,
        readBody('src/main.rs', {
          content: 'fn main() {}\n',
          size_bytes: 14,
          digest: 'b'.repeat(64),
        }),
      ),
    )
  })

  expect(await screen.findByText('fn main() {}')).toBeTruthy()
  expect(screen.getByRole('region', { name: '文本预览' })).toBeTruthy()
  expect(screen.getByRole('region', { name: '文件内容：src/main.rs' })).toBeTruthy()
  expect(screen.getByText(/完整文本/)).toBeTruthy()
  expect(fetchMock.mock.calls[1]?.[1]).toMatchObject({ credentials: 'same-origin' })
  expect(document.querySelector('[aria-label="文件内容：src/main.rs"]')?.textContent).toContain(
    'fn main() {}',
  )
  expect(document.querySelector('pre')?.getAttribute('aria-label')).toBeNull()
})

test('文件树支持方向键展开、进入子项、回到父项与折叠，并通过 roving tabindex 管理焦点', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(
        200,
        treeBody([
          directoryNode('docs'),
          fileNode({ path: 'docs/guide.md', parent_path: 'docs', depth: 2 }),
          fileNode({ path: 'README.md' }),
        ]),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionFiles {...defaultProps} />)
  const docs = await screen.findByRole('treeitem', { name: 'docs' })
  docs.focus()
  expect(docs.getAttribute('tabindex')).toBe('0')
  expect(screen.getByRole('treeitem', { name: 'README.md' }).getAttribute('tabindex')).toBe(
    '-1',
  )

  await user.keyboard('{ArrowRight}')
  await waitFor(() => expect(docs.getAttribute('aria-expanded')).toBe('true'))
  await user.keyboard('{ArrowRight}')
  const guide = await screen.findByRole('treeitem', { name: 'guide.md' })
  expect(document.activeElement).toBe(guide)
  expect(guide.getAttribute('aria-level')).toBe('2')

  await user.keyboard('{ArrowLeft}')
  expect(document.activeElement).toBe(docs)
  await user.keyboard('{ArrowLeft}')
  await waitFor(() => expect(docs.getAttribute('aria-expanded')).toBe('false'))
  expect(screen.queryByRole('treeitem', { name: 'guide.md' })).toBeNull()

  docs.focus()
  await user.keyboard('{ArrowDown}')
  const readme = screen.getByRole('treeitem', { name: 'README.md' })
  expect(document.activeElement).toBe(readme)
  expect(readme.getAttribute('aria-selected')).toBe('false')
})

test('空工作区显示空态与下一步提示', async () => {
  const fetchMock = vi.fn(async () =>
    json(200, treeBody([])),
  )
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  expect(await screen.findByText('工作区为空')).toBeTruthy()
  expect(screen.getByText('当前会话工作目录中没有可显示的文件。')).toBeTruthy()
  expect(screen.queryByRole('tree')).toBeNull()
})

test('取消加载文件树后显示取消状态，迟到响应不覆盖取消结果', async () => {
  const user = userEvent.setup()
  const gate = deferred<Response>()
  const fetchMock = vi.fn(async () => gate.promise)
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)

  await user.click(await screen.findByRole('button', { name: '取消加载文件树' }))
  const cancelled = screen.getByText('已取消加载文件树，未显示文件内容。')
  expect(cancelled).toBeTruthy()
  await waitFor(() =>
    expect(document.activeElement?.textContent).toContain('已取消加载文件树'),
  )

  await act(async () => {
    gate.resolve(json(200, treeBody([fileNode({ path: 'late.txt' })])))
    await Promise.resolve()
  })
  expect(screen.queryByRole('treeitem', { name: 'late.txt' })).toBeNull()
  expect(screen.getByText('已取消加载文件树，未显示文件内容。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重新加载文件树' })).toBeTruthy()
})

test('取消读取预览后迟到响应不展示内容', async () => {
  const user = userEvent.setup()
  const readGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(200, treeBody([fileNode({ path: 'slow.txt' })]))
    }
    if (url.includes('/files/read?')) return readGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionFiles {...defaultProps} />)
  const file = await screen.findByRole('treeitem', { name: 'slow.txt' })
  await user.click(file)
  expect(screen.getByText('正在读取 slow.txt…')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '取消加载文件' }))
  expect(screen.getByText('已取消读取 slow.txt，未显示文件内容。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重新读取文件' })).toBeTruthy()

  await act(async () => {
    readGate.resolve(json(200, readBody('slow.txt', { content: 'LATE_SECRET' })))
    await Promise.resolve()
  })
  expect(screen.queryByText('LATE_SECRET')).toBeNull()
  expect(screen.getByText('已取消读取 slow.txt，未显示文件内容。')).toBeTruthy()
})

test('切换会话后旧会话的迟到文件树响应不会覆盖新会话', async () => {
  const treeA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return treeA.promise
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(
        200,
        treeBody([fileNode({ path: 'b-only.txt' })], {
          binding: bindingFor({ session_id: 'clw_ses_b' }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionFiles {...defaultProps} />)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  rerender(<SessionFiles {...defaultProps} sessionId="clw_ses_b" />)
  expect(await screen.findByRole('treeitem', { name: 'b-only.txt' })).toBeTruthy()

  await act(async () => {
    treeA.resolve(
      json(200, treeBody([fileNode({ path: 'a-secret.txt' })])),
    )
    await Promise.resolve()
  })
  expect(screen.queryByRole('treeitem', { name: 'a-secret.txt' })).toBeNull()
  expect(screen.getByRole('treeitem', { name: 'b-only.txt' })).toBeTruthy()
})

test('切换会话后旧会话的迟到预览响应不会覆盖新会话视图', async () => {
  const user = userEvent.setup()
  const readA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, treeBody([fileNode({ path: 'a.txt' })]))
    }
    if (url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=a.txt') {
      return readA.promise
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(
        200,
        treeBody([fileNode({ path: 'b.txt' })], {
          binding: bindingFor({ session_id: 'clw_ses_b' }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem', { name: 'a.txt' }))
  expect(screen.getByText('正在读取 a.txt…')).toBeTruthy()

  rerender(<SessionFiles {...defaultProps} sessionId="clw_ses_b" />)
  expect(await screen.findByRole('treeitem', { name: 'b.txt' })).toBeTruthy()
  await act(async () => {
    readA.resolve(json(200, readBody('a.txt', { content: 'STALE_PREVIEW' })))
    await Promise.resolve()
  })
  expect(screen.queryByText('STALE_PREVIEW')).toBeNull()
  expect(screen.getByText('从文件树选择一个文本文件查看内容。')).toBeTruthy()
})

test('取消加载文件树后的迟到 401 不触发全局会话失效且保持取消状态', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const gate = deferred<Response>()
  vi.stubGlobal('fetch', vi.fn(async () => gate.promise))
  render(<SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />)

  await user.click(await screen.findByRole('button', { name: '取消加载文件树' }))
  expect(screen.getByText('已取消加载文件树，未显示文件内容。')).toBeTruthy()
  await act(async () => {
    gate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('已取消加载文件树，未显示文件内容。')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('取消读取预览后的迟到 401 不触发全局会话失效且保持取消状态', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const readGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(200, treeBody([fileNode({ path: 'slow.txt' })]))
    }
    if (url.includes('/files/read?')) return readGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />)

  await user.click(await screen.findByRole('treeitem', { name: 'slow.txt' }))
  await user.click(screen.getByRole('button', { name: '取消加载文件' }))
  expect(screen.getByText('已取消读取 slow.txt，未显示文件内容。')).toBeTruthy()
  await act(async () => {
    readGate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('已取消读取 slow.txt，未显示文件内容。')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('切换会话后旧会话的迟到文件树 401 不触发全局会话失效且不覆盖新会话', async () => {
  const onSessionExpired = vi.fn()
  const treeA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return treeA.promise
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(
        200,
        treeBody([fileNode({ path: 'b-only.txt' })], {
          binding: bindingFor({ session_id: 'clw_ses_b' }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  rerender(
    <SessionFiles {...defaultProps} sessionId="clw_ses_b" onSessionExpired={onSessionExpired} />,
  )
  expect(await screen.findByRole('treeitem', { name: 'b-only.txt' })).toBeTruthy()
  await act(async () => {
    treeA.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByRole('treeitem', { name: 'b-only.txt' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('切换会话后旧会话的迟到预览 401 不触发全局会话失效且保留新会话视图', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const readA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, treeBody([fileNode({ path: 'a.txt' })]))
    }
    if (url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=a.txt') {
      return readA.promise
    }
    if (url === '/api/sessions/clw_ses_b/files/tree?expected_generation=7') {
      return json(
        200,
        treeBody([fileNode({ path: 'b.txt' })], {
          binding: bindingFor({ session_id: 'clw_ses_b' }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await user.click(await screen.findByRole('treeitem', { name: 'a.txt' }))
  expect(screen.getByText('正在读取 a.txt…')).toBeTruthy()
  rerender(
    <SessionFiles {...defaultProps} sessionId="clw_ses_b" onSessionExpired={onSessionExpired} />,
  )
  expect(await screen.findByRole('treeitem', { name: 'b.txt' })).toBeTruthy()
  await act(async () => {
    readA.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('从文件树选择一个文本文件查看内容。')).toBeTruthy()
  expect(screen.getByRole('treeitem', { name: 'b.txt' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('连接代次变化后旧代次的迟到文件树 401 不触发全局会话失效且保留新代次视图', async () => {
  const onSessionExpired = vi.fn()
  const treeGen7 = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return treeGen7.promise
    }
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=8') {
      return json(
        200,
        treeBody([fileNode({ path: 'new.txt' })], {
          request_id: 'fil_tree_8',
          binding: bindingFor({ connection_generation: 8 }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
  rerender(
    <SessionFiles
      {...defaultProps}
      connectionGeneration={8}
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(await screen.findByRole('treeitem', { name: 'new.txt' })).toBeTruthy()
  await act(async () => {
    treeGen7.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByRole('treeitem', { name: 'new.txt' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('连接代次变化后旧预览请求的迟到 401 不触发全局会话失效', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const readGen7 = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, treeBody([fileNode({ path: 'old.txt' })]))
    }
    if (url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=old.txt') {
      return readGen7.promise
    }
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=8') {
      return json(
        200,
        treeBody([fileNode({ path: 'new.txt' })], {
          request_id: 'fil_tree_8',
          binding: bindingFor({ connection_generation: 8 }),
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await user.click(await screen.findByRole('treeitem', { name: 'old.txt' }))
  expect(screen.getByText('正在读取 old.txt…')).toBeTruthy()
  rerender(<SessionFiles {...defaultProps} connectionGeneration={8} onSessionExpired={onSessionExpired} />)
  expect(await screen.findByRole('treeitem', { name: 'new.txt' })).toBeTruthy()
  await act(async () => {
    readGen7.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('从文件树选择一个文本文件查看内容。')).toBeTruthy()
  expect(screen.getByRole('treeitem', { name: 'new.txt' })).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('组件卸载后的迟到预览 401 不触发全局会话失效', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const readGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(200, treeBody([fileNode({ path: 'gone.txt' })]))
    }
    if (url.includes('/files/read?')) return readGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const { unmount } = render(
    <SessionFiles {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await user.click(await screen.findByRole('treeitem', { name: 'gone.txt' }))
  expect(screen.getByText('正在读取 gone.txt…')).toBeTruthy()
  unmount()
  await act(async () => {
    readGate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('当前请求收到 401 时仍触发全局会话失效（树与预览）', async () => {
  const user = userEvent.setup()
  const treeExpired = vi.fn()
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => json(401, { error: 'unauthenticated' })),
  )
  const first = render(
    <SessionFiles {...defaultProps} onSessionExpired={treeExpired} />,
  )
  expect((await screen.findByRole('alert')).textContent).toContain('登录已失效')
  expect(treeExpired).toHaveBeenCalledTimes(1)
  first.unmount()

  const readExpired = vi.fn()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(200, treeBody([fileNode({ path: 'secret.txt' })]))
    }
    if (url.includes('/files/read?')) {
      return json(401, { error: 'unauthenticated' })
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} onSessionExpired={readExpired} />)
  await user.click(await screen.findByRole('treeitem', { name: 'secret.txt' }))
  expect((await screen.findByRole('alert')).textContent).toContain('登录已失效')
  expect(readExpired).toHaveBeenCalledTimes(1)
})

test('连接代次变化会清除旧文件内容和预览，并按新代次重新加载', async () => {
  const user = userEvent.setup()
  const treeGen8 = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=7') {
      return json(200, treeBody([fileNode({ path: 'old.txt' })]))
    }
    if (url === '/api/sessions/clw_ses_a/files/read?expected_generation=7&path=old.txt') {
      return json(200, readBody('old.txt', { content: 'OLD_CONTENT' }))
    }
    if (url === '/api/sessions/clw_ses_a/files/tree?expected_generation=8') {
      return treeGen8.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem', { name: 'old.txt' }))
  expect(await screen.findByText('OLD_CONTENT')).toBeTruthy()

  rerender(<SessionFiles {...defaultProps} connectionGeneration={8} />)
  expect(screen.queryByText('OLD_CONTENT')).toBeNull()
  expect(screen.getByText(/连接代次已变化（7 → 8）/)).toBeTruthy()
  expect(screen.getByText('正在加载文件树…')).toBeTruthy()

  await act(async () => {
    treeGen8.resolve(
      json(
        200,
        treeBody([fileNode({ path: 'new.txt' })], {
          request_id: 'fil_tree_2',
          binding: bindingFor({ connection_generation: 8 }),
        }),
      ),
    )
  })
  expect(await screen.findByRole('treeitem', { name: 'new.txt' })).toBeTruthy()
  expect(screen.queryByRole('treeitem', { name: 'old.txt' })).toBeNull()
})

test('离线、失联与代次缺失状态阻止请求并给出稳定提示', async () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  const { rerender } = render(<SessionFiles {...defaultProps} environmentStatus="offline" />)
  expect(screen.getByRole('alert').textContent).toContain('运行环境已离线')
  expect(screen.queryByRole('button', { name: '重试加载文件树' })).toBeNull()
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(<SessionFiles {...defaultProps} environmentStatus="online" connection="connecting" />)
  expect(screen.getByRole('alert').textContent).toContain('实时连接正在建立')
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(<SessionFiles {...defaultProps} environmentStatus="online" connection="reconnecting" />)
  expect(screen.getByRole('alert').textContent).toContain('实时连接已断开')
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(
    <SessionFiles {...defaultProps} environmentStatus="online" connectionGeneration={null} />,
  )
  expect(screen.getByRole('alert').textContent).toContain('连接代次已变化或缺失')
  expect(fetchMock).not.toHaveBeenCalled()
})

test.each([
  {
    name: 'permission_denied',
    handler: async () => json(403, errorBody('tree', 'permission_denied')),
    expected: '没有权限读取',
  },
  {
    name: 'generation_mismatch',
    handler: async () => json(409, errorBody('tree', 'generation_mismatch')),
    expected: '连接代次已变化',
  },
  {
    name: 'environment_offline',
    handler: async () => json(409, errorBody('tree', 'environment_offline')),
    expected: '运行环境已离线',
  },
  {
    name: 'invalid_request',
    handler: async () => json(400, errorBody('tree', 'invalid_request')),
    expected: '文件请求无效',
  },
  {
    name: 'network',
    handler: async () => {
      throw new TypeError('network failed')
    },
    expected: '无法连接服务器',
  },
])('文件树错误 $name 显示稳定提示并提供重试', async ({ handler, expected }) => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async () => handler())
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain(expected)
  const retry = screen.getByRole('button', { name: '重试加载文件树' })
  await user.click(retry)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
})

test('二进制、无效 UTF-8、截断、超限、不可读条目与不可读节点均安全处理且不展示内容', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody(
          [
            fileNode({ path: 'image.bin', size_bytes: 4 }),
            fileNode({ path: 'bad.txt', size_bytes: 5 }),
            fileNode({ path: 'large.txt', size_bytes: 600000 }),
            fileNode({
              path: 'locked.txt',
              readable: false,
              error: 'permission_denied',
            }),
            fileNode({
              path: null,
              parent_path: '',
              name: null,
              kind: 'invalid_utf8',
              readable: false,
              error: 'invalid_utf8',
              size_bytes: null,
            }),
            fileNode({ path: 'over-limit.txt' }),
            directoryNode('deep', { truncated: true }),
          ],
          { complete: false, truncated: true, truncation_reason: 'max_depth' },
        ),
      )
    }
    if (url.includes('/files/read?')) {
      const path = readPathFromUrl(input)
      if (path === 'image.bin') {
        return json(
          200,
          readBody(path, {
            content_kind: 'binary',
            content: 'BINARY_SECRET',
            size_bytes: 4,
            digest: null,
          }),
        )
      }
      if (path === 'bad.txt') {
        return json(
          200,
          readBody(path, {
            content_kind: 'invalid_utf8',
            content: 'INVALID_SECRET',
            size_bytes: 5,
            digest: null,
          }),
        )
      }
      if (path === 'large.txt') {
        return json(
          200,
          readBody(path, {
            content: 'prefix-content',
            size_bytes: 600000,
            complete: false,
            truncated: true,
            truncation_reason: 'max_bytes',
            digest: null,
          }),
        )
      }
      if (path === 'over-limit.txt') {
        return json(
          413,
          errorBody('read', 'response_too_large', {
            content_kind: 'text',
            content: 'SHOULD_NOT_SHOW',
          }),
        )
      }
      throw new Error('unexpected read path ' + path)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionFiles {...defaultProps} />)
  expect(await screen.findByText(/目录层级超过深度上限/)).toBeTruthy()
  const invalidNode = screen.getByRole('treeitem', { name: '非 UTF-8 文件名' })
  expect(invalidNode.getAttribute('aria-disabled')).toBe('true')
  expect(within(invalidNode).getByText('非 UTF-8').closest('[aria-hidden="true"]')).toBeTruthy()

  const locked = screen.getByRole('treeitem', { name: /locked.txt/ })
  await user.click(locked)
  expect(screen.getByRole('alert').textContent).toContain('没有权限读取')
  expect(screen.queryByRole('button', { name: '重新读取文件' })).toBeNull()
  expect(
    fetchMock.mock.calls.some(([input]) => String(input).includes('path=locked.txt')),
  ).toBe(false)

  await user.click(screen.getByRole('treeitem', { name: /image.bin/ }))
  expect(await screen.findByText('这是二进制文件，无法以文本预览。')).toBeTruthy()
  expect(screen.queryByText('BINARY_SECRET')).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: /bad.txt/ }))
  expect(
    await screen.findByText('文件内容不是有效的 UTF-8 文本，无法预览。'),
  ).toBeTruthy()
  expect(screen.queryByText('INVALID_SECRET')).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: /large.txt/ }))
  expect(await screen.findByText('prefix-content')).toBeTruthy()
  expect(screen.getByText(/文件超过 512 KiB 读取上限/)).toBeTruthy()
  expect(screen.queryByText('完整文本')).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: /over-limit.txt/ }))
  expect(await screen.findByText(/文件响应超过大小上限/)).toBeTruthy()
  expect(screen.queryByText('SHOULD_NOT_SHOW')).toBeNull()
})

test('文件树节点截断与不可读子树显示提示且保留不可读原因', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody(
          [
            directoryNode('deep', { truncated: true }),
            fileNode({ path: 'locked.txt', readable: false, error: 'permission_denied' }),
          ],
          { complete: false, truncated: true, truncation_reason: 'max_depth' },
        ),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  const deep = await screen.findByRole('treeitem', { name: /deep/ })
  expect(deep.getAttribute('aria-disabled')).toBe('true')
  expect(deep.getAttribute('aria-expanded')).toBeNull()
  expect(within(deep).getByText('已截断')).toBeTruthy()
  expect(screen.getByText(/目录层级超过深度上限/)).toBeTruthy()
  expect(within(screen.getByRole('treeitem', { name: /locked.txt/ })).getByText('不可读')).toBeTruthy()
  await user.click(deep)
  expect((await screen.findByRole('alert')).textContent).toContain('目录层级超过深度上限')
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('空目录按叶子渲染，禁用目录与不可读节点可显示原因且不显示空操作重试', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody([
          directoryNode('empty'),
          directoryNode('locked-dir', { readable: false, error: 'permission_denied' }),
          fileNode({ path: 'unreadable.txt', readable: false, error: 'unreadable' }),
        ]),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)

  expect(await screen.findByText('部分条目不可读，未显示其内容。')).toBeTruthy()
  const empty = screen.getByRole('treeitem', { name: 'empty' })
  expect(empty.getAttribute('aria-expanded')).toBeNull()
  expect(empty.getAttribute('aria-disabled')).toBeNull()
  expect(empty.getAttribute('title')).toBeNull()
  expect(within(empty).getByText('空目录')).toBeTruthy()
  expect(empty.querySelectorAll('svg')).toHaveLength(1)
  await user.click(empty)
  expect(screen.getByText('从文件树选择一个文本文件查看内容。')).toBeTruthy()

  const lockedDir = screen.getByRole('treeitem', { name: /locked-dir/ })
  expect(lockedDir.getAttribute('aria-disabled')).toBe('true')
  expect(lockedDir.getAttribute('aria-expanded')).toBeNull()
  await user.click(lockedDir)
  expect((await screen.findByRole('alert')).textContent).toContain('没有权限读取')
  expect(
    within(screen.getByRole('region', { name: '文本预览' })).getByText('locked-dir'),
  ).toBeTruthy()
  expect(screen.queryByRole('button', { name: '重新读取文件' })).toBeNull()

  const unreadable = screen.getByRole('treeitem', { name: /unreadable.txt/ })
  await user.click(unreadable)
  expect((await screen.findByRole('alert')).textContent).toContain('该内容无法读取')
  expect(screen.queryByRole('button', { name: '重新读取文件' })).toBeNull()
  expect(fetchMock).toHaveBeenCalledTimes(1)
})

test('预览读取网络错误可重试，成功前不展示内容；响应绑定不一致时拒绝展示', async () => {
  const user = userEvent.setup()
  let readAttempts = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody([
          fileNode({ path: 'retry.txt' }),
          fileNode({ path: 'mismatch.txt' }),
        ]),
      )
    }
    if (url.includes('/files/read?')) {
      const path = readPathFromUrl(input)
      if (path === 'retry.txt') {
        readAttempts += 1
        if (readAttempts === 1) throw new TypeError('network failed')
        return json(200, readBody(path, { content: 'RETRY_OK' }))
      }
      if (path === 'mismatch.txt') {
        return json(
          200,
          readBody(path, {
            content: 'WRONG_BINDING_SECRET',
            binding: bindingFor({ connection_generation: 6 }),
          }),
        )
      }
      throw new Error('unexpected read path ' + path)
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem', { name: 'retry.txt' }))
  expect((await screen.findByRole('alert')).textContent).toContain('无法连接服务器')
  await user.click(screen.getByRole('button', { name: '重新读取文件' }))
  expect(await screen.findByText('RETRY_OK')).toBeTruthy()
  expect(readAttempts).toBe(2)

  await user.click(screen.getByRole('treeitem', { name: 'mismatch.txt' }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    '文件响应与当前会话或连接代次不一致',
  )
  expect(screen.queryByText('WRONG_BINDING_SECRET')).toBeNull()
})
