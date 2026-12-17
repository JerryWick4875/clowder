import { spawn } from 'node:child_process'
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises'
import { appendFileSync } from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

export const TEST_MODEL = {
  providerID: 'litellm',
  id: 'glm--glm-5.4',
  acpValue: 'litellm/glm--glm-5.4',
}

export function opencodeBin() {
  return process.env.OPENCODE_BIN || 'opencode'
}

// Create a unique directory owned by this probe run. The caller-provided
// path is only a parent; nothing in it is ever deleted or overwritten.
export async function createRunRoot(parentArg, { prefix = 'run-' } = {}) {
  if (typeof parentArg !== 'string' || !parentArg) throw new Error('a parent directory argument is required')
  const parent = path.resolve(parentArg)
  if (parent === path.parse(parent).root) throw new Error(`refusing filesystem root as probe parent: ${parent}`)
  await mkdir(parent, { recursive: true })
  const base = await mkdtemp(path.join(parent, prefix))
  await writeFile(
    path.join(base, '.probe-owned'),
    JSON.stringify({ created: new Date().toISOString(), pid: process.pid, parent }) + '\n',
  )
  return base
}

export function writeProcessLog(root, line) {
  if (!root) return
  try {
    appendFileSync(path.join(root, 'processes.log'), `${new Date().toISOString()} ${line}\n`)
  } catch {}
}

export function trackChild(root, child, kind) {
  if (root && child.pid) writeProcessLog(root, `start pid=${child.pid} kind=${kind}`)
  child.once('exit', (code, signal) => {
    if (root && child.pid) writeProcessLog(root, `exit pid=${child.pid} kind=${kind} code=${code} signal=${signal}`)
  })
}

export function createEnv(root, extra = {}) {
  const xdg = {
    XDG_CONFIG_HOME: path.join(root, 'config'),
    XDG_DATA_HOME: path.join(root, 'data'),
    XDG_CACHE_HOME: path.join(root, 'cache'),
    XDG_STATE_HOME: path.join(root, 'state'),
  }
  const env = {
    ...process.env,
    ...xdg,
    OPENCODE_DISABLE_AUTOUPDATE: '1',
    OPENCODE_FLAGS: 'litellm',
    OPENCODE_CONFIG_PROJECT_DISABLE: '1',
    ...extra,
  }
  // Never inherit pointers to a real user's config/database/service.
  for (const key of [
    'OPENCODE_CONFIG',
    'OPENCODE_CONFIG_CONTENT',
    'OPENCODE_CLI_CONFIG_CONTENT',
    'OPENCODE_CONFIG_DIR',
    'OPENCODE_DB',
    'OPENCODE_MODELS_PATH',
    'OPENCODE_MODELS_URL',
    'OPENCODE_PASSWORD',
  ]) {
    delete env[key]
  }
  return env
}

export function secretReplacements() {
  const pairs = []
  for (const [key, value] of Object.entries(process.env)) {
    if (!value || value.length < 4) continue
    if (/(KEY|TOKEN|SECRET|PASSWORD|BASE_URL|PROXY_URL)/i.test(key)) {
      pairs.push([value, `<redacted:${key}>`])
    }
  }
  return pairs
}

export function probeReplacements({ work, base, extra = [] } = {}) {
  const list = []
  if (work) list.push([work, '<workdir>'])
  if (base) list.push([base, '<base>'])
  if (process.cwd()) list.push([process.cwd(), '<repo>'])
  if (process.env.HOME) list.push([process.env.HOME, '<home>'])
  list.push(...extra)
  return [
    ...secretReplacements(),
    ...list.filter(([from]) => typeof from === 'string' && from.length > 1),
  ]
}

export function redactText(value, replacements) {
  if (typeof value !== 'string') return value
  let out = value
  for (const [from, to] of replacements.filter(([f]) => f).sort((a, b) => b[0].length - a[0].length)) {
    out = out.split(from).join(to)
  }
  return out
}

export function redact(value, replacements) {
  const pairs = replacements.filter(([from]) => from).sort((a, b) => b[0].length - a[0].length)
  if (typeof value === 'string') {
    let out = value
    for (const [from, to] of pairs) out = out.split(from).join(to)
    return out
  }
  if (Array.isArray(value)) return value.map((v) => redact(v, replacements))
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [redact(k, replacements), redact(v, replacements)]))
  }
  return value
}

export function childExitState(child) {
  if (child.exitCode !== null || child.signalCode !== null) {
    return { code: child.exitCode, signal: child.signalCode }
  }
  return null
}

export function waitForExit(child, timeoutMs = 5000) {
  const already = childExitState(child)
  if (already) return Promise.resolve(already)
  return new Promise((resolve) => {
    let settled = false
    const finish = (value) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      child.removeListener('exit', onExit)
      resolve(value)
    }
    const onExit = (code, signal) => finish({ code, signal })
    const timer = setTimeout(() => finish(null), timeoutMs)
    child.once('exit', onExit)
    const after = childExitState(child)
    if (after) finish(after)
  })
}

export async function stopChild(child, { signal = 'SIGTERM', timeoutMs = 5000, killTimeoutMs = 2000, root } = {}) {
  if (!child.pid) {
    writeProcessLog(root, 'stop pid=none spawn-failed')
    return { code: child.exitCode, signal: child.signalCode, spawnFailed: true }
  }
  const existing = childExitState(child)
  if (existing) {
    writeProcessLog(root, `stop pid=${child.pid} already-exited code=${existing.code} signal=${existing.signal}`)
    return existing
  }
  writeProcessLog(root, `signal pid=${child.pid} signal=${signal}`)
  try {
    child.kill(signal)
  } catch {}
  let result = await waitForExit(child, timeoutMs)
  if (!result) {
    writeProcessLog(root, `signal pid=${child.pid} signal=SIGKILL reason=timeout`)
    try {
      child.kill('SIGKILL')
    } catch {}
    result = await waitForExit(child, killTimeoutMs)
  }
  writeProcessLog(root, `stopped pid=${child.pid} result=${JSON.stringify(result)}`)
  return result ?? { code: null, signal: 'SIGKILL-timeout' }
}

export async function startServer(root, env, opts = {}) {
  const password = crypto.randomBytes(24).toString('base64url')
  const childEnv = { ...env, OPENCODE_PASSWORD: password }
  const logDir = path.join(root, 'logs')
  await mkdir(logDir, { recursive: true })
  const child = spawn(opencodeBin(), ['serve', '--hostname', '127.0.0.1', '--port', '0'], {
    cwd: opts.cwd ?? root,
    env: childEnv,
    stdio: ['pipe', 'pipe', 'pipe'],
  })
  trackChild(root, child, 'serve')
  if (opts.cleanup) opts.cleanup.add(() => stopChild(child, { signal: 'SIGTERM', root }))
  let stdout = ''
  let stderr = ''
  let spawnError = null
  child.on('error', (e) => { spawnError = e })
  child.stdout?.on('data', (d) => { stdout += d.toString() })
  child.stderr?.on('data', (d) => { stderr += d.toString() })
  const redactions = () => [[password, '<redacted-password>'], ...secretReplacements()]
  const deadline = Date.now() + 30000
  while (Date.now() < deadline) {
    if (spawnError) throw new Error(`server spawn failed: ${spawnError.message}`)
    const m = stdout.match(/server listening on (http:\/\/127\.0\.0\.1:\d+)/)
    if (m) {
      const url = m[1]
      const auth = 'Basic ' + Buffer.from('opencode:' + password).toString('base64')
      return {
        url,
        auth,
        child,
        pid: child.pid,
        password,
        logs: () => ({ stdout, stderr }),
        redactions: () => [[password, '<redacted-password>'], [auth, '<redacted-auth>'], ...secretReplacements()],
        stop(signal = 'SIGTERM') {
          return stopChild(child, { signal, root })
        },
      }
    }
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new Error(
        `server exited early code=${child.exitCode} signal=${child.signalCode} stderr=${redactText(stderr.slice(-2000), redactions())}`,
      )
    }
    await sleep(100)
  }
  await stopChild(child, { signal: 'SIGKILL', root })
  throw new Error(
    `server did not start: stdout=${redactText(stdout.slice(-1000), redactions())} stderr=${redactText(stderr.slice(-2000), redactions())}`,
  )
}

export function api(server) {
  async function request(method, pathname, { body, headers = {}, raw = false } = {}) {
    const res = await fetch(server.url + pathname, {
      method,
      headers: {
        Authorization: server.auth,
        ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
        ...headers,
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    })
    if (raw) return res
    const text = await res.text()
    let data
    try { data = text ? JSON.parse(text) : undefined } catch { data = text }
    if (!res.ok) {
      const err = new Error(`${method} ${pathname} -> HTTP ${res.status}: ${typeof data === 'string' ? data.slice(0, 500) : JSON.stringify(data).slice(0, 500)}`)
      err.status = res.status
      err.data = data
      throw err
    }
    return data
  }
  return { request }
}

function withTimeout(promise, timeoutMs, message) {
  return new Promise((resolve, reject) => {
    let settled = false
    const timer = setTimeout(() => {
      if (settled) return
      settled = true
      reject(new Error(message))
    }, timeoutMs)
    promise.then(
      (value) => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        resolve(value)
      },
      (error) => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        reject(error)
      },
    )
  })
}

export async function openEvents(server, { types, connectTimeoutMs = 5000 } = {}) {
  const controller = new AbortController()
  const q = types?.length ? `?types=${types.map(encodeURIComponent).join(',')}` : ''
  const res = await fetch(server.url + '/api/event' + q, {
    headers: { Authorization: server.auth },
    signal: controller.signal,
  })
  if (!res.ok) throw new Error(`event stream HTTP ${res.status}`)
  const events = []
  let connectedResolved = false
  let connectedResolve
  let connectedReject
  const connected = new Promise((resolve, reject) => {
    connectedResolve = resolve
    connectedReject = reject
  })
  let closed = false
  let streamError = null
  const reader = res.body.getReader()
  const decoder = new TextDecoder()
  let buf = ''
  const pump = (async () => {
    try {
      while (true) {
        const { value, done } = await reader.read()
        if (done) break
        buf += decoder.decode(value, { stream: true })
        let idx
        while ((idx = buf.indexOf('\n\n')) !== -1) {
          const frame = buf.slice(0, idx)
          buf = buf.slice(idx + 2)
          for (const line of frame.split('\n')) {
            if (line.startsWith('data: ')) {
              const ev = JSON.parse(line.slice(6))
              events.push({ at: Date.now(), ev })
              if (ev.type === 'server.connected' && !connectedResolved) {
                connectedResolved = true
                connectedResolve(ev)
              }
            }
          }
        }
      }
    } catch (e) {
      if (!controller.signal.aborted) streamError = e
    } finally {
      closed = true
      if (!connectedResolved) {
        connectedReject(streamError ?? new Error('event stream closed before server.connected'))
      }
    }
  })()
  pump.catch((e) => {
    if (!streamError && !controller.signal.aborted) streamError = e
    closed = true
    if (!connectedResolved) connectedReject(e)
  })
  await withTimeout(connected, connectTimeoutMs, 'no server.connected')
  return {
    events,
    error: () => streamError,
    async waitFor(pred, timeoutMs = 180000, label = 'event') {
      const start = Date.now()
      while (Date.now() - start < timeoutMs) {
        if (streamError) throw streamError
        const hit = events.find((e) => pred(e.ev))
        if (hit) return hit
        if (closed) throw streamError ?? new Error(`stream closed waiting for ${label}`)
        await sleep(50)
      }
      throw new Error(`timeout waiting for ${label}; events=${events.map((e) => e.ev.type).join(',')}`)
    },
    async close() {
      if (!controller.signal.aborted) controller.abort()
      try { await reader.cancel() } catch {}
      await pump.catch(() => {})
    },
  }
}

export async function waitExecutionDone(server, stream, sessionID, { afterIndex = 0, timeoutMs = 180000 } = {}) {
  const terminal = new Set(['session.execution.succeeded', 'session.execution.failed', 'session.execution.interrupted'])
  const start = Date.now()
  while (Date.now() - start < timeoutMs) {
    if (stream.error?.()) throw stream.error()
    for (let i = afterIndex; i < stream.events.length; i++) {
      const ev = stream.events[i].ev
      if (ev.type === 'server.connected') continue
      if (terminal.has(ev.type) && ev.data?.sessionID === sessionID) return { event: ev, index: i }
    }
    await sleep(100)
  }
  throw new Error('timeout waiting for execution terminal; tail=' + stream.events.slice(-15).map((e) => e.ev.type).join(','))
}

export async function dumpJson(file, data) {
  await writeFile(file, JSON.stringify(data, null, 2) + '\n')
}

export async function writeResult(file, data, replacements = []) {
  try {
    await dumpJson(file, data)
    return { ok: true }
  } catch (e) {
    return { ok: false, message: redact(e?.message ?? String(e), replacements) }
  }
}

export async function listMessages(server, sessionID) {
  const r = await api(server).request('GET', `/api/session/${sessionID}/message?order=asc&limit=200`)
  return r.data
}

export function summarizeEvent(ev) {
  const d = ev.data ?? {}
  switch (ev.type) {
    case 'server.connected': return { type: ev.type, stream: d.stream }
    case 'session.text.delta':
    case 'session.tool.input.delta':
      return { type: ev.type, sessionID: d.sessionID, assistantMessageID: d.assistantMessageID, ordinal: d.ordinal, id: d.id, deltaLen: d.delta?.length, delta: d.delta }
    case 'session.reasoning.delta':
      // Keep event metadata only; never copy model thinking text into evidence.
      return { type: ev.type, sessionID: d.sessionID, assistantMessageID: d.assistantMessageID, ordinal: d.ordinal, id: d.id, deltaLen: d.delta?.length }
    case 'session.text.ended':
      return { type: ev.type, sessionID: d.sessionID, assistantMessageID: d.assistantMessageID, ordinal: d.ordinal, textLen: d.text?.length, text: d.text }
    case 'session.tool.called':
      return { type: ev.type, sessionID: d.sessionID, assistantMessageID: d.assistantMessageID, id: d.id, name: d.input?.name ?? d.name, inputKeys: Object.keys(d.input ?? {}), executed: d.executed }
    case 'session.tool.success':
      return { type: ev.type, sessionID: d.sessionID, assistantMessageID: d.assistantMessageID, id: d.id, executed: d.executed, metadataKeys: Object.keys(d.metadata ?? {}) }
    case 'session.execution.started':
    case 'session.execution.succeeded':
    case 'session.execution.failed':
    case 'session.execution.interrupted':
    case 'session.step.started':
    case 'session.step.ended':
    case 'session.step.failed':
    case 'session.inbox.enqueued':
    case 'session.inbox.delivered':
    case 'session.idle':
    case 'session.status':
    case 'session.created':
    case 'session.renamed':
    case 'session.model.selected':
    case 'session.agent.selected':
    case 'session.tool.input.started':
    case 'session.tool.input.ended':
    case 'session.text.started':
    case 'session.reasoning.started':
    case 'session.reasoning.ended':
      return { type: ev.type, ...Object.fromEntries(Object.entries(d).filter(([k]) => ['sessionID','assistantMessageID','id','ordinal','name','reason','outcome','error','finish','model','agent','inboxID'].includes(k))) }
    case 'permission.asked':
      return { type: ev.type, ...d }
    case 'permission.replied':
      return { type: ev.type, ...d }
    case 'form.created':
      return { type: ev.type, form: d.form }
    case 'form.replied':
    case 'form.cancelled':
      return { type: ev.type, ...d }
    default:
      return { type: ev.type, keys: Object.keys(d).slice(0, 12) }
  }
}

export function createCleanup() {
  const tasks = []
  let running = null
  function add(fn) {
    tasks.push(fn)
    return () => {
      const idx = tasks.indexOf(fn)
      if (idx !== -1) tasks.splice(idx, 1)
    }
  }
  function run() {
    if (!running) {
      running = (async () => {
        const errors = []
        while (tasks.length) {
          const fn = tasks.pop()
          try { await fn() } catch (e) { errors.push(e) }
        }
        return errors
      })()
    }
    return running
  }
  const onSignal = (signal) => {
    if (running) return
    process.stderr.write(`[probe] received ${signal}; stopping only processes started by this run\n`)
    run().finally(() => {
      dispose()
      process.exit(signal === 'SIGINT' ? 130 : 143)
    })
  }
  const onSigint = () => onSignal('SIGINT')
  const onSigterm = () => onSignal('SIGTERM')
  process.once('SIGINT', onSigint)
  process.once('SIGTERM', onSigterm)
  function dispose() {
    process.removeListener('SIGINT', onSigint)
    process.removeListener('SIGTERM', onSigterm)
  }
  return { add, run, dispose }
}

export function resolveInside(workdir, target) {
  if (typeof target !== 'string' || target.length === 0) return null
  const base = path.resolve(workdir)
  const resolved = path.resolve(base, target)
  const rel = path.relative(base, resolved)
  if (!rel || rel.startsWith('..') || path.isAbsolute(rel)) return null
  return resolved
}

// Allow at most one "once" decision for the exact read of one synthetic file in
// one session. Everything unknown, duplicated, cross-session or out of scope
// is rejected; no persistent allow is ever produced.
export function createReadOncePolicy({ sessionId, workdir, target, allow = false, toolName = 'read' }) {
  const allowedPath = resolveInside(workdir, target)
  if (!allowedPath) throw new Error('invalid allowed policy target')
  const seenRequestIds = new Set()
  const seenToolCallIds = new Set()
  const records = []
  let approved = false
  function decide({ requestId, toolCallId, session, action, toolName: opName, targets, extraReasons = [] }) {
    const reasons = [...extraReasons]
    if (!sessionId || session !== sessionId) reasons.push('different-session')
    if (!requestId || typeof requestId !== 'string') reasons.push('unknown-request')
    if (requestId && seenRequestIds.has(requestId)) reasons.push('duplicate-request')
    if (toolCallId && seenToolCallIds.has(toolCallId)) reasons.push('duplicate-tool-call')
    if (action !== toolName) reasons.push('unexpected-action')
    if (opName !== toolName) reasons.push('unexpected-tool')
    const list = Array.isArray(targets) ? targets : []
    if (list.length !== 1) reasons.push('unexpected-target-count')
    const resolvedTargets = list.map((t) => resolveInside(workdir, t))
    if (resolvedTargets.length !== 1 || resolvedTargets.some((t) => t !== allowedPath)) reasons.push('out-of-scope-target')
    let decision = 'reject'
    if (reasons.length === 0) {
      if (!allow) reasons.push('policy-reject')
      else if (approved) reasons.push('duplicate-approval')
      else decision = 'once'
    }
    if (requestId) seenRequestIds.add(requestId)
    if (toolCallId) seenToolCallIds.add(toolCallId)
    if (decision === 'once') approved = true
    const record = {
      requestId,
      toolCallId,
      session,
      action,
      toolName: opName,
      targets: resolvedTargets,
      decision,
      reasons,
    }
    records.push(record)
    return record
  }
  return {
    records,
    decide,
    allowedPath,
    get approved() { return approved },
  }
}

export function evaluateNativeReadPermission({ request, toolName, policy }) {
  return policy.decide({
    requestId: request?.id,
    toolCallId: request?.source?.id,
    session: request?.sessionID,
    action: request?.action,
    toolName,
    targets: Array.isArray(request?.resources) ? request.resources : [],
  })
}

export function findNativeToolOrder(events, toolCallId) {
  const list = events.map((e) => e?.ev ?? e)
  const started = list.find((ev) => ev?.type === 'session.tool.input.started' && ev.data?.id === toolCallId)
  const calledIndex = list.findIndex((ev) => ev?.type === 'session.tool.called' && ev.data?.id === toolCallId)
  const askedIndex = list.findIndex((ev) => ev?.type === 'permission.asked' && ev.data?.source?.id === toolCallId)
  return {
    toolName: started?.data?.name ?? null,
    calledIndex,
    askedIndex,
    calledBeforeAsked: calledIndex !== -1 && askedIndex !== -1 && calledIndex < askedIndex,
  }
}

export function evaluateAcpReadPermission({ params, policy, workdir }) {
  const toolCall = params?.toolCall ?? {}
  const options = Array.isArray(params?.options) ? params.options : []
  const rawPath = toolCall.rawInput?.path
  const locations = Array.isArray(toolCall.locations) ? toolCall.locations.map((l) => l?.path) : []
  const extraReasons = []
  if (!rawPath) extraReasons.push('missing-raw-target')
  else if (resolveInside(workdir, rawPath) !== policy.allowedPath) extraReasons.push('out-of-scope-target')
  if (toolCall.kind !== undefined && toolCall.kind !== 'read') extraReasons.push('unexpected-kind')
  const onceOption = options.find((o) => o.optionId === 'once' && o.kind === 'allow_once')
  const rejectOption = options.find((o) => o.optionId === 'reject' && o.kind === 'reject_once')
  if (!onceOption) extraReasons.push('missing-once-option')
  const record = policy.decide({
    requestId: toolCall.toolCallId ? `acp:${toolCall.toolCallId}` : undefined,
    toolCallId: toolCall.toolCallId,
    session: params?.sessionId,
    action: toolCall.name,
    toolName: toolCall.name,
    targets: locations,
    extraReasons,
  })
  let response
  if (record.decision === 'once') response = { outcome: { outcome: 'selected', optionId: onceOption.optionId } }
  else if (rejectOption) response = { outcome: { outcome: 'selected', optionId: rejectOption.optionId } }
  else response = { outcome: { outcome: 'cancelled' } }
  record.acpResponse = response
  return { record, response }
}

export async function ensureAcpTestModel(client, sessionId, configOptions, modelValue = TEST_MODEL.acpValue) {
  const modelOpt = (configOptions ?? []).find((o) => o.id === 'model')
  if (!modelOpt) throw new Error(`session ${sessionId}: missing model config option`)
  const values = (modelOpt.options ?? []).map((o) => o.value)
  if (!values.includes(modelValue)) throw new Error(`session ${sessionId}: authorized test model not offered: ${modelValue}`)
  const defaultModel = modelOpt.currentValue
  let configs = configOptions
  let selected = false
  if (modelOpt.currentValue !== modelValue) {
    const res = await client.request('session/set_config_option', { sessionId, configId: 'model', value: modelValue })
    configs = res.configOptions
    selected = true
  }
  const currentModel = (configs ?? []).find((o) => o.id === 'model')?.currentValue
  if (currentModel !== modelValue) {
    throw new Error(`session ${sessionId}: model selection not confirmed (got ${currentModel})`)
  }
  return {
    defaultModel,
    defaultConfigOptionIds: (configOptions ?? []).map((o) => o.id),
    selected,
    currentModel,
    configOptionIds: (configs ?? []).map((o) => o.id),
    effortOption: (configs ?? []).find((o) => o.id === 'effort') ?? null,
    configOptions: configs,
  }
}
