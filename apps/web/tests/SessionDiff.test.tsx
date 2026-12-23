import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, test, vi } from 'vitest'
import { SessionDiff, type SessionDiffProps } from '../src/SessionDiff'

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

const defaultProps: SessionDiffProps = {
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

function repoInfo(overrides: Record<string, unknown> = {}) {
  return {
    is_worktree: false,
    branch: 'main',
    head_oid: '1111111111111111111111111111111111111111',
    unborn: false,
    clean: false,
    ...overrides,
  }
}

function statusEntry(overrides: Record<string, unknown> = {}) {
  return {
    path: 'src/main.rs',
    orig_path: null,
    staged: 'unmodified',
    unstaged: 'modified',
    untracked: false,
    renamed: false,
    binary: false,
    submodule: false,
    invalid_utf8: false,
    ...overrides,
  }
}

function statusBody(overrides: Record<string, unknown> = {}) {
  return {
    request_id: 'git_status_1',
    action: 'git_status',
    ok: true,
    binding: bindingFor(),
    path: '',
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'git_status',
    repo: repoInfo(),
    diff_scope: null,
    baseline: null,
    status_entries: [],
    content: null,
    size_bytes: null,
    digest: null,
    binary: false,
    submodule: false,
    renamed: false,
    error: null,
    ...overrides,
  }
}

function diffBody(overrides: Record<string, unknown> = {}) {
  const scope = overrides.diff_scope === 'staged' ? 'staged' : 'unstaged'
  const content = typeof overrides.content === 'string' ? overrides.content : ''
  const path = typeof overrides.path === 'string' ? overrides.path : ''
  return {
    request_id: 'git_diff_1',
    action: 'git_diff',
    ok: true,
    binding: bindingFor(),
    path,
    complete: true,
    truncated: false,
    truncation_reason: null,
    content_kind: 'diff',
    repo: repoInfo(),
    diff_scope: scope,
    baseline: scope === 'staged' ? 'head_to_index' : 'index_to_worktree',
    status_entries: [],
    content,
    size_bytes: content.length,
    digest: 'a'.repeat(64),
    binary: false,
    submodule: false,
    renamed: false,
    error: null,
    ...overrides,
  }
}

function errorBody(
  action: 'git_status' | 'git_diff',
  code: string,
  overrides: Record<string, unknown> = {},
) {
  return {
    request_id: 'git_error_1',
    action,
    ok: false,
    binding: bindingFor(),
    path: '',
    complete: false,
    truncated: false,
    truncation_reason: null,
    content_kind: null,
    repo: null,
    diff_scope: action === 'git_diff' ? 'unstaged' : null,
    baseline: null,
    status_entries: [],
    content: null,
    size_bytes: null,
    digest: null,
    binary: false,
    submodule: false,
    renamed: false,
    error: code,
    ...overrides,
  }
}

function actionForUrl(url: string): 'git_status' | 'git_diff' {
  return url.includes('/git/status') ? 'git_status' : 'git_diff'
}

test('Git 差异面板加载状态与差异，切换范围与文件后读取对应 path，使用同源凭据与可访问名称', async () => {
  const user = userEvent.setup()
  const statusGate = deferred<Response>()
  const diffGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return statusGate.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return diffGate.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=staged') {
      return json(
        200,
        diffBody({
          diff_scope: 'staged',
          content: 'diff --git a/README.md b/README.md\n@@ -1 +1 @@\n-old\n+staged\n',
        }),
      )
    }
    if (
      url ===
      '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=staged&path=src%2Fmain.rs'
    ) {
      return json(
        200,
        diffBody({
          diff_scope: 'staged',
          path: 'src/main.rs',
          content: 'diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n-a\n+staged-main\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  expect(screen.getByText('正在加载 Git 状态…')).toBeTruthy()
  expect(screen.getByRole('button', { name: '取消加载 Git 状态' })).toBeTruthy()
  expect(fetchMock).toHaveBeenCalledTimes(2)
  const statusCall = fetchMock.mock.calls.find(([input]) =>
    String(input).includes('/git/status'),
  )
  const diffCall = fetchMock.mock.calls.find(([input]) => String(input).includes('/git/diff'))
  expect(statusCall?.[1]).toMatchObject({ credentials: 'same-origin' })
  expect(statusCall?.[1]?.signal).toBeTruthy()
  expect(diffCall?.[1]).toMatchObject({ credentials: 'same-origin' })
  expect(diffCall?.[1]?.signal).toBeTruthy()

  await act(async () => {
    statusGate.resolve(
      json(
        200,
        statusBody({
          status_entries: [
            statusEntry({ path: 'src/main.rs', unstaged: 'modified' }),
            statusEntry({
              path: 'README.md',
              staged: 'added',
              unstaged: 'unmodified',
            }),
          ],
        }),
      ),
    )
  })
  expect(await screen.findByText('2 项改动')).toBeTruthy()
  expect(screen.getByText('main')).toBeTruthy()
  expect(screen.getByText('1111111')).toBeTruthy()
  expect(screen.getByText('正在读取全部未暂存差异…')).toBeTruthy()
  expect(screen.getByRole('button', { name: '取消加载差异' })).toBeTruthy()

  await act(async () => {
    diffGate.resolve(
      json(
        200,
        diffBody({
          content:
            'diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n-old\n+new\n',
        }),
      ),
    )
  })
  const allDiff = await screen.findByRole('region', { name: '差异内容：全部改动' })
  expect(allDiff.textContent).toContain('-old')
  expect(allDiff.textContent).toContain('+new')
  expect(screen.getByText(/完整差异/)).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
  expect(document.querySelector('[aria-label="全部改动"]')).toBeNull()

  await user.click(screen.getByRole('button', { name: '已暂存' }))
  const stagedDiff = await screen.findByRole('region', { name: '差异内容：全部改动' })
  expect(stagedDiff.textContent).toContain('+staged')
  expect(
    fetchMock.mock.calls.some(
      ([input]) =>
        String(input) === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=staged',
    ),
  ).toBe(true)
  expect(screen.getByRole('button', { name: '已暂存' }).getAttribute('aria-pressed')).toBe(
    'true',
  )

  const mainEntry = screen.getByRole('button', { name: /src\/main\.rs/ })
  expect(mainEntry.getAttribute('aria-pressed')).toBe('false')
  await user.click(mainEntry)
  expect(mainEntry.getAttribute('aria-pressed')).toBe('true')
  const fileDiff = await screen.findByRole('region', { name: '差异内容：src/main.rs' })
  expect(fileDiff.textContent).toContain('+staged-main')
  expect(
    fetchMock.mock.calls.some(
      ([input]) =>
        String(input) ===
        '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=staged&path=src%2Fmain.rs',
    ),
  ).toBe(true)

  await user.click(screen.getByRole('button', { name: '查看全部改动' }))
  await screen.findByRole('region', { name: '差异内容：全部改动' })
})

test('干净仓库分别显示状态与差异空态', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(200, statusBody({ repo: repoInfo({ clean: true }), status_entries: [] }))
    }
    if (url.includes('/git/diff?')) {
      return json(
        200,
        diffBody({
          repo: repoInfo({ clean: true }),
          content: '',
          digest: 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  expect(await screen.findByText('工作区干净')).toBeTruthy()
  expect(
    screen.getByText('当前会话绑定的 Git 仓库没有未提交或未跟踪的改动。'),
  ).toBeTruthy()
  expect(await screen.findByText('当前范围没有可显示的差异。')).toBeTruthy()
  expect(screen.getByText('干净')).toBeTruthy()
  expect(screen.queryByRole('region', { name: /差异内容/ })).toBeNull()
})

test('非 Git 仓库显示 non-repo 状态且不展示差异', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    return json(422, errorBody(actionForUrl(url), 'not_a_git_repository'))
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain('不是 Git 仓库')
  expect(screen.getByRole('button', { name: '重试加载 Git 状态' })).toBeTruthy()
  expect(screen.queryByRole('region', { name: /差异内容/ })).toBeNull()
  expect(screen.queryByText('正在加载 Git 状态…')).toBeNull()
})

test.each([
  {
    name: 'git_failed',
    status: 422,
    code: 'git_failed',
    expected: 'Git 命令执行失败',
  },
  {
    name: 'invalid_git_metadata',
    status: 422,
    code: 'invalid_git_metadata',
    expected: 'Git 元数据损坏',
  },
  {
    name: 'git_unavailable',
    status: 503,
    code: 'git_unavailable',
    expected: '无法使用 Git',
  },
  {
    name: 'git_config_forbidden',
    status: 403,
    code: 'git_config_forbidden',
    expected: '仓库配置包含受限制的选项',
  },
  {
    name: 'git_metadata_outside_root',
    status: 403,
    code: 'git_metadata_outside_root',
    expected: 'Git 元数据位于允许范围之外',
  },
  {
    name: 'permission_denied',
    status: 403,
    code: 'permission_denied',
    expected: '没有权限读取',
  },
  {
    name: 'forbidden',
    status: 403,
    code: 'forbidden',
    expected: '没有查看 Git 差异的权限',
  },
  {
    name: 'unreadable',
    status: 422,
    code: 'unreadable',
    expected: 'Git 结果无法读取',
  },
  {
    name: 'generation_mismatch',
    status: 409,
    code: 'generation_mismatch',
    expected: '连接代次已变化',
  },
  {
    name: 'environment_offline',
    status: 409,
    code: 'environment_offline',
    expected: '运行环境已离线',
  },
  {
    name: 'environment_revoked',
    status: 409,
    code: 'environment_revoked',
    expected: '运行环境已撤销',
  },
  {
    name: 'target_unavailable',
    status: 503,
    code: 'target_unavailable',
    expected: '运行环境当前不可用',
  },
  {
    name: 'target_mismatch',
    status: 502,
    code: 'target_mismatch',
    expected: '目标不一致',
  },
])('Git 状态错误 $name 显示稳定提示且不渲染差异', async ({ status, code, expected }) => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    return json(status, errorBody(actionForUrl(url), code))
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain(expected)
  expect(screen.getByRole('button', { name: '重试加载 Git 状态' })).toBeTruthy()
  expect(screen.queryByRole('region', { name: /差异内容/ })).toBeNull()
})

test('网络错误显示稳定提示并可重试加载状态与差异', async () => {
  const user = userEvent.setup()
  let statusCalls = 0
  let diffCalls = 0
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      statusCalls += 1
      if (statusCalls === 1) throw new TypeError('network failed')
      return json(
        200,
        statusBody({ status_entries: [statusEntry({ path: 'retry.txt' })] }),
      )
    }
    if (url.includes('/git/diff?')) {
      diffCalls += 1
      if (diffCalls === 1) throw new TypeError('network failed')
      return json(200, diffBody({ content: 'diff --git a/retry.txt b/retry.txt\n+RETRY_OK\n' }))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toContain('无法连接服务器')
  await user.click(screen.getByRole('button', { name: '重试加载 Git 状态' }))
  expect(await screen.findByRole('button', { name: /retry\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+RETRY_OK')).toBeTruthy()
  expect(statusCalls).toBe(2)
  expect(diffCalls).toBe(2)
})

test('二进制、无效 UTF-8 与非 UTF-8 路径条目只显示状态，不渲染响应夹带内容', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(
        200,
        statusBody({
          status_entries: [
            statusEntry({
              path: 'image.bin',
              unstaged: 'modified',
              binary: true,
            }),
            statusEntry({
              path: 'bad.txt',
              unstaged: 'modified',
              invalid_utf8: true,
            }),
            statusEntry({
              path: null,
              staged: 'unmodified',
              unstaged: 'modified',
              invalid_utf8: true,
            }),
          ],
        }),
      )
    }
    if (url.includes('path=image.bin')) {
      return json(
        200,
        diffBody({
          path: 'image.bin',
          content_kind: 'binary',
          content: 'BINARY_SECRET',
          binary: true,
          digest: null,
          size_bytes: 4,
        }),
      )
    }
    if (url.includes('path=bad.txt')) {
      return json(
        200,
        diffBody({
          path: 'bad.txt',
          content_kind: 'invalid_utf8',
          content: 'INVALID_SECRET',
          digest: null,
          size_bytes: 5,
        }),
      )
    }
    if (url.includes('/git/diff?')) {
      return json(200, diffBody({ content: 'diff --git a/a b/a\n+base\n' }))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  const invalidPath = await screen.findByRole('button', { name: /非 UTF-8 路径/ })
  expect((invalidPath as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText('二进制')).toBeTruthy()

  await user.click(screen.getByRole('button', { name: /image\.bin/ }))
  expect(await screen.findByText('该差异属于二进制文件，无法以文本显示。')).toBeTruthy()
  expect(screen.getAllByText('二进制')).toHaveLength(2)
  expect(screen.queryByText(/BINARY_SECRET/)).toBeNull()
  expect(screen.queryByRole('region', { name: /差异内容/ })).toBeNull()

  await user.click(screen.getByRole('button', { name: /bad\.txt/ }))
  expect(
    await screen.findByText('差异内容不是有效的 UTF-8 文本，无法显示。'),
  ).toBeTruthy()
  expect(screen.queryByText(/INVALID_SECRET/)).toBeNull()
  expect(screen.queryByRole('region', { name: /差异内容/ })).toBeNull()
})

test('状态与差异截断时显示明确截断提示，差异仅作为部分内容展示', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(
        200,
        statusBody({
          complete: false,
          truncated: true,
          truncation_reason: 'max_entries',
          status_entries: [statusEntry({ path: 'src/main.rs' })],
        }),
      )
    }
    if (url.includes('/git/diff?')) {
      return json(
        200,
        diffBody({
          complete: false,
          truncated: true,
          truncation_reason: 'max_bytes',
          digest: null,
          size_bytes: 600000,
          content: 'diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n+partial\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  expect(
    await screen.findByText('Git 状态超过 1000 条上限，仅显示前 1000 条改动。'),
  ).toBeTruthy()
  expect(
    await screen.findByText('差异超过 512 KiB 输出上限，仅显示前 512 KiB 内容，摘要不可用。'),
  ).toBeTruthy()
  expect(screen.getAllByText('已截断')).toHaveLength(2)
  expect(screen.getByText(/部分差异/)).toBeTruthy()
  const region = screen.getByRole('region', { name: '差异内容：全部改动' })
  expect(region.textContent).toContain('+partial')
})

test('响应绑定、基线或格式不一致时拒绝展示，不渲染夹带内容', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(
        200,
        statusBody({
          status_entries: [
            statusEntry({ path: 'a.txt', staged: 'unmodified', unstaged: 'modified' }),
            statusEntry({ path: 'b.txt', staged: 'unmodified', unstaged: 'modified' }),
          ],
        }),
      )
    }
    if (url.includes('path=a.txt')) {
      return json(
        200,
        diffBody({
          path: 'a.txt',
          content: 'WRONG_BINDING_SECRET',
          binding: bindingFor({ connection_generation: 6 }),
        }),
      )
    }
    if (url.includes('path=b.txt')) {
      return json(
        200,
        diffBody({
          path: 'b.txt',
          content: 'WRONG_BASELINE_SECRET',
          baseline: 'head_to_index',
        }),
      )
    }
    if (url.includes('/git/diff?')) {
      return json(200, diffBody({ content: 'diff --git a/a b/a\n+base\n' }))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  await screen.findByRole('button', { name: /a\.txt/ })
  await user.click(screen.getByRole('button', { name: /a\.txt/ }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    'Git 响应与当前会话或连接代次不一致',
  )
  expect(screen.queryByText(/WRONG_BINDING_SECRET/)).toBeNull()

  await user.click(screen.getByRole('button', { name: /b\.txt/ }))
  expect((await screen.findByRole('alert')).textContent).toContain(
    'Git 响应与当前会话或连接代次不一致',
  )
  expect(screen.queryByText(/WRONG_BASELINE_SECRET/)).toBeNull()
})

test('状态响应绑定不一致或格式无效时拒绝展示条目或内容', async () => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(
        200,
        statusBody({
          binding: bindingFor({ connection_generation: 6 }),
          status_entries: [statusEntry({ path: 'secret.txt' })],
        }),
      )
    }
    return json(200, diffBody({ content: 'SECRET_DIFF' }))
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  expect((await screen.findByRole('alert')).textContent).toContain(
    'Git 响应与当前会话或连接代次不一致',
  )
  expect(screen.queryByRole('button', { name: /secret\.txt/ })).toBeNull()
  expect(screen.queryByText(/SECRET_DIFF/)).toBeNull()
  cleanup()

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/git/status?')) {
        return json(200, statusBody({ content_kind: 'diff' }))
      }
      return json(200, diffBody({ content: 'SECRET_DIFF' }))
    }),
  )
  render(<SessionDiff {...defaultProps} />)
  expect((await screen.findByRole('alert')).textContent).toContain('Git 响应格式无效')
  expect(screen.queryByText(/SECRET_DIFF/)).toBeNull()
})

test('离线、失联与代次缺失状态阻止请求并给出稳定提示', async () => {
  const fetchMock = vi.fn()
  vi.stubGlobal('fetch', fetchMock)
  const { rerender } = render(<SessionDiff {...defaultProps} environmentStatus="offline" />)
  expect(screen.getByRole('alert').textContent).toContain('运行环境已离线')
  expect(screen.queryByRole('button', { name: '重试加载 Git 状态' })).toBeNull()
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(<SessionDiff {...defaultProps} environmentStatus="revoked" />)
  expect(screen.getByRole('alert').textContent).toContain('运行环境已撤销')
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(<SessionDiff {...defaultProps} environmentStatus="online" connection="connecting" />)
  expect(screen.getByRole('alert').textContent).toContain('实时连接正在建立')
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(
    <SessionDiff {...defaultProps} environmentStatus="online" connection="reconnecting" />,
  )
  expect(screen.getByRole('alert').textContent).toContain('实时连接已断开')
  expect(fetchMock).not.toHaveBeenCalled()

  rerender(
    <SessionDiff
      {...defaultProps}
      environmentStatus="online"
      connection="connected"
      connectionGeneration={null}
    />,
  )
  expect(screen.getByRole('alert').textContent).toContain('连接代次已变化或缺失')
  expect(fetchMock).not.toHaveBeenCalled()
})

test('取消加载 Git 状态后显示取消状态，迟到响应不覆盖取消结果', async () => {
  const user = userEvent.setup()
  const statusGate = deferred<Response>()
  const diffGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) return statusGate.promise
    if (url.includes('/git/diff?')) return diffGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionDiff {...defaultProps} />)

  await user.click(await screen.findByRole('button', { name: '取消加载 Git 状态' }))
  expect(screen.getByText('已取消加载 Git 状态，未显示仓库内容。')).toBeTruthy()
  await waitFor(() =>
    expect(document.activeElement?.textContent).toContain('已取消加载 Git 状态'),
  )

  await act(async () => {
    statusGate.resolve(
      json(200, statusBody({ status_entries: [statusEntry({ path: 'late.txt' })] })),
    )
    diffGate.resolve(json(200, diffBody({ content: 'LATE_DIFF' })))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(screen.queryByText('late.txt')).toBeNull()
  expect(screen.queryByText(/LATE_DIFF/)).toBeNull()
  expect(screen.getByText('已取消加载 Git 状态，未显示仓库内容。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重新加载 Git 状态' })).toBeTruthy()
})

test('取消加载 Git 状态后的迟到 401 不触发全局会话失效且保持取消状态', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const gate = deferred<Response>()
  vi.stubGlobal('fetch', vi.fn(async () => gate.promise))
  render(<SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />)

  await user.click(await screen.findByRole('button', { name: '取消加载 Git 状态' }))
  expect(screen.getByText('已取消加载 Git 状态，未显示仓库内容。')).toBeTruthy()
  await act(async () => {
    gate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('已取消加载 Git 状态，未显示仓库内容。')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('取消读取差异后迟到响应不展示内容，迟到 401 不触发全局会话失效', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const diffGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(
        200,
        statusBody({ status_entries: [statusEntry({ path: 'slow.txt' })] }),
      )
    }
    if (url.includes('/git/diff?')) return diffGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />)

  await screen.findByRole('button', { name: /slow\.txt/ })
  expect(screen.getByText('正在读取全部未暂存差异…')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '取消加载差异' }))
  expect(screen.getByText('已取消读取差异，未显示差异内容。')).toBeTruthy()
  expect(screen.getByRole('button', { name: '重新读取差异' })).toBeTruthy()

  await act(async () => {
    diffGate.resolve(json(200, diffBody({ content: 'LATE_SECRET' })))
    await Promise.resolve()
  })
  expect(screen.queryByText(/LATE_SECRET/)).toBeNull()
  expect(screen.getByText('已取消读取差异，未显示差异内容。')).toBeTruthy()
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('取消读取差异后的迟到 401 不触发全局会话失效且保持取消状态', async () => {
  const user = userEvent.setup()
  const onSessionExpired = vi.fn()
  const diffGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) {
      return json(200, statusBody({ status_entries: [statusEntry({ path: 'slow.txt' })] }))
    }
    if (url.includes('/git/diff?')) return diffGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  render(<SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />)

  await screen.findByRole('button', { name: /slow\.txt/ })
  await user.click(screen.getByRole('button', { name: '取消加载差异' }))
  await act(async () => {
    diffGate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByText('已取消读取差异，未显示差异内容。')).toBeTruthy()
  expect(screen.queryByRole('alert')).toBeNull()
})

test('当前请求收到 401 时触发全局会话失效（状态与差异）', async () => {
  const onSessionExpired = vi.fn()
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => json(401, { error: 'unauthenticated' })),
  )
  const { unmount } = render(
    <SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  expect((await screen.findByRole('alert')).textContent).toContain('登录已失效')
  expect(onSessionExpired).toHaveBeenCalledTimes(1)
  unmount()

  const onDiffExpired = vi.fn()
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/git/status?')) {
        return json(200, statusBody({ status_entries: [statusEntry({ path: 'a.txt' })] }))
      }
      return json(401, { error: 'unauthenticated' })
    }),
  )
  render(<SessionDiff {...defaultProps} onSessionExpired={onDiffExpired} />)
  expect((await screen.findByRole('alert')).textContent).toContain('登录已失效')
  expect(onDiffExpired).toHaveBeenCalledTimes(1)
})

test('切换会话后旧会话的迟到状态和差异响应不会覆盖新会话', async () => {
  const statusA = deferred<Response>()
  const diffA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return statusA.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return diffA.promise
    }
    if (url === '/api/sessions/clw_ses_b/git/status?expected_generation=7') {
      return json(
        200,
        statusBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          status_entries: [statusEntry({ path: 'b-only.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_b/git/diff?expected_generation=7&scope=unstaged') {
      return json(
        200,
        diffBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          content: 'diff --git a/b-only.txt b/b-only.txt\n+B_DIFF\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionDiff {...defaultProps} />)
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  rerender(<SessionDiff {...defaultProps} sessionId="clw_ses_b" />)
  expect(await screen.findByRole('button', { name: /b-only\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+B_DIFF')).toBeTruthy()

  await act(async () => {
    statusA.resolve(
      json(
        200,
        statusBody({
          status_entries: [statusEntry({ path: 'a-secret.txt' })],
        }),
      ),
    )
    diffA.resolve(json(200, diffBody({ content: 'diff --git a/a b/a\n+A_SECRET\n' })))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(screen.queryByRole('button', { name: /a-secret\.txt/ })).toBeNull()
  expect(screen.queryByText(/A_SECRET/)).toBeNull()
  expect(screen.getByRole('button', { name: /b-only\.txt/ })).toBeTruthy()
  expect(screen.getByText('+B_DIFF')).toBeTruthy()
})

test('切换会话后旧会话的迟到 401 不触发全局会话失效且保留新会话视图', async () => {
  const onSessionExpired = vi.fn()
  const statusA = deferred<Response>()
  const diffA = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.startsWith('/api/sessions/clw_ses_a/')) {
      return url.includes('/git/status') ? statusA.promise : diffA.promise
    }
    if (url === '/api/sessions/clw_ses_b/git/status?expected_generation=7') {
      return json(
        200,
        statusBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          status_entries: [statusEntry({ path: 'b.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_b/git/diff?expected_generation=7&scope=unstaged') {
      return json(
        200,
        diffBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          content: 'diff --git a/b.txt b/b.txt\n+B_VIEW\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  rerender(
    <SessionDiff
      {...defaultProps}
      sessionId="clw_ses_b"
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(await screen.findByRole('button', { name: /b\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+B_VIEW')).toBeTruthy()
  await act(async () => {
    statusA.resolve(json(401, { error: 'unauthenticated' }))
    diffA.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.getByRole('button', { name: /b\.txt/ })).toBeTruthy()
  expect(screen.getByText('+B_VIEW')).toBeTruthy()
})

test('连接代次变化会清除旧 Git 内容，并按新代次重新加载', async () => {
  const statusGen8 = deferred<Response>()
  const diffGen8 = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return json(
        200,
        statusBody({
          status_entries: [statusEntry({ path: 'old.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return json(200, diffBody({ content: 'diff --git a/old b/old\n-OLD_DIFF\n' }))
    }
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=8') {
      return statusGen8.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=8&scope=unstaged') {
      return diffGen8.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionDiff {...defaultProps} />)
  expect(await screen.findByRole('button', { name: /old\.txt/ })).toBeTruthy()
  expect(await screen.findByText('-OLD_DIFF')).toBeTruthy()

  rerender(<SessionDiff {...defaultProps} connectionGeneration={8} />)
  expect(screen.queryByText(/-OLD_DIFF/)).toBeNull()
  expect(screen.queryByRole('button', { name: /old\.txt/ })).toBeNull()
  expect(screen.getByText(/连接代次已变化（7 → 8）/)).toBeTruthy()
  expect(screen.getByText('正在加载 Git 状态…')).toBeTruthy()

  await act(async () => {
    statusGen8.resolve(
      json(
        200,
        statusBody({
          binding: bindingFor({ connection_generation: 8 }),
          status_entries: [statusEntry({ path: 'new.txt' })],
        }),
      ),
    )
    diffGen8.resolve(
      json(
        200,
        diffBody({
          binding: bindingFor({ connection_generation: 8 }),
          content: 'diff --git a/new b/new\n+NEW_DIFF\n',
        }),
      ),
    )
  })
  expect(await screen.findByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+NEW_DIFF')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /old\.txt/ })).toBeNull()
})

test('连接代次变化后旧代次的迟到状态与差异响应不覆盖新代次视图', async () => {
  const onSessionExpired = vi.fn()
  const oldStatus = deferred<Response>()
  const oldDiff = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return oldStatus.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return oldDiff.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=8') {
      return json(
        200,
        statusBody({
          binding: bindingFor({ connection_generation: 8 }),
          status_entries: [statusEntry({ path: 'new.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=8&scope=unstaged') {
      return json(
        200,
        diffBody({
          binding: bindingFor({ connection_generation: 8 }),
          content: 'diff --git a/new b/new\n+NEW_GEN\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  rerender(
    <SessionDiff
      {...defaultProps}
      connectionGeneration={8}
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(await screen.findByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+NEW_GEN')).toBeTruthy()

  await act(async () => {
    oldStatus.resolve(
      json(
        200,
        statusBody({
          status_entries: [statusEntry({ path: 'stale.txt' })],
        }),
      ),
    )
    oldDiff.resolve(
      json(200, diffBody({ content: 'diff --git a/stale b/stale\n+STALE_GEN7\n' })),
    )
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(screen.queryByRole('button', { name: /stale\.txt/ })).toBeNull()
  expect(screen.queryByText(/STALE_GEN7/)).toBeNull()
  expect(screen.getByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(screen.getByText('+NEW_GEN')).toBeTruthy()
  expect(screen.getByText(/连接代次已变化（7 → 8）/)).toBeTruthy()
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('连接代次变化后旧代次的迟到 401 不触发全局会话失效且保留新代次视图', async () => {
  const onSessionExpired = vi.fn()
  const oldStatus = deferred<Response>()
  const oldDiff = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return oldStatus.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return oldDiff.promise
    }
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=8') {
      return json(
        200,
        statusBody({
          binding: bindingFor({ connection_generation: 8 }),
          status_entries: [statusEntry({ path: 'new.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=8&scope=unstaged') {
      return json(
        200,
        diffBody({
          binding: bindingFor({ connection_generation: 8 }),
          content: 'diff --git a/new b/new\n+NEW_GEN\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(
    <SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  rerender(
    <SessionDiff
      {...defaultProps}
      connectionGeneration={8}
      onSessionExpired={onSessionExpired}
    />,
  )
  expect(await screen.findByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+NEW_GEN')).toBeTruthy()

  await act(async () => {
    oldStatus.resolve(json(401, { error: 'unauthenticated' }))
    oldDiff.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
  expect(screen.queryByRole('alert')).toBeNull()
  expect(screen.getByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(screen.getByText('+NEW_GEN')).toBeTruthy()
})

test('组件卸载后的迟到 401 不触发全局会话失效', async () => {
  const onSessionExpired = vi.fn()
  const statusGate = deferred<Response>()
  const diffGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.includes('/git/status?')) return statusGate.promise
    if (url.includes('/git/diff?')) return diffGate.promise
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { unmount } = render(
    <SessionDiff {...defaultProps} onSessionExpired={onSessionExpired} />,
  )
  await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
  unmount()
  await act(async () => {
    statusGate.resolve(json(401, { error: 'unauthenticated' }))
    diffGate.resolve(json(401, { error: 'unauthenticated' }))
    await Promise.resolve()
    await Promise.resolve()
  })
  expect(onSessionExpired).not.toHaveBeenCalled()
})

test('已加载后点击刷新会同时重新请求状态与差异，短暂显示加载并聚焦取消按钮', async () => {
  const user = userEvent.setup()
  const refreshStatus = deferred<Response>()
  const refreshDiff = deferred<Response>()
  let statusCalls = 0
  let diffCalls = 0
  const statusUrl = '/api/sessions/clw_ses_a/git/status?expected_generation=7'
  const diffUrl = '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged'
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === statusUrl) {
      statusCalls += 1
      if (statusCalls === 1) {
        return json(
          200,
          statusBody({
            status_entries: [statusEntry({ path: 'old.txt' })],
          }),
        )
      }
      return refreshStatus.promise
    }
    if (url === diffUrl) {
      diffCalls += 1
      if (diffCalls === 1) {
        return json(200, diffBody({ content: 'diff --git a/old b/old\n+OLD_READY\n' }))
      }
      return refreshDiff.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  render(<SessionDiff {...defaultProps} />)
  expect(await screen.findByRole('button', { name: /old\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+OLD_READY')).toBeTruthy()
  expect(statusCalls).toBe(1)
  expect(diffCalls).toBe(1)

  await user.click(screen.getByRole('button', { name: '刷新 Git 差异' }))
  await waitFor(() => expect(statusCalls).toBe(2))
  await waitFor(() => expect(diffCalls).toBe(2))
  expect(screen.getByText('正在加载 Git 状态…')).toBeTruthy()
  expect(screen.getByRole('button', { name: '取消加载 Git 状态' })).toBeTruthy()
  expect(screen.queryByText('+OLD_READY')).toBeNull()
  await waitFor(() =>
    expect(document.activeElement?.getAttribute('aria-label')).toBe('取消加载 Git 状态'),
  )
  expect(
    fetchMock.mock.calls.filter(([input]) => String(input) === statusUrl),
  ).toHaveLength(2)
  expect(fetchMock.mock.calls.filter(([input]) => String(input) === diffUrl)).toHaveLength(2)

  await act(async () => {
    refreshStatus.resolve(
      json(
        200,
        statusBody({
          status_entries: [statusEntry({ path: 'new.txt' })],
        }),
      ),
    )
    refreshDiff.resolve(
      json(200, diffBody({ content: 'diff --git a/new b/new\n+NEW_REFRESH\n' })),
    )
  })
  expect(await screen.findByRole('button', { name: /new\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+NEW_REFRESH')).toBeTruthy()
})

test('仅通过 props 在会话间切换后再切回旧会话，不恢复旧会话选中路径', async () => {
  const user = userEvent.setup()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === '/api/sessions/clw_ses_a/git/status?expected_generation=7') {
      return json(
        200,
        statusBody({ status_entries: [statusEntry({ path: 'a.txt' })] }),
      )
    }
    if (url === '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged') {
      return json(200, diffBody({ content: 'diff --git a/a b/a\n+A_ALL\n' }))
    }
    if (
      url ===
      '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged&path=a.txt'
    ) {
      return json(
        200,
        diffBody({ path: 'a.txt', content: 'diff --git a/a.txt b/a.txt\n+A_FILE\n' }),
      )
    }
    if (url === '/api/sessions/clw_ses_b/git/status?expected_generation=7') {
      return json(
        200,
        statusBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          status_entries: [statusEntry({ path: 'b.txt' })],
        }),
      )
    }
    if (url === '/api/sessions/clw_ses_b/git/diff?expected_generation=7&scope=unstaged') {
      return json(
        200,
        diffBody({
          binding: bindingFor({ session_id: 'clw_ses_b' }),
          content: 'diff --git a/b b/b\n+B_ALL\n',
        }),
      )
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)

  const { rerender } = render(<SessionDiff {...defaultProps} />)
  await user.click(await screen.findByRole('button', { name: /a\.txt/ }))
  expect(await screen.findByRole('region', { name: '差异内容：a.txt' })).toBeTruthy()
  expect(await screen.findByText('+A_FILE')).toBeTruthy()

  rerender(<SessionDiff {...defaultProps} sessionId="clw_ses_b" />)
  expect(await screen.findByRole('button', { name: /b\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+B_ALL')).toBeTruthy()
  expect(screen.queryByRole('region', { name: '差异内容：a.txt' })).toBeNull()

  rerender(<SessionDiff {...defaultProps} sessionId="clw_ses_a" />)
  expect(await screen.findByRole('button', { name: /a\.txt/ })).toBeTruthy()
  expect(await screen.findByText('+A_ALL')).toBeTruthy()
  expect(screen.queryByRole('region', { name: '差异内容：a.txt' })).toBeNull()
  expect(screen.getByRole('region', { name: '差异内容：全部改动' })).toBeTruthy()
})

test('完整非空文本差异提供加入草稿引用（路径、范围、基线、完整 SHA-256 与七维 binding），整仓差异路径为空并随范围/路径切换；干净、空、截断或二进制差异不提供', async () => {
  const user = userEvent.setup()
  const diffFor: Record<string, Record<string, unknown>> = {
    'unstaged|': { content: 'diff --git a/src/main.rs b/src/main.rs\n+ALL\n', digest: 'd1'.repeat(32) },
    'unstaged|src/main.rs': { path: 'src/main.rs', content: '+MAIN\n', digest: 'd2'.repeat(32) },
    'staged|src/main.rs': {
      diff_scope: 'staged',
      baseline: 'head_to_index',
      path: 'src/main.rs',
      content: '+STAGED\n',
      digest: 'd3'.repeat(32),
    },
    'staged|': {
      diff_scope: 'staged',
      baseline: 'head_to_index',
      content: '+STAGED_ALL\n',
      digest: null,
    },
  }
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = new URL(String(input), 'https://localhost')
    if (url.pathname.endsWith('/git/status')) {
      return json(
        200,
        statusBody({
          status_entries: [
            statusEntry({ path: 'src/main.rs', staged: 'modified', unstaged: 'modified' }),
          ],
        }),
      )
    }
    if (url.pathname.endsWith('/git/diff')) {
      const key = `${url.searchParams.get('scope')}|${url.searchParams.get('path') ?? ''}`
      return json(200, diffBody({ diff_scope: url.searchParams.get('scope'), ...diffFor[key] }))
    }
    throw new Error('unexpected request ' + url.toString())
  })
  vi.stubGlobal('fetch', fetchMock)
  const onAddReference = vi.fn()
  const referenceStatus = vi.fn(() => 'absent' as const)
  render(
    <SessionDiff
      {...defaultProps}
      onAddReference={onAddReference}
      referenceStatus={referenceStatus}
    />,
  )

  // Whole-repository unstaged diff: empty path, index_to_worktree baseline.
  const addAll = await screen.findByRole('button', { name: '加入草稿引用' })
  expect(onAddReference).not.toHaveBeenCalled()
  await user.click(addAll)
  expect(onAddReference).toHaveBeenLastCalledWith({
    kind: 'diff',
    path: '',
    digest: 'd1'.repeat(32),
    binding: bindingFor(),
    diff_scope: 'unstaged',
    baseline: 'index_to_worktree',
  })

  // Selecting an entry narrows the reference to that path.
  await user.click(screen.getByRole('button', { name: /src\/main\.rs/ }))
  expect(await screen.findByText('+MAIN')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '加入草稿引用' }))
  expect(onAddReference).toHaveBeenLastCalledWith({
    kind: 'diff',
    path: 'src/main.rs',
    digest: 'd2'.repeat(32),
    binding: bindingFor(),
    diff_scope: 'unstaged',
    baseline: 'index_to_worktree',
  })

  // Switching the scope yields the staged baseline.
  await user.click(screen.getByRole('button', { name: '已暂存' }))
  expect(await screen.findByText('+STAGED')).toBeTruthy()
  await user.click(screen.getByRole('button', { name: '加入草稿引用' }))
  expect(onAddReference).toHaveBeenLastCalledWith({
    kind: 'diff',
    path: 'src/main.rs',
    digest: 'd3'.repeat(32),
    binding: bindingFor(),
    diff_scope: 'staged',
    baseline: 'head_to_index',
  })
  expect(referenceStatus).toHaveBeenLastCalledWith({
    kind: 'diff',
    path: 'src/main.rs',
    digest: 'd3'.repeat(32),
    binding: bindingFor(),
    diff_scope: 'staged',
    baseline: 'head_to_index',
  })
  expect(onAddReference).toHaveBeenCalledTimes(3)

  // A digest-less diff (binary / truncated responses never carry one) is not referenceable.
  await user.click(screen.getByRole('button', { name: '查看全部改动' }))
  expect(await screen.findByText('+STAGED_ALL')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
})

test.each([
  {
    name: '干净工作区空差异',
    status: { repo: repoInfo({ clean: true }), status_entries: [] },
    diff: { content: '' },
  },
  {
    name: '截断差异',
    diff: { truncated: true, truncation_reason: 'max_bytes', digest: null },
  },
  {
    name: '二进制差异',
    diff: { content_kind: 'binary', content: null, digest: null, binary: true },
  },
])('$name 不提供加入草稿引用', async ({ status, diff }) => {
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.endsWith('/git/status?expected_generation=7')) return json(200, statusBody(status))
    if (url.endsWith('/git/diff?expected_generation=7&scope=unstaged')) {
      return json(200, diffBody(diff))
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onAddReference = vi.fn()
  render(<SessionDiff {...defaultProps} onAddReference={onAddReference} />)
  await waitFor(() => expect(screen.queryByText('正在加载 Git 状态…')).toBeNull())
  await waitFor(() => expect(screen.queryByText('正在读取全部未暂存差异…')).toBeNull())
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
  expect(onAddReference).not.toHaveBeenCalled()
})

test('差异结果向父级报告引用核对结论：完整差异报告摘要，刷新后摘要变化报告新摘要，为空/截断/二进制/权限/非 Git 报告不可用，取消与瞬态错误不报告', async () => {
  const user = userEvent.setup()
  const diffUrl = '/api/sessions/clw_ses_a/git/diff?expected_generation=7&scope=unstaged'
  const statusUrl = '/api/sessions/clw_ses_a/git/status?expected_generation=7'
  let diffCalls = 0
  let mode: 'ok' | 'changed' | 'empty' | 'truncated' | 'binary' | 'denied' | 'nonrepo' | 'flaky' | 'slow' =
    'ok'
  const slowGate = deferred<Response>()
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url === statusUrl) return json(200, statusBody({ status_entries: [statusEntry()] }))
    if (url === diffUrl) {
      diffCalls += 1
      if (mode === 'ok') return json(200, diffBody({ content: '+ONE', digest: '1'.repeat(64) }))
      if (mode === 'changed') return json(200, diffBody({ content: '+TWO', digest: '2'.repeat(64) }))
      if (mode === 'empty') return json(200, diffBody({ content: '', digest: '3'.repeat(64) }))
      if (mode === 'truncated') {
        return json(200, diffBody({ truncated: true, truncation_reason: 'max_bytes', digest: null }))
      }
      if (mode === 'binary') {
        return json(
          200,
          diffBody({ content_kind: 'binary', content: null, digest: null, binary: true }),
        )
      }
      if (mode === 'denied') return json(200, errorBody('git_diff', 'git_config_forbidden'))
      if (mode === 'nonrepo') return json(200, errorBody('git_diff', 'not_a_git_repository'))
      if (mode === 'flaky') throw new TypeError('network failed')
      return slowGate.promise
    }
    throw new Error('unexpected request ' + url)
  })
  vi.stubGlobal('fetch', fetchMock)
  const onReferenceObserved = vi.fn()
  render(<SessionDiff {...defaultProps} onReferenceObserved={onReferenceObserved} />)
  const observations = () => onReferenceObserved.mock.calls.map(([item]) => item)

  await screen.findByText('+ONE')
  expect(observations()).toEqual([
    {
      sessionId: 'clw_ses_a',
      kind: 'diff',
      path: '',
      diffScope: 'unstaged',
      status: 'usable',
      digest: '1'.repeat(64),
    },
  ])

  const refresh = async (next: typeof mode) => {
    mode = next
    await user.click(screen.getByRole('button', { name: '刷新 Git 差异' }))
    await waitFor(() => expect(diffCalls).toBeGreaterThan(0))
  }

  await refresh('changed')
  expect(await screen.findByText('+TWO')).toBeTruthy()
  expect(observations().at(-1)).toMatchObject({ status: 'usable', digest: '2'.repeat(64) })

  await refresh('empty')
  expect(await screen.findByText('当前范围没有可显示的差异。')).toBeTruthy()
  expect(observations().at(-1)).toMatchObject({ status: 'unusable', reason: 'empty_diff' })

  await refresh('truncated')
  await waitFor(() =>
    expect(observations().at(-1)).toMatchObject({ status: 'unusable', reason: 'truncated' }),
  )

  await refresh('binary')
  expect(await screen.findByText('该差异属于二进制文件，无法以文本显示。')).toBeTruthy()
  expect(observations().at(-1)).toMatchObject({ status: 'unusable', reason: 'binary' })

  await refresh('denied')
  expect(await screen.findByText('仓库配置包含受限制的选项，已拒绝读取 Git 差异。')).toBeTruthy()
  expect(observations().at(-1)).toMatchObject({
    status: 'unusable',
    reason: 'git_config_forbidden',
  })

  await refresh('nonrepo')
  expect(await screen.findByText('当前会话工作区不是 Git 仓库，无法查看差异。')).toBeTruthy()
  expect(observations().at(-1)).toMatchObject({
    status: 'unusable',
    reason: 'not_a_git_repository',
  })

  const beforeTransient = observations().length
  await refresh('flaky')
  expect(await screen.findByText('无法连接服务器，请检查网络后重试。')).toBeTruthy()
  expect(observations()).toHaveLength(beforeTransient)

  await refresh('slow')
  await user.click(await screen.findByRole('button', { name: '取消加载差异' }))
  expect(await screen.findByText('已取消读取差异，未显示差异内容。')).toBeTruthy()
  await act(async () => {
    slowGate.resolve(json(200, diffBody({ content: '+LATE', digest: '4'.repeat(64) })))
  })
  expect(observations()).toHaveLength(beforeTransient)
  expect(screen.queryByText('+LATE')).toBeNull()
  expect(screen.queryByRole('button', { name: /草稿引用/ })).toBeNull()
})
