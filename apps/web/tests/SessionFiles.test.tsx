import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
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
  rootSession: { instance_id: 'opencode-work', system_account: 'alice' },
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
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()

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

const EMPTY_SHA256 = 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'

test('完整文本预览提供加入草稿引用（相对路径、完整 SHA-256 与七维 binding），0 字节文件可加入；截断、二进制、无摘要或代次不一致不提供', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody([
          fileNode({ path: 'README.md' }),
          fileNode({ path: 'empty.txt', size_bytes: 0 }),
          fileNode({ path: 'trunc.txt' }),
          fileNode({ path: 'image.bin' }),
          fileNode({ path: 'nodigest.txt' }),
          fileNode({ path: 'stale.txt' }),
        ]),
      )
    }
    if (url.includes('/files/read?')) {
      const path = readPathFromUrl(input)
      if (path === 'README.md') {
        return json(
          200,
          readBody(path, {
            content: '# hello\n',
            size_bytes: 8,
            digest: 'a'.repeat(64),
          }),
        )
      }
      if (path === 'empty.txt') {
        return json(200, readBody(path, { content: '', size_bytes: 0, digest: EMPTY_SHA256 }))
      }
      if (path === 'trunc.txt') {
        return json(
          200,
          readBody(path, { content: 'TRUNCATED_PART', truncated: true, truncation_reason: 'max_bytes' }),
        )
      }
      if (path === 'image.bin') {
        return json(
          200,
          readBody(path, { content_kind: 'binary', content: null, digest: null }),
        )
      }
      if (path === 'nodigest.txt') {
        return json(200, readBody(path, { content: 'NO_DIGEST', digest: null }))
      }
      if (path === 'stale.txt') {
        return json(
          200,
          readBody(path, { content: 'OLD_GENERATION', binding: bindingFor({ connection_generation: 6 }) }),
        )
      }
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onAddReference = vi.fn()
  const referenceStatus = vi.fn(() => 'absent' as const)
  render(
    <SessionFiles
      {...defaultProps}
      onAddReference={onAddReference}
      referenceStatus={referenceStatus}
    />,
  )
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()

  await user.click(await screen.findByRole('treeitem', { name: 'README.md' }))
  const addButton = await screen.findByRole('button', { name: '加入草稿引用' })
  expect(addButton).toHaveProperty('disabled', false)
  expect(onAddReference).not.toHaveBeenCalled()
  await user.click(addButton)
  expect(onAddReference).toHaveBeenCalledTimes(1)
  expect(onAddReference).toHaveBeenCalledWith({
    kind: 'file',
    path: 'README.md',
    digest: 'a'.repeat(64),
    binding: bindingFor(),
    diff_scope: null,
    baseline: null,
  })
  expect(referenceStatus).toHaveBeenCalledWith({
    kind: 'file',
    path: 'README.md',
    digest: 'a'.repeat(64),
    binding: bindingFor(),
    diff_scope: null,
    baseline: null,
  })

  await user.click(screen.getByRole('treeitem', { name: 'empty.txt' }))
  expect(await screen.findByText('文件内容为空。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '编辑临时副本' })).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '加入草稿引用' }))
  expect(onAddReference).toHaveBeenLastCalledWith({
    kind: 'file',
    path: 'empty.txt',
    digest: EMPTY_SHA256,
    binding: bindingFor(),
    diff_scope: null,
    baseline: null,
  })

  await user.click(screen.getByRole('treeitem', { name: 'trunc.txt' }))
  expect(await screen.findByText('TRUNCATED_PART')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: 'image.bin' }))
  expect(await screen.findByText('这是二进制文件，无法以文本预览。')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: 'nodigest.txt' }))
  expect(await screen.findByText('NO_DIGEST')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()

  await user.click(screen.getByRole('treeitem', { name: 'stale.txt' }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    '文件响应与当前会话或连接代次不一致',
  )
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()
  expect(onAddReference).toHaveBeenCalledTimes(2)
})

test('完整文本可试改并按行对照，返回保留选区，取消后原文和引用不变，不发额外请求', async () => {
  const user = userEvent.setup()
  const content = 'alpha\r\nbeta\nkeep\rtail\n'
  const fetchMock = vi.fn(async (input: RequestInfo | URL) =>
    json(200, readPathFromUrl(input) ? readBody('README.md', { content }) : treeBody([fileNode()])))
  vi.stubGlobal('fetch', fetchMock)
  const add = vi.fn()
  const { rerender } = render(<SessionFiles {...defaultProps} rootSession={undefined} onAddReference={add} />)
  await user.click(await screen.findByRole('treeitem'))
  await screen.findByRole('button', { name: '加入草稿引用' })
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()
  rerender(<SessionFiles {...defaultProps} onAddReference={add} />)
  await user.click(screen.getByRole('button', { name: '编辑临时副本' }))
  const editor = screen.getByRole<HTMLTextAreaElement>('textbox', { name: '临时副本' })
  expect(editor).toHaveProperty('value', 'alpha\nbeta\nkeep\ntail\n')
  expect(screen.queryByText(/尚未保存/)).toBeNull()
  expect(screen.queryByRole('button', { name: '加入草稿引用' })).toBeNull()
  const draft = 'alpha\n中文\nkeep\ntail'
  fireEvent.change(editor, { target: { value: draft } })
  expect(screen.getByText(/尚未保存/)).toBeTruthy()
  editor.setSelectionRange(6, 8, 'backward')
  const compare = () => user.click(screen.getByRole('button', { name: '查看改动' }))
  const resume = () => user.click(screen.getByRole('button', { name: '返回编辑' }))
  await compare()
  const diff = screen.getByRole('region', { name: '读取时原文与临时副本的改动' })
  expect(within(diff).getAllByRole('listitem').map(row => row.textContent)).toEqual([
    '− 2 beta LF', '+ 2 中文 LF', '− 4 tail LF', '+ 4 tail 末尾无换行',
  ])
  expect(screen.queryByRole('textbox', { name: '临时副本' })).toBeNull()
  expect(screen.queryByRole('button', { name: '加入草稿引用' })).toBeNull()
  await resume()
  expect(document.activeElement).toMatchObject({
    value: draft, selectionStart: 6, selectionEnd: 8, selectionDirection: 'backward',
  })
  fireEvent.change(editor, { target: { value: content } })
  await compare()
  expect(screen.getByText('与读取时的原文相同。')).toBeTruthy()
  expect(screen.queryByText(/尚未保存/)).toBeNull()
  await resume()
  fireEvent.change(editor, { target: { value: '下一版' } })
  await user.click(screen.getByRole('button', { name: '取消编辑' }))
  expect(screen.getByRole('region', { name: /文件内容/ }).textContent).toBe(content)
  await user.click(screen.getByRole('button', { name: '加入草稿引用' }))
  expect(add).toHaveBeenCalledWith(expect.objectContaining({ digest: 'a'.repeat(64) }))
  expect(fetchMock).toHaveBeenCalledTimes(2)
})

async function openDraft(...checks: (Response | Promise<Response>)[]) {
  const user = userEvent.setup()
  const fetchMock = vi.fn<typeof fetch>()
    .mockResolvedValueOnce(json(200, treeBody([fileNode()])))
    .mockResolvedValueOnce(json(200, readBody('README.md', { content: 'base\r\n' })))
  for (const check of checks) fetchMock.mockReturnValueOnce(Promise.resolve(check))
  vi.stubGlobal('fetch', fetchMock)
  const onSessionExpired = vi.fn()
  const props = { ...defaultProps, onSessionExpired }
  const { rerender } = render(<SessionFiles {...props} />)
  const click = (name: string) => user.click(screen.getByRole('button', { name }))
  await user.click(await screen.findByRole('treeitem'))
  await click('编辑临时副本')
  const editor = screen.getByRole('textbox', { name: '临时副本' })
  fireEvent.change(editor, { target: { value: 'mine' } })
  return { click, editor, fetchMock, onSessionExpired, rerender, props }
}

test('核对磁盘只读取同一文件，保留核对期间输入，分别对照同一原文', async () => {
  const pending = deferred<Response>()
  const { click, editor, fetchMock } = await openDraft(pending.promise)
  await click('核对磁盘内容')
  expect(screen.getByText(/正在重新读取/)).toBeTruthy()
  fireEvent.change(editor, { target: { value: 'latest' } })
  await act(async () => pending.resolve(json(200, readBody('README.md', {
    content: 'peer\n', digest: 'b'.repeat(64),
  }))))
  expect(screen.getByText(/本次读取的内容与原文不同/)).toBeTruthy()
  expect(editor).toHaveProperty('value', 'latest')
  await click('查看磁盘改动')
  const rows = () => screen.getAllByRole('listitem').map(item => item.textContent)
  expect(rows()).toEqual(['− 1 base CRLF', '+ 1 peer LF'])
  await click('查看改动')
  expect(rows()).toEqual(['− 1 base CRLF', '+ 1 latest 末尾无换行'])
  await click('返回编辑')
  expect(screen.getByRole('textbox')).toBe(editor)
  expect(fetchMock.mock.calls.map(([url, init]) => [url, init?.method ?? 'GET'])).toEqual([
    ['/api/sessions/clw_ses_a/files/tree?expected_generation=7', 'GET'],
    ['/api/sessions/clw_ses_a/files/read?expected_generation=7&path=README.md', 'GET'],
    ['/api/sessions/clw_ses_a/files/read?expected_generation=7&path=README.md', 'GET'],
  ])
})

test('核对磁盘重新发起即撤下旧结论，超时和截断都可重试，比较保留换行差异', async () => {
  const same = () => json(200, readBody('README.md', { content: 'base\r\n' }))
  const pending = deferred<Response>()
  const { click, editor } = await openDraft(
    same(), pending.promise,
    json(200, readBody('README.md', {
      content: 'base\r\n', complete: false, truncated: true, truncation_reason: 'max_bytes', digest: null,
    })),
    json(200, readBody('README.md', { content: 'base\n', digest: 'b'.repeat(64) })),
    same(),
  )
  const check = () => click('核对磁盘内容')
  await check()
  expect(screen.getByText('本次读取的内容与原文相同。')).toBeTruthy()
  await check()
  expect(screen.queryByText(/与原文相同/)).toBeNull()
  await act(async () => pending.resolve(json(504, errorBody('read', 'timeout'))))
  expect(screen.getByRole('alert').textContent).toContain('超时')
  await check()
  expect(screen.getByRole('alert').textContent).toContain('完整')
  expect(screen.queryByText(/与原文相同/)).toBeNull()
  await check()
  expect(screen.getByText(/本次读取的内容与原文不同/)).toBeTruthy()
  await click('查看磁盘改动')
  expect(screen.getByText('LF')).toBeTruthy()
  await check()
  expect(screen.queryByRole('list', { name: '改动行' })).toBeNull()
  expect(screen.getByText('本次读取的内容与原文相同。')).toBeTruthy()
  expect(screen.getByRole('textbox')).toBe(editor)
  expect(editor).toHaveProperty('value', 'mine')
})

test('核对磁盘的迟到结果不能让新草稿过期，也不能越过代次更新', async () => {
  const first = deferred<Response>()
  const second = deferred<Response>()
  const { click, onSessionExpired, rerender, props } = await openDraft(
    first.promise, second.promise, json(200, treeBody([], { binding: bindingFor({ connection_generation: 8 }) })),
  )
  await click('核对磁盘内容')
  await click('取消编辑')
  await click('编辑临时副本')
  await click('核对磁盘内容')
  await act(async () => first.resolve(json(401, {})))
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText(/正在重新读取/)).toBeTruthy()
  rerender(<SessionFiles {...props} connectionGeneration={8} />)
  await act(async () => second.resolve(json(200, readBody('README.md'))))
  expect(screen.queryByRole('textbox')).toBeNull()
  expect(screen.queryByText(/本次读取/)).toBeNull()
})

test.each([
  [200, readBody('README.md', { binding: { ...bindingFor(), account: 'other' } }), '不一致'],
  [401, {}, '登录已失效'],
  [403, errorBody('read', 'forbidden'), '没有读取'],
  [409, errorBody('read', 'generation_mismatch'), '连接代次'],
] as const)('核对磁盘时失权或绑定变化清除旧内容，HTTP %i', async (status, body, message) => {
  const { click, onSessionExpired } = await openDraft(json(status, body))
  await click('核对磁盘内容')
  expect(screen.getByRole('alert').textContent).toContain(message)
  expect(onSessionExpired).toHaveBeenCalledTimes(status === 401 ? 1 : 0)
  expect(screen.queryByText(/本次读取/)).toBeNull()
  expect(screen.queryByRole('textbox')).toBeNull()
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()
  expect(screen.queryByText(/base/)).toBeNull()
})

test('取消核对磁盘保留输入，迟到的结果不能成为下一次结论或引用依据', async () => {
  const pending = deferred<Response>()
  const observed = vi.fn()
  const { click, editor, props, rerender, fetchMock } = await openDraft(
    pending.promise, json(200, readBody('README.md', { content: 'base\r\n' })),
  )
  rerender(<SessionFiles {...props} onReferenceObserved={observed} />)
  await click('核对磁盘内容')
  await click('取消核对')
  expect(fetchMock.mock.calls[2]?.[1]?.signal?.aborted).toBe(true)
  expect(screen.queryByText(/正在重新读取/)).toBeNull()
  await click('核对磁盘内容')
  await act(async () => pending.resolve(json(200, readBody('README.md', { digest: 'b'.repeat(64) }))))
  expect(screen.getByText('本次读取的内容与原文相同。')).toBeTruthy()
  expect(observed).toHaveBeenCalledTimes(1)
  expect(observed.mock.calls[0]?.[0]).toMatchObject({ status: 'usable', digest: 'a'.repeat(64) })
  expect(editor).toHaveProperty('value', 'mine')
})

test('临时副本按原换行和 UTF-8 字节计入 512 KiB 上限，超限时保留上一次有效内容', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) =>
    json(200, readPathFromUrl(input)
      ? readBody('README.md', { content: 'a\r\nb\rc\n' })
      : treeBody([fileNode()])))
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem'))
  await user.click(await screen.findByRole('button', { name: '编辑临时副本' }))
  const editor = screen.getByRole('textbox', { name: '临时副本' })
  const change = (value: string) => fireEvent.change(editor, { target: { value } })
  change('a\nb\n\n')
  expect(screen.getByRole('alert').textContent).toContain('换行')
  expect(editor).toHaveProperty('value', 'a\nb\nc\n')
  // Inserting then deleting a duplicate line must not replace the adjacent CR with CRLF.
  change('a\nb\nc\n中')
  fireEvent.change(editor, { target: { value: 'a\nb\nb\nc\n中', selectionStart: 4 } })
  fireEvent.change(editor, { target: { value: 'a\nb\nc\n中', selectionStart: 2 } })
  const limit = 'a\nb\nc\n中' + 'x'.repeat(524278)
  change(limit)
  expect(editor).toHaveProperty('value', limit)
  // Native undo can combine several backspaces, including a non-default ending.
  const edit = (inputType: string, value: string, selectionStart: number) =>
    fireEvent.input(editor, { inputType, target: { value, selectionStart } })
  const joined = limit.slice(0, 2) + limit.slice(4)
  edit('deleteContentBackward', limit.slice(0, 3) + limit.slice(4), 3)
  edit('deleteContentBackward', joined, 2)
  edit('historyUndo', limit, 4)
  expect(screen.queryByRole('alert')).toBeNull()
  expect(editor).toHaveProperty('value', limit)
  edit('historyRedo', joined, 2)
  expect(editor).toHaveProperty('value', joined)
  edit('historyUndo', limit, 4)
  expect(editor).toHaveProperty('value', limit)
  edit('historyRedo', limit + 'x', 4)
  expect(screen.getByRole('alert').textContent).toContain('无法核对历史换行')
  expect(editor).toHaveProperty('value', limit)
  change(limit + 'x')
  expect(screen.getByRole('alert').textContent).toContain('512 KiB')
  expect(editor).toHaveProperty('value', limit)
  change('a\nb\nc\n')
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.queryByText(/尚未保存/)).toBeNull()
})

test.each([{ size_bytes: 524289 }, { size_bytes: null }, { content: '中', size_bytes: 1 },
  { complete: false }, { content: 'bad\0' }])('不满足完整读取约束的文本只允许预览 %j', async overrides => {
  const user = userEvent.setup()
  vi.stubGlobal('fetch', async (input: RequestInfo | URL) =>
    json(200, readPathFromUrl(input) ? readBody('README.md', overrides) : treeBody([fileNode()])))
  render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem'))
  await screen.findByRole('region', { name: /文件内容/ })
  expect(screen.queryByRole('button', { name: '编辑临时副本' })).toBeNull()
})

test('切换文件前可留在脏草稿，确认放弃才读取目标，原文未变化时直接离开', async () => {
  const user = userEvent.setup()
  const confirm = vi.fn(() => false)
  vi.stubGlobal('confirm', confirm)
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const path = readPathFromUrl(input)
    return json(200, path ? readBody(path, { content: path }) :
      treeBody([fileNode(), fileNode({ path: 'next' }), directoryNode('deep', { truncated: true })]))
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  const original = await screen.findByRole('treeitem', { name: 'README.md' })
  const next = screen.getByRole('treeitem', { name: 'next' })
  await user.click(original)
  await user.click(await screen.findByRole('button', { name: '编辑临时副本' }))
  await user.type(screen.getByRole('textbox'), '!')
  await user.click(screen.getByRole('treeitem', { name: /deep/ }))
  await user.click(next)
  expect(confirm).toHaveBeenCalledTimes(2)
  expect(fetchMock).toHaveBeenCalledTimes(2)
  expect(original.getAttribute('aria-selected')).toBe('true')
  expect(screen.getByRole('textbox')).toHaveProperty('value', 'README.md!')
  confirm.mockReturnValueOnce(true)
  await user.click(next)
  await user.click(await screen.findByRole('button', { name: '编辑临时副本' }))
  expect(screen.getByRole('textbox')).toHaveProperty('value', 'next')
  await user.click(original)
  expect(await screen.findByRole('region', { name: '文件内容：README.md' })).toBeTruthy()
  expect(confirm).toHaveBeenCalledTimes(3)
})

test('加入按钮按草稿状态呈现：完全相同引用已加入时禁用，摘要变化后提供更新并回传新引用', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) return json(200, treeBody([fileNode({ path: 'a.txt' })]))
    if (url.includes('/files/read?')) {
      return json(200, readBody('a.txt', { content: 'NEW_CONTENT', digest: 'b'.repeat(64) }))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onAddReference = vi.fn()
  const referenceStatus = vi.fn<() => 'absent' | 'added' | 'changed'>()
  referenceStatus.mockReturnValue('added')
  render(
    <SessionFiles
      {...defaultProps}
      onAddReference={onAddReference}
      referenceStatus={referenceStatus}
    />,
  )
  await user.click(await screen.findByRole('treeitem', { name: 'a.txt' }))
  const addedButton = await screen.findByRole('button', { name: '已加入草稿' })
  expect(addedButton).toHaveProperty('disabled', true)

  referenceStatus.mockReturnValue('changed')
  await user.click(screen.getByRole('treeitem', { name: 'a.txt' }))
  const updateButton = await screen.findByRole('button', { name: '更新草稿引用' })
  expect(updateButton).toHaveProperty('disabled', false)
  await user.click(updateButton)
  expect(onAddReference).toHaveBeenCalledWith({
    kind: 'file',
    path: 'a.txt',
    digest: 'b'.repeat(64),
    binding: bindingFor(),
    diff_scope: null,
    baseline: null,
  })
})

test('未提供加入回调时不显示加入按钮，完整文本照常预览', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) return json(200, treeBody([fileNode({ path: 'a.txt' })]))
    if (url.includes('/files/read?')) return json(200, readBody('a.txt'))
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionFiles {...defaultProps} />)
  await user.click(await screen.findByRole('treeitem', { name: 'a.txt' }))
  expect(await screen.findByText('file content')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
})

test('预览结果向父级报告引用核对结论：完整文本报告摘要，截断/二进制/权限/不存在报告不可用，取消与瞬态错误不报告', async () => {
  const user = userEvent.setup()
  const gates = new Map<string, ReturnType<typeof deferred<Response>>>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/files/tree?')) {
      return json(
        200,
        treeBody([
          fileNode({ path: 'ok.txt' }),
          fileNode({ path: 'trunc.txt' }),
          fileNode({ path: 'image.bin' }),
          fileNode({ path: 'secret.txt' }),
          fileNode({ path: 'gone.txt' }),
          fileNode({ path: 'denied.txt' }),
          fileNode({ path: 'slow.txt' }),
          fileNode({ path: 'flaky.txt' }),
        ]),
      )
    }
    if (url.includes('/files/read?')) {
      const path = readPathFromUrl(input)
      if (path === 'ok.txt') return json(200, readBody(path, { digest: '1'.repeat(64) }))
      if (path === 'trunc.txt') {
        return json(200, readBody(path, { truncated: true, truncation_reason: 'max_bytes' }))
      }
      if (path === 'image.bin') {
        return json(200, readBody(path, { content_kind: 'binary', content: null, digest: null }))
      }
      if (path === 'secret.txt') return json(200, errorBody('read', 'permission_denied'))
      if (path === 'gone.txt') return json(200, errorBody('read', 'file_not_found'))
      if (path === 'denied.txt') return json(403, { error: 'forbidden' })
      if (path === 'flaky.txt') throw new TypeError('network failed')
      const gate = deferred<Response>()
      gates.set(path, gate)
      return gate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onReferenceObserved = vi.fn()
  render(<SessionFiles {...defaultProps} onReferenceObserved={onReferenceObserved} />)

  const observations = () => onReferenceObserved.mock.calls.map(([item]) => item)
  await user.click(await screen.findByRole('treeitem', { name: 'ok.txt' }))
  await waitFor(() => expect(observations()).toHaveLength(1))
  expect(observations()[0]).toEqual({
    sessionId: 'clw_ses_a',
    kind: 'file',
    path: 'ok.txt',
    diffScope: null,
    status: 'usable',
    digest: '1'.repeat(64),
  })

  await user.click(screen.getByRole('treeitem', { name: 'trunc.txt' }))
  await waitFor(() => expect(observations()).toHaveLength(2))
  expect(observations()[1]).toMatchObject({ path: 'trunc.txt', status: 'unusable', reason: 'truncated' })

  await user.click(screen.getByRole('treeitem', { name: 'image.bin' }))
  await waitFor(() => expect(observations()).toHaveLength(3))
  expect(observations()[2]).toMatchObject({ path: 'image.bin', status: 'unusable', reason: 'binary' })

  await user.click(screen.getByRole('treeitem', { name: 'secret.txt' }))
  await waitFor(() => expect(observations()).toHaveLength(4))
  expect(observations()[3]).toMatchObject({
    path: 'secret.txt',
    status: 'unusable',
    reason: 'permission_denied',
  })

  await user.click(screen.getByRole('treeitem', { name: 'gone.txt' }))
  await waitFor(() => expect(observations()).toHaveLength(5))
  expect(observations()[4]).toMatchObject({
    path: 'gone.txt',
    status: 'unusable',
    reason: 'file_not_found',
  })

  await user.click(screen.getByRole('treeitem', { name: 'denied.txt' }))
  await waitFor(() => expect(observations()).toHaveLength(6))
  expect(observations()[5]).toMatchObject({ path: 'denied.txt', status: 'unusable', reason: 'forbidden' })

  // Transient failures and cancellations carry no verdict about the content.
  await user.click(screen.getByRole('treeitem', { name: 'flaky.txt' }))
  expect(await screen.findByText('无法连接服务器，请检查网络后重试。')).toBeTruthy()
  expect(observations()).toHaveLength(6)

  await user.click(screen.getByRole('treeitem', { name: 'slow.txt' }))
  await user.click(await screen.findByRole('button', { name: '取消加载文件' }))
  expect(await screen.findByText('已取消读取 slow.txt，未显示文件内容。')).toBeTruthy()
  await act(async () => {
    gates.get('slow.txt')!.resolve(json(200, readBody('slow.txt', { digest: '2'.repeat(64) })))
  })
  expect(observations()).toHaveLength(6)
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
})
