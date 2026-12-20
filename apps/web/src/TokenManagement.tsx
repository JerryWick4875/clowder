import { useEffect, useRef, useState, type FormEvent } from 'react'
import {
  AlertDialog,
  Badge,
  Button,
  Checkbox,
  Empty,
  Input,
  Radio,
  RadioGroup,
} from '@clowder/ui'
import styles from './TokenManagement.module.css'

interface Capability {
  name: string
  implemented: boolean
}

interface ExternalToken {
  id: string
  name: string
  scopes: string[]
  created_at: number
  expires_at: number
  revoked_at: number | null
}

interface CreatedToken {
  token: ExternalToken
  secret: string
}

type ScopeMode = 'explicit' | 'all'

export interface TokenManagementProps {
  csrfToken: string
  onSessionExpired: () => void
}

const CAPABILITY_LABELS: Record<string, string> = {
  read_targets: '查询目标与会话',
  write_sessions: '发起与继续会话',
  control_interactions: '回复提问与审批',
  control_stop: '停止运行中的任务',
  manage_tokens: '管理外部 token',
}

const CAPABILITY_LOAD_FAULT = '服务暂时不可用，无法加载权限目录，请稍后重试。'
const CAPABILITY_NETWORK_FAULT = '无法连接服务器，加载权限目录失败，请检查网络后重试。'
const CAPABILITY_FORBIDDEN = '当前账号没有管理 token 的权限，无法加载权限目录。'
const TOKEN_LOAD_FAULT = '服务暂时不可用，无法加载 token 列表，请稍后重试。'
const TOKEN_NETWORK_FAULT = '无法连接服务器，加载 token 列表失败，请检查网络后重试。'
const TOKEN_FORBIDDEN = '当前账号没有管理 token 的权限，无法加载 token 列表。'
const CSRF_FAULT = '请求校验失败，请刷新页面后重试。'
const CREATE_FORBIDDEN = '权限不足：所选权限超出当前账号的有效能力。'
const CREATE_LIMIT = '有效 token 已达上限，请先撤销不再使用的 token。'
const CREATE_INVALID_NAME =
  '名称无效：需为 1–64 个字符，首尾不能有空白，且不能包含控制字符。'
const CREATE_INVALID_SCOPE = '权限选择无效：请至少选择一项已开放的能力。'
const CREATE_INVALID_REQUEST = '创建 token 的请求无效，请检查输入。'
const CREATE_FAULT = '服务暂时不可用，创建 token 失败，请稍后重试。'
const CREATE_RESPONSE_UNREADABLE =
  'token 已在服务端创建成功，但响应无法解析，完整密钥已不可恢复；请刷新列表并撤销该 token 后重新创建。'
const CREATE_NETWORK_FAULT = '无法连接服务器，创建 token 失败，请检查网络后重试。'
const REVOKE_FORBIDDEN = '权限不足，无法撤销 token。'
const REVOKE_NOT_FOUND = 'token 不存在或不属于当前账号，已刷新列表。'
const REVOKE_ALREADY_REVOKED = '该 token 已撤销，已刷新列表。'
const REVOKE_FAULT = '服务暂时不可用，撤销 token 失败，请稍后重试。'
const REVOKE_NETWORK_FAULT = '无法连接服务器，撤销 token 失败，请检查网络后重试。'

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function capabilityLabel(name: string): string {
  const label = CAPABILITY_LABELS[name]
  return label ? `${label}（${name}）` : name
}

function parseCapabilities(value: unknown): Capability[] | null {
  if (!isRecord(value) || !Array.isArray(value.capabilities)) return null
  const capabilities: Capability[] = []
  for (const entry of value.capabilities) {
    if (!isRecord(entry)) return null
    if (typeof entry.name !== 'string' || typeof entry.implemented !== 'boolean') return null
    capabilities.push({ name: entry.name, implemented: entry.implemented })
  }
  return capabilities
}

function parseToken(value: unknown): ExternalToken | null {
  if (!isRecord(value)) return null
  if (typeof value.id !== 'string' || typeof value.name !== 'string') return null
  if (
    !Array.isArray(value.scopes) ||
    !value.scopes.every((scope): scope is string => typeof scope === 'string')
  ) {
    return null
  }
  if (typeof value.created_at !== 'number' || typeof value.expires_at !== 'number') return null
  if (value.revoked_at !== null && typeof value.revoked_at !== 'number') return null
  return {
    id: value.id,
    name: value.name,
    scopes: value.scopes,
    created_at: value.created_at,
    expires_at: value.expires_at,
    revoked_at: value.revoked_at,
  }
}

function parseTokens(value: unknown): ExternalToken[] | null {
  if (!isRecord(value) || !Array.isArray(value.tokens)) return null
  const tokens: ExternalToken[] = []
  for (const entry of value.tokens) {
    const token = parseToken(entry)
    if (!token) return null
    tokens.push(token)
  }
  return tokens
}

function parseCreatedToken(value: unknown): CreatedToken | null {
  if (!isRecord(value) || typeof value.secret !== 'string' || value.secret.length === 0) return null
  const token = parseToken(value.token)
  if (!token) return null
  return { token, secret: value.secret }
}

async function readErrorCode(response: Response): Promise<string | null> {
  try {
    const data: unknown = await response.json()
    return isRecord(data) && typeof data.error === 'string' ? data.error : null
  } catch {
    return null
  }
}

function formatTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '未知'
  return new Date(seconds * 1000).toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  })
}

type TokenStatus = 'active' | 'expired' | 'revoked'

function tokenStatus(token: ExternalToken, nowSeconds: number): TokenStatus {
  if (token.revoked_at !== null) return 'revoked'
  if (token.expires_at <= nowSeconds) return 'expired'
  return 'active'
}

const STATUS_LABEL: Record<TokenStatus, string> = {
  active: '有效',
  expired: '已过期',
  revoked: '已撤销',
}

const STATUS_TONE: Record<TokenStatus, 'success' | 'warning' | 'danger'> = {
  active: 'success',
  expired: 'warning',
  revoked: 'danger',
}

export function TokenManagement({ csrfToken, onSessionExpired }: TokenManagementProps) {
  const [capabilities, setCapabilities] = useState<Capability[] | null>(null)
  const [capabilitiesError, setCapabilitiesError] = useState('')
  const [capabilitiesReload, setCapabilitiesReload] = useState(0)
  const [tokens, setTokens] = useState<ExternalToken[] | null>(null)
  const [tokensError, setTokensError] = useState('')
  const [tokensReload, setTokensReload] = useState(0)
  const [name, setName] = useState('')
  const [scopeMode, setScopeMode] = useState<ScopeMode>('explicit')
  const [selectedScopes, setSelectedScopes] = useState<string[]>([])
  const [creating, setCreating] = useState(false)
  const [nameError, setNameError] = useState('')
  const [createError, setCreateError] = useState('')
  const [created, setCreated] = useState<CreatedToken | null>(null)
  const [copyState, setCopyState] = useState<'idle' | 'copied' | 'failed'>('idle')
  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1000))
  const [revokingId, setRevokingId] = useState<string | null>(null)
  const [revokeError, setRevokeError] = useState('')
  const [revokeNotice, setRevokeNotice] = useState('')
  const mounted = useRef(true)

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])

  useEffect(() => {
    function refreshNow() {
      setNowSeconds(Math.floor(Date.now() / 1000))
    }
    function onVisibilityChange() {
      if (document.visibilityState === 'visible') refreshNow()
    }
    const timer = window.setInterval(refreshNow, 30000)
    document.addEventListener('visibilitychange', onVisibilityChange)
    window.addEventListener('focus', refreshNow)
    return () => {
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisibilityChange)
      window.removeEventListener('focus', refreshNow)
    }
  }, [])

  useEffect(() => {
    let cancelled = false
    setCapabilities(null)
    setCapabilitiesError('')
    async function loadCapabilities() {
      try {
        const response = await fetch('/api/capabilities', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (response.status === 403) {
          setCapabilitiesError(CAPABILITY_FORBIDDEN)
          return
        }
        if (!response.ok) {
          setCapabilitiesError(CAPABILITY_LOAD_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (cancelled) return
        const parsed = parseCapabilities(data)
        if (!parsed) {
          setCapabilitiesError(CAPABILITY_LOAD_FAULT)
          return
        }
        setCapabilities(parsed)
      } catch {
        if (cancelled) return
        setCapabilitiesError(CAPABILITY_NETWORK_FAULT)
      }
    }
    void loadCapabilities()
    return () => {
      cancelled = true
    }
  }, [capabilitiesReload, onSessionExpired])

  useEffect(() => {
    let cancelled = false
    setTokens(null)
    setTokensError('')
    async function loadTokens() {
      try {
        const response = await fetch('/api/tokens', { credentials: 'same-origin' })
        if (cancelled) return
        if (response.status === 401) {
          onSessionExpired()
          return
        }
        if (response.status === 403) {
          setTokensError(TOKEN_FORBIDDEN)
          return
        }
        if (!response.ok) {
          setTokensError(TOKEN_LOAD_FAULT)
          return
        }
        const data: unknown = await response.json()
        if (cancelled) return
        const parsed = parseTokens(data)
        if (!parsed) {
          setTokensError(TOKEN_LOAD_FAULT)
          return
        }
        setTokens(parsed)
      } catch {
        if (cancelled) return
        setTokensError(TOKEN_NETWORK_FAULT)
      }
    }
    void loadTokens()
    return () => {
      cancelled = true
    }
  }, [tokensReload, onSessionExpired])

  function toggleScope(scope: string, checked: boolean) {
    setSelectedScopes((current) =>
      checked
        ? current.includes(scope)
          ? current
          : [...current, scope]
        : current.filter((item) => item !== scope),
    )
  }

  async function createToken(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (creating) return
    setCreating(true)
    setNameError('')
    setCreateError('')
    setRevokeError('')
    setRevokeNotice('')
    const implemented = (capabilities ?? []).filter((item) => item.implemented)
    const scopes =
      scopeMode === 'all'
        ? ('all' as const)
        : implemented
            .map((item) => item.name)
            .filter((item) => selectedScopes.includes(item))
    try {
      const response = await fetch('/api/tokens', {
        method: 'POST',
        credentials: 'same-origin',
        headers: {
          'Content-Type': 'application/json',
          'X-CSRF-Token': csrfToken,
        },
        body: JSON.stringify({ name, scopes }),
      })
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.status === 201) {
        let data: unknown = null
        try {
          data = await response.json()
        } catch {
          data = null
        }
        if (!mounted.current) return
        const parsed = parseCreatedToken(data)
        if (!parsed) {
          setCreateError(CREATE_RESPONSE_UNREADABLE)
          setCopyState('idle')
          setName('')
          setSelectedScopes([])
          setScopeMode('explicit')
          setTokensReload((value) => value + 1)
          return
        }
        setCreated(parsed)
        setCopyState('idle')
        setTokens((current) =>
          current === null
            ? current
            : [parsed.token, ...current.filter((item) => item.id !== parsed.token.id)],
        )
        setName('')
        setSelectedScopes([])
        setScopeMode('explicit')
        return
      }
      const code = await readErrorCode(response)
      if (!mounted.current) return
      if (response.status === 403) {
        if (code === 'invalid_csrf' || code === 'cross_origin') {
          setCreateError(CSRF_FAULT)
        } else if (code === 'forbidden') {
          setCreateError(CREATE_FORBIDDEN)
        } else {
          setCreateError('权限不足，无法创建 token。')
        }
        return
      }
      if (response.status === 409) {
        setCreateError(code === 'token_limit_reached' ? CREATE_LIMIT : '操作冲突，请刷新后重试。')
        return
      }
      if (response.status === 422) {
        if (code === 'invalid_name') {
          setNameError(CREATE_INVALID_NAME)
        } else if (code === 'invalid_scope') {
          setCreateError(CREATE_INVALID_SCOPE)
        } else {
          setCreateError(CREATE_INVALID_REQUEST)
        }
        return
      }
      if (response.status === 400) {
        setCreateError(CREATE_INVALID_REQUEST)
        return
      }
      if (response.status === 429) {
        setCreateError('操作过于频繁，请稍后重试。')
        return
      }
      setCreateError(CREATE_FAULT)
    } catch {
      if (!mounted.current) return
      setCreateError(CREATE_NETWORK_FAULT)
    } finally {
      if (mounted.current) setCreating(false)
    }
  }

  async function revokeToken(id: string) {
    if (revokingId !== null) return
    setRevokingId(id)
    setRevokeError('')
    setRevokeNotice('')
    try {
      const response = await fetch(`/api/tokens/${encodeURIComponent(id)}/revoke`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-CSRF-Token': csrfToken },
      })
      if (!mounted.current) return
      if (response.status === 401) {
        onSessionExpired()
        return
      }
      if (response.status === 204) {
        setCreated((current) => (current?.token.id === id ? null : current))
        setCopyState('idle')
        setRevokeNotice('已撤销该 token，后续使用它的请求会立即被拒绝。')
        setTokensReload((value) => value + 1)
        return
      }
      const code = await readErrorCode(response)
      if (!mounted.current) return
      if (response.status === 403) {
        if (code === 'invalid_csrf' || code === 'cross_origin') {
          setRevokeError(CSRF_FAULT)
        } else {
          setRevokeError(REVOKE_FORBIDDEN)
        }
        return
      }
      if (response.status === 404) {
        setRevokeError(REVOKE_NOT_FOUND)
        setTokensReload((value) => value + 1)
        return
      }
      if (response.status === 409) {
        setRevokeError(code === 'token_revoked' ? REVOKE_ALREADY_REVOKED : '操作冲突，已刷新列表。')
        setTokensReload((value) => value + 1)
        return
      }
      if (response.status === 429) {
        setRevokeError('操作过于频繁，请稍后重试。')
        return
      }
      setRevokeError(REVOKE_FAULT)
    } catch {
      if (!mounted.current) return
      setRevokeError(REVOKE_NETWORK_FAULT)
    } finally {
      if (mounted.current) setRevokingId(null)
    }
  }

  async function copySecret() {
    if (!created) return
    const secret = created.secret
    try {
      if (!navigator.clipboard || typeof navigator.clipboard.writeText !== 'function') {
        throw new Error('clipboard unavailable')
      }
      await navigator.clipboard.writeText(secret)
      if (mounted.current) setCopyState('copied')
    } catch {
      if (mounted.current) setCopyState('failed')
    }
  }

  const implementedCapabilities = (capabilities ?? []).filter((item) => item.implemented)
  const reservedCapabilities = (capabilities ?? []).filter((item) => !item.implemented)

  return (
    <div className={styles.root}>
      <header>
        <h1>Token 管理</h1>
        <p className={styles.intro}>
          为 CLI 或脚本创建独立的有限期外部 token，并按需授予最小能力范围。完整 token
          只在创建成功后显示一次，离开或刷新页面后无法再次查看。
        </p>
      </header>

      <section className={styles.panel} aria-label="创建 token">
        <h2>创建 token</h2>
        {capabilitiesError ? (
          <div className={styles.loadFailure}>
            <p role="alert" className={styles.error}>
              {capabilitiesError}
            </p>
            <Button onClick={() => setCapabilitiesReload((value) => value + 1)}>
              重试加载权限目录
            </Button>
          </div>
        ) : capabilities === null ? (
          <p role="status" className={styles.inlineStatus}>
            正在加载权限目录…
          </p>
        ) : (
          <form className={styles.form} onSubmit={createToken}>
            <Input
              label="名称"
              name="token-name"
              autoComplete="off"
              aria-describedby={createError && !nameError ? 'token-create-error' : undefined}
              value={name}
              onChange={(event) => setName(event.target.value)}
              disabled={creating}
              error={nameError || undefined}
            />
            <div className={styles.scopeSection}>
              <RadioGroup
                label="权限范围"
                name="token-scope-mode"
                value={scopeMode}
                onValueChange={(value) => {
                  if (value === 'all' || value === 'explicit') setScopeMode(value)
                }}
                disabled={creating}
              >
                <Radio label="指定权限" value="explicit" />
                <Radio label="全权集合" value="all" />
              </RadioGroup>
              {scopeMode === 'all' ? (
                <p className={styles.note}>
                  全权 token 会保存创建时当前账号全部有效能力的快照，不会自动获得以后新增的能力。
                </p>
              ) : (
                <fieldset className={styles.scopeFieldset} disabled={creating}>
                  <legend>选择权限</legend>
                  {implementedCapabilities.length === 0 ? (
                    <p className={styles.note}>服务端没有提供可授予的权限。</p>
                  ) : (
                    <ul className={styles.scopeList}>
                      {implementedCapabilities.map((capability) => (
                        <li key={capability.name}>
                          <Checkbox
                            label={capabilityLabel(capability.name)}
                            checked={selectedScopes.includes(capability.name)}
                            onCheckedChange={(checked) => toggleScope(capability.name, checked)}
                            disabled={creating}
                          />
                        </li>
                      ))}
                    </ul>
                  )}
                </fieldset>
              )}
              <p className={styles.note}>
                仅列出服务端已开放的能力；所选权限不得超过当前账号的有效能力，超出时服务端会拒绝创建。
              </p>
              {reservedCapabilities.length > 0 && (
                <div className={styles.reserved}>
                  <span>预留名称（尚未开放，不可授予）：</span>
                  <ul className={styles.reservedList}>
                    {reservedCapabilities.map((capability) => (
                      <li key={capability.name}>
                        <code>{capability.name}</code>
                        <Badge tone="neutral">预留</Badge>
                      </li>
                    ))}
                  </ul>
                </div>
              )}
            </div>
            {createError && (
              <p id="token-create-error" role="alert" className={styles.error}>
                {createError}
              </p>
            )}
            <div>
              <Button type="submit" variant="primary" busy={creating}>
                创建 token
              </Button>
            </div>
          </form>
        )}
      </section>

      {created && (
        <section className={styles.secretPanel} aria-label="新 token 完整密钥">
          <strong>完整 token（仅显示一次）</strong>
          <p role="status" className={styles.note}>
            {copyState === 'copied'
              ? '已复制完整密钥。'
              : 'token 已创建，请立即保存完整密钥；它只显示一次。'}
          </p>
          {copyState === 'failed' && (
            <p role="alert" className={styles.error}>
              无法自动复制，请手动选择密钥文本复制。
            </p>
          )}
          <code>{created.secret}</code>
          <span className={styles.note}>
            请立即复制并妥善保存。刷新、离开页面或重新进入列表后都不会再次显示此内容，服务端只保存摘要。
          </span>
          <div className={styles.secretActions}>
            <Button
              onClick={() => {
                void copySecret()
              }}
            >
              复制
            </Button>
            <Button
              onClick={() => {
                setCreated(null)
                setCopyState('idle')
              }}
            >
              我已保存
            </Button>
          </div>
        </section>
      )}

      <section className={styles.panel} aria-label="外部 token 列表">
        <h2>已有 token</h2>
        {revokeNotice && (
          <p role="status" className={styles.inlineStatus}>
            {revokeNotice}
          </p>
        )}
        {revokeError && (
          <p role="alert" className={styles.error}>
            {revokeError}
          </p>
        )}
        {revokingId !== null && (
          <p id="token-revoke-busy-hint" className={styles.inlineStatus}>
            正在撤销 token，完成前暂不能撤销其他 token。
          </p>
        )}
        {tokensError ? (
          <div className={styles.loadFailure}>
            <p role="alert" className={styles.error}>
              {tokensError}
            </p>
            <Button onClick={() => setTokensReload((value) => value + 1)}>
              重试加载 token 列表
            </Button>
          </div>
        ) : tokens === null ? (
          <p role="status" className={styles.inlineStatus}>
            正在加载 token 列表…
          </p>
        ) : tokens.length === 0 ? (
          <Empty title="暂无 token">
            <span>在上方填写名称并选择权限后创建第一个出站 token。</span>
          </Empty>
        ) : (
          <ul className={styles.tokenList} aria-label="外部 token">
            {tokens.map((token) => {
              const status = tokenStatus(token, nowSeconds)
              return (
                <li
                  key={token.id}
                  className={styles.tokenItem}
                  data-status={status}
                  aria-busy={revokingId === token.id}
                >
                  <div className={styles.tokenHeader}>
                    <div className={styles.tokenMeta}>
                      <span className={styles.tokenName}>{token.name}</span>
                      <code>{token.id}</code>
                    </div>
                    <Badge tone={STATUS_TONE[status]}>{STATUS_LABEL[status]}</Badge>
                  </div>
                  <div
                    className={styles.scopes}
                    role="group"
                    aria-label="创建时权限快照"
                  >
                    {token.scopes.length === 0 ? (
                      <span className={styles.note}>无权限</span>
                    ) : (
                      token.scopes.map((scope) => <code key={scope}>{scope}</code>)
                    )}
                  </div>
                  <div className={styles.tokenFooter}>
                    <p className={styles.times}>
                      <span>创建于 {formatTime(token.created_at)}</span>
                      <span>过期于 {formatTime(token.expires_at)}</span>
                    </p>
                    <div className={styles.rowActions}>
                      {revokingId === token.id && (
                        <span role="status" className={styles.inlineStatus}>
                          正在撤销…
                        </span>
                      )}
                      {status === 'active' && revokingId !== token.id && (
                        <>
                          {revokingId === null ? (
                            <AlertDialog
                              trigger={<span>撤销</span>}
                              title={`撤销 token「${token.name}」？`}
                              description="撤销后，使用该 token 的后续请求会立即被拒绝；已接受的轮次不会因此被改写为失败。"
                              confirm="确认撤销"
                              onConfirm={() => {
                                void revokeToken(token.id)
                              }}
                            />
                          ) : (
                            <Button disabled aria-describedby="token-revoke-busy-hint">
                              撤销
                            </Button>
                          )}
                        </>
                      )}
                    </div>
                  </div>
                </li>
              )
            })}
          </ul>
        )}
      </section>
    </div>
  )
}
