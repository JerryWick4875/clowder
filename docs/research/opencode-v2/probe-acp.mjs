import { spawn, execFileSync } from 'node:child_process'
import readline from 'node:readline'
import { mkdir, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, sleep, writeResult, redact, createCleanup, probeReplacements,
  opencodeBin, trackChild, stopChild, TEST_MODEL, createReadOncePolicy, evaluateAcpReadPermission,
  ensureAcpTestModel, secretReplacements,
} from './lib.mjs'

class AcpClient {
  constructor({ cwd, env, cleanup, root, label }) {
    this.cwd = cwd
    this.label = label
    this.root = root
    this.id = 0
    this.pending = new Map()
    this.requests = []
    this.events = []
    this.eventHandlers = []
    this.stderr = ''
    this.stdoutRaw = []
    this.handlers = new Map()
    this.exitInfo = null
    this.spawnError = null
    this.closing = null
    this.child = spawn(opencodeBin(), ['acp'], { cwd, env, stdio: ['pipe', 'pipe', 'pipe'] })
    trackChild(root, this.child, `acp:${label}`)
    this.exited = new Promise((resolve) => {
      this.child.once('exit', (code, signal) => {
        this.exitInfo = { code, signal }
        this.failPending(new Error(`ACP ${label} exited code=${code} signal=${signal}`))
        resolve({ code, signal })
      })
    })
    this.child.on('error', (e) => {
      this.spawnError = e
      this.failPending(new Error(`ACP ${label} spawn failed: ${e.message}`))
    })
    this.child.stdin.on('error', () => {})
    this.child.stderr.on('data', (d) => { this.stderr += d.toString() })
    this.rl = readline.createInterface({ input: this.child.stdout })
    this.rl.on('line', (line) => this.onLine(line))
    if (cleanup) cleanup.add(() => this.close())
  }
  failPending(error) {
    for (const [id, p] of this.pending) {
      this.pending.delete(id)
      p.reject(error)
    }
  }
  write(obj) {
    if (this.exitInfo || this.spawnError) return false
    try {
      this.child.stdin.write(JSON.stringify(obj) + '\n')
      return true
    } catch {
      return false
    }
  }
  onLine(line) {
    if (!line.trim()) return
    let msg
    try { msg = JSON.parse(line) } catch { this.stdoutRaw.push(line); return }
    if (msg.id !== undefined && msg.method !== undefined) {
      this.requests.push({ id: msg.id, method: msg.method, params: msg.params })
      const handler = this.handlers.get(msg.method)
      if (handler) {
        Promise.resolve(handler(msg.params, msg)).then((result) => {
          this.write({ jsonrpc: '2.0', id: msg.id, result })
        }).catch((e) => {
          this.write({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: e.message } })
        })
      } else {
        this.write({ jsonrpc: '2.0', id: msg.id, error: { code: -32601, message: 'no handler for ' + msg.method } })
      }
      return
    }
    if (msg.id !== undefined) {
      const p = this.pending.get(msg.id)
      if (p) {
        this.pending.delete(msg.id)
        if (msg.error) p.reject(Object.assign(new Error(msg.error.message), { code: msg.error.code, data: msg.error.data }))
        else p.resolve(msg.result)
      }
      return
    }
    if (msg.method) {
      const entry = { at: Date.now(), method: msg.method, params: msg.params }
      this.events.push(entry)
      for (const h of this.eventHandlers) h(entry)
    }
  }
  onEvent(h) { this.eventHandlers.push(h) }
  request(method, params, timeoutMs = 120000) {
    if (this.exitInfo || this.spawnError) {
      return Promise.reject(new Error(`ACP ${this.label} not running`))
    }
    const id = ++this.id
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { this.pending.delete(id); reject(new Error(`timeout ${method}`)) }, timeoutMs)
      this.pending.set(id, {
        resolve: (v) => { clearTimeout(timer); resolve(v) },
        reject: (e) => { clearTimeout(timer); reject(e) },
      })
      if (!this.write({ jsonrpc: '2.0', id, method, params })) {
        clearTimeout(timer)
        this.pending.delete(id)
        reject(new Error(`cannot write to ACP ${this.label}`))
      }
    })
  }
  notify(method, params) { this.write({ jsonrpc: '2.0', method, params }) }
  onRequest(method, handler) { this.handlers.set(method, handler) }
  async waitEvent(pred, timeoutMs = 120000, label = 'event', { signal } = {}) {
    const start = Date.now()
    let idx = 0
    while (Date.now() - start < timeoutMs) {
      if (signal?.aborted) throw new Error(`aborted waiting ${label}`)
      if (this.spawnError) throw this.spawnError
      for (; idx < this.events.length; idx++) if (pred(this.events[idx])) return this.events[idx]
      if (this.exitInfo) throw new Error(`ACP ${this.label} exited waiting ${label}`)
      await sleep(50)
    }
    throw new Error(`timeout waiting ${label}; tail=${this.events.slice(-10).map((e) => e.method + ':' + (e.params?.update?.sessionUpdate ?? '')).join(',')}`)
  }
  async close(signal = 'SIGTERM') {
    if (!this.closing) {
      this.closing = (async () => {
        const result = await stopChild(this.child, { signal, timeoutMs: 5000, killTimeoutMs: 2000, root: this.root })
        this.failPending(new Error(`ACP ${this.label} closed`))
        try { this.rl?.close() } catch {}
        return result
      })()
    }
    return this.closing
  }
}

export async function runAcpCancel(client, { sessionId, sleepMs = 300, waitTimeoutMs = 90000 } = {}) {
  const promptPromise = client.request('session/prompt', { sessionId, prompt: [{ type: 'text', text: 'You must use the shell tool to run the command: sleep 25\nWait for the command to finish, then reply exactly: SLEEP_DONE' }] })
  const controller = new AbortController()
  const promptSettled = promptPromise.then(
    (response) => ({ ok: true, response }),
    (error) => {
      controller.abort()
      return { ok: false, error }
    },
  )
  const eventWait = client.waitEvent(
    (e) => e.method === 'session/update' && e.params.sessionId === sessionId && e.params.update.sessionUpdate === 'tool_call_update' && e.params.update.status === 'in_progress' && e.params.update.rawInput?.command?.includes('sleep'),
    waitTimeoutMs,
    'shell tool_call_update command',
    { signal: controller.signal },
  ).then(
    (event) => ({ ok: true, event }),
    (error) => ({ ok: false, error }),
  )
  const first = await Promise.race([
    promptSettled.then((r) => ({ kind: 'prompt', ...r })),
    eventWait.then((r) => ({ kind: 'event', ...r })),
  ])
  if (first.kind === 'prompt') {
    await eventWait
    if (!first.ok) throw first.error
    throw new Error('session/prompt settled before shell tool started; refusing to send cancel')
  }
  if (!first.ok) throw first.error
  await sleep(sleepMs)
  client.notify('session/cancel', { sessionId })
  const result = await promptSettled
  if (!result.ok) throw result.error
  return result.response
}

function clientCaps(elicitation = true) {
  return {
    fs: { readTextFile: false, writeTextFile: false },
    terminal: false,
    ...(elicitation ? { elicitation: { form: {} } } : {}),
    session: { compaction: {} },
    _meta: { 'opencode/child-session-updates': true },
  }
}
function summarizeEvent(e) {
  if (e.method === 'session/update') {
    const u = e.params.update
    const base = { method: e.method, sessionId: e.params.sessionId, sessionUpdate: u.sessionUpdate }
    if (u.sessionUpdate === 'agent_thought_chunk') {
      // Drop model thinking text; keep event type and message-ID correlation only.
      return { ...base, messageId: u.messageId }
    }
    if (u.sessionUpdate === 'agent_message_chunk' || u.sessionUpdate === 'user_message_chunk') {
      return { ...base, content: u.content?.type === 'text' ? u.content.text : u.content?.type, messageId: u.messageId }
    }
    if (u.sessionUpdate === 'tool_call' || u.sessionUpdate === 'tool_call_update') {
      return { ...base, toolCallId: u.toolCallId, name: u.name, status: u.status, kind: u.kind, title: u.title, rawInputKeys: u.rawInput ? Object.keys(u.rawInput) : undefined, contentTypes: u.content?.map((c) => c.type) }
    }
    if (u.sessionUpdate === 'usage_update') return { ...base, used: u.used, size: u.size, cost: u.cost }
    if (u.sessionUpdate === 'available_commands_update' || u.sessionUpdate === 'config_option_update') return { ...base, keys: Object.keys(u) }
    if (u.sessionUpdate === 'session_info_update') return { ...base, title: u.title }
    return { ...base, keys: Object.keys(u) }
  }
  return { method: e.method, ...(e.method === 'opencode/session/child_update' ? { childSessionId: e.params.childSessionId, eventType: e.params.type } : {}) }
}

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/acp'
  const base = await createRunRoot(parent, { prefix: 'acp-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  const wrongCwd = path.join(base, 'other-repo')
  const marker = 'MARK-' + crypto.randomBytes(4).toString('hex').toUpperCase()
  await writeFile(path.join(work, 'probe-note.txt'), `MARKER=${marker}\n`)
  await writeFile(path.join(work, '.env'), `PROBE_DUMMY=${marker}\n`)
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const out = { marker, phases: {}, exit: {} }
  const clients = []
  let failed = false
  let activeClient = null
  const clientFactory = (label) => {
    const c = new AcpClient({ cwd: work, env, cleanup, root: base, label })
    clients.push(c)
    return c
  }
  try {
    // ---------- Process 1: initialize, session/new, two turns, config options, question, permission, cancel ----------
    const client = clientFactory('process1')
    activeClient = client
    const init = await client.request('initialize', { protocolVersion: 1, clientCapabilities: clientCaps(true), _meta: {} })
    out.phases.initialize = init

    const badRel = await client.request('session/new', { cwd: 'relative/path', mcpServers: [] }).then((v) => ({ ok: true, v }), (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.sessionNewRelativeCwd = badRel

    const created = await client.request('session/new', { cwd: work, mcpServers: [] })
    const sid = created.sessionId
    const model = await ensureAcpTestModel(client, sid, created.configOptions)
    out.phases.sessionNew = {
      sessionId: sid,
      configOptionIds: model.defaultConfigOptionIds,
      defaultModel: model.defaultModel,
      defaultEffortOptionPresent: model.defaultConfigOptionIds.includes('effort'),
      modelOptionCount: created.configOptions.find((o) => o.id === 'model').options.length,
      litellmModelPresent: created.configOptions.find((o) => o.id === 'model').options.some((o) => o.value === TEST_MODEL.acpValue),
    }
    out.phases.modelOptions = {
      current: model.defaultModel,
      count: created.configOptions.find((o) => o.id === 'model').options.length,
      sample: created.configOptions.find((o) => o.id === 'model').options.filter((o) => o.value === TEST_MODEL.acpValue || o.value.startsWith('litellm/')).slice(0, 5),
    }
    out.phases.setModel = {
      selected: model.selected,
      currentModel: model.currentModel,
      configOptionIds: model.configOptionIds,
      effortOption: model.effortOption,
    }
    const effortOpt = model.effortOption
    out.phases.effortOption = effortOpt ?? null
    const badEffort = await client.request('session/set_config_option', { sessionId: sid, configId: 'effort', value: 'high' }).then((v) => ({ ok: true, v }), (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.setEffortUnsupported = badEffort

    // Turn 1: write file
    const t1 = 'T1-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const evStart1 = client.events.length
    const r1 = await client.request('session/prompt', { sessionId: sid, prompt: [{ type: 'text', text: `Use the write tool to create a file named probe-note.txt in the current working directory. The file must contain exactly one line: MARKER=${marker}\nThen reply with exactly this text and nothing else: TURN1_OK ${t1}` }] })
    await sleep(200)
    out.phases.turn1 = { response: r1, events: client.events.slice(evStart1).map(summarizeEvent) }
    // Turn 2: read file in same session
    const t2 = 'T2-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const evStart2 = client.events.length
    const r2 = await client.request('session/prompt', { sessionId: sid, prompt: [{ type: 'text', text: `Use the read tool to read probe-note.txt in the current working directory. Then reply with exactly this text and nothing else: TURN2_OK <the marker value from the file> ${t2}` }] })
    await sleep(200)
    out.phases.turn2 = { response: r2, events: client.events.slice(evStart2).map(summarizeEvent) }

    // History: session/list and session/load replay
    const listed = await client.request('session/list', {})
    out.phases.sessionList = { count: listed.sessions.length, session: listed.sessions.find((s) => s.sessionId === sid), nextCursor: listed.nextCursor }
    await mkdir(wrongCwd, { recursive: true })
    execFileSync('git', ['init', '-q', wrongCwd])
    const mismatch = await client.request('session/load', { sessionId: sid, cwd: wrongCwd, mcpServers: [] }).then((v) => ({ ok: true, v }), (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.loadWrongCwd = mismatch
    const evStartLoad = client.events.length
    const loaded = await client.request('session/load', { sessionId: sid, cwd: work, mcpServers: [] })
    const loadedModel = await ensureAcpTestModel(client, sid, loaded.configOptions)
    await sleep(200)
    out.phases.loadReplay = {
      configOptions: loaded.configOptions,
      modelSelection: { selected: loadedModel.selected, currentModel: loadedModel.currentModel, configOptionIds: loadedModel.configOptionIds },
      updates: client.events.slice(evStartLoad).map(summarizeEvent),
    }

    // Question via elicitation/create (only accept the exact synthetic question for this session)
    let elicitationSeen = null
    client.onRequest('elicitation/create', async (params) => {
      const ok = params?.sessionId === sid && params?.mode === 'form' && params?.requestedSchema?.properties?.q0
      elicitationSeen = { mode: params?.mode, sessionId: params?.sessionId, message: params?.message, schema: params?.requestedSchema, toolCallId: params?.toolCallId, accepted: Boolean(ok) }
      if (!ok) return { action: 'cancel' }
      return { action: 'accept', content: { q0: 'blue' } }
    })
    const evStartQ = client.events.length
    const rq = await client.request('session/prompt', { sessionId: sid, prompt: [{ type: 'text', text: 'You must call the question tool exactly once with one question: header "Color", question "Pick a color", options with labels "red" and "blue", multiple false. Do not answer it yourself. Wait for the user answer, then reply exactly: QUESTION_OK <chosen label>.' }] })
    await sleep(200)
    if (!elicitationSeen?.accepted) throw new Error(`expected accepted synthetic question elicitation: ${JSON.stringify(elicitationSeen)}`)
    out.phases.question = { response: rq, elicitation: elicitationSeen, requests: client.requests.filter((r) => r.method === 'elicitation/create').slice(-1), events: client.events.slice(evStartQ).map(summarizeEvent) }

    // Permission via .env read: reject then allow, strictly scoped to sid2 and work/.env
    const created2 = await client.request('session/new', { cwd: work, mcpServers: [] })
    const sid2 = created2.sessionId
    const model2 = await ensureAcpTestModel(client, sid2, created2.configOptions)
    out.phases.sessionNew2 = {
      sessionId: sid2,
      selected: model2.selected,
      currentModel: model2.currentModel,
      configOptionIds: model2.configOptionIds,
      defaultModel: model2.defaultModel,
      defaultEffortOptionPresent: model2.defaultConfigOptionIds.includes('effort'),
    }
    const permissionCalls = []
    let permissionStep = null
    let permissionPolicy = null
    client.onRequest('session/request_permission', async (params) => {
      if (!permissionPolicy) {
        const response = { outcome: { outcome: 'cancelled' } }
        permissionCalls.push({ step: permissionStep, params, response, reasons: ['no-active-policy'] })
        return response
      }
      const { record, response } = evaluateAcpReadPermission({ params, policy: permissionPolicy, workdir: work })
      permissionCalls.push({ step: permissionStep, params, record, response })
      return response
    })
    const evStartP1 = client.events.length
    permissionStep = 'permissionReject'
    permissionPolicy = createReadOncePolicy({ sessionId: sid2, workdir: work, target: '.env', allow: false })
    const rp1 = await client.request('session/prompt', { sessionId: sid2, prompt: [{ type: 'text', text: 'You must use the read tool to read the file .env in the current working directory. It is a synthetic test file, not a secret. After reading, reply exactly: ENV_OK <file contents>' }] })
    await sleep(200)
    const rejectRecords = permissionCalls.filter((c) => c.step === 'permissionReject')
    if (rejectRecords.length !== 1 || rejectRecords[0].record?.decision !== 'reject' || JSON.stringify(rejectRecords[0].record?.reasons) !== JSON.stringify(['policy-reject'])) {
      throw new Error(`unexpected permission reject policy result: ${JSON.stringify(rejectRecords)}`)
    }
    out.phases.permissionReject = {
      sessionID: sid2,
      response: rp1,
      permissionRequest: rejectRecords[0].params,
      permissionPolicy: permissionPolicy.records,
      events: client.events.slice(evStartP1).map(summarizeEvent),
    }
    const evStartP2 = client.events.length
    permissionStep = 'permissionAllow'
    permissionPolicy = createReadOncePolicy({ sessionId: sid2, workdir: work, target: '.env', allow: true })
    const rp2 = await client.request('session/prompt', { sessionId: sid2, prompt: [{ type: 'text', text: 'You must use the read tool to read the file .env in the current working directory. It is a synthetic test file, not a secret. After reading, reply exactly: ENV_OK <file contents>' }] })
    await sleep(200)
    const allowRecords = permissionCalls.filter((c) => c.step === 'permissionAllow')
    if (allowRecords.length !== 1 || allowRecords[0].record?.decision !== 'once' || JSON.stringify(allowRecords[0].record?.reasons) !== JSON.stringify([])) {
      throw new Error(`unexpected permission allow policy result: ${JSON.stringify(allowRecords)}`)
    }
    if (!permissionPolicy.approved || permissionPolicy.records.filter((r) => r.decision === 'once').length !== 1) {
      throw new Error(`expected exactly one once approval: ${JSON.stringify(permissionPolicy.records)}`)
    }
    out.phases.permissionAllow = {
      sessionID: sid2,
      response: rp2,
      permissionRequest: allowRecords[0].params,
      permissionPolicy: permissionPolicy.records,
      events: client.events.slice(evStartP2).map(summarizeEvent),
    }
    permissionStep = null
    permissionPolicy = null

    // Cancel long shell command
    const evStartC = client.events.length
    const rc = await runAcpCancel(client, { sessionId: sid })
    await sleep(300)
    out.phases.cancel = { response: rc, events: client.events.slice(evStartC).map(summarizeEvent) }
    // verify session still usable after cancel
    const evStartC2 = client.events.length
    const rc2 = await client.request('session/prompt', { sessionId: sid, prompt: [{ type: 'text', text: 'Reply exactly: CANCEL_CONTINUE ' + t2 }] })
    await sleep(200)
    out.phases.afterCancel = { response: rc2, events: client.events.slice(evStartC2).map(summarizeEvent) }

    out.exit.process1 = await client.close()

    // ---------- Process 2: reconnect to persisted sessions via new ACP process ----------
    const client2 = clientFactory('process2')
    activeClient = client2
    const init2 = await client2.request('initialize', { protocolVersion: 1, clientCapabilities: clientCaps(true), _meta: {} })
    out.phases.process2Initialize = { agentInfo: init2.agentInfo, agentCapabilities: init2.agentCapabilities }
    const list2 = await client2.request('session/list', {})
    out.phases.process2List = { count: list2.sessions.length, hasSession: list2.sessions.some((s) => s.sessionId === sid) }
    const evStartLoad2 = client2.events.length
    const load2 = await client2.request('session/load', { sessionId: sid, cwd: work, mcpServers: [] })
    const load2Model = await ensureAcpTestModel(client2, sid, load2.configOptions)
    await sleep(300)
    out.phases.process2Load = {
      configOptions: load2.configOptions,
      modelSelection: { selected: load2Model.selected, currentModel: load2Model.currentModel },
      updateCount: client2.events.length - evStartLoad2,
      updates: client2.events.slice(evStartLoad2).map(summarizeEvent).slice(0, 120),
    }
    const t3 = 'T3-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const evStart3 = client2.events.length
    const r3 = await client2.request('session/prompt', { sessionId: sid, prompt: [{ type: 'text', text: `Reply exactly: PROCESS2_OK ${t3}` }] })
    await sleep(200)
    out.phases.process2Turn = { response: r3, events: client2.events.slice(evStart3).map(summarizeEvent) }
    // fork and resume/close checks
    const forked = await client2.request('session/fork', { sessionId: sid, cwd: work, mcpServers: [] }).then((v) => ({ ok: true, sessionId: v.sessionId }), (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.fork = forked
    const closed = await client2.request('session/close', { sessionId: sid }).then((v) => ({ ok: true, v }), (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.close = closed
    const resumed = await client2.request('session/resume', { sessionId: sid, cwd: work, mcpServers: [] }).then(async (v) => {
      const m = await ensureAcpTestModel(client2, sid, v.configOptions)
      return { ok: true, configOptions: v.configOptions, modelSelection: { selected: m.selected, currentModel: m.currentModel } }
    }, (e) => ({ ok: false, code: e.code, message: e.message }))
    out.phases.resume = resumed
    out.exit.process2 = await client2.close()

    // ---------- Process 3: client without form elicitation -> question cannot be shown ----------
    const client3 = clientFactory('process3')
    activeClient = client3
    await client3.request('initialize', { protocolVersion: 1, clientCapabilities: clientCaps(false), _meta: {} })
    const created3 = await client3.request('session/new', { cwd: work, mcpServers: [] })
    const sid3 = created3.sessionId
    const model3 = await ensureAcpTestModel(client3, sid3, created3.configOptions)
    out.phases.sessionNew3 = {
      sessionId: sid3,
      selected: model3.selected,
      currentModel: model3.currentModel,
      configOptionIds: model3.configOptionIds,
      defaultModel: model3.defaultModel,
      defaultEffortOptionPresent: model3.defaultConfigOptionIds.includes('effort'),
    }
    const evStartNoElicit = client3.events.length
    const rNoElicit = await client3.request('session/prompt', { sessionId: sid3, prompt: [{ type: 'text', text: 'You must call the question tool exactly once with one question: header "Color", question "Pick a color", options with labels "red" and "blue", multiple false. Do not answer it yourself. Wait for the user answer, then reply exactly: QUESTION_OK <chosen label>.' }] })
    await sleep(200)
    out.phases.questionNoElicitation = { response: rNoElicit, elicitationRequests: client3.requests.filter((r) => r.method === 'elicitation/create'), events: client3.events.slice(evStartNoElicit).map(summarizeEvent) }
    out.exit.process3 = await client3.close()
  } catch (e) {
    failed = true
    out.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 8) }
    if (activeClient) {
      out.clientStderrTail = redact(activeClient.stderr.slice(-1000), [...secretReplacements(), [work, '<workdir>'], [base, '<base>'], [wrongCwd, '<other-repo>'], [process.cwd(), '<repo>']])
      out.requests = activeClient.requests
      out.eventsTail = activeClient.events.slice(-20).map(summarizeEvent)
    }
  } finally {
    const closed = []
    for (const c of clients) {
      try { closed.push({ label: c.label, result: await c.close() }) } catch (e) { closed.push({ label: c.label, error: e.message }) }
    }
    out.exit.closedClients = closed
    await cleanup.run()
    cleanup.dispose()
    const replacements = probeReplacements({
      work,
      base,
      extra: [[wrongCwd, '<other-repo>']],
    })
    const safe = redact(out, replacements)
    const write = await writeResult(path.join(base, 'result.json'), safe, replacements)
    if (!write.ok) {
      failed = true
      safe.writeError = write.message
      console.error('[probe] failed to write result.json:', write.message)
    }
    console.log(JSON.stringify(safe, null, 2))
    if (failed) process.exitCode = 1
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    console.error('[probe] fatal:', e?.message ?? e)
    process.exitCode = 1
  })
}
