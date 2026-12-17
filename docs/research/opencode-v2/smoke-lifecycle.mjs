import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import http from 'node:http'
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import {
  createRunRoot, stopChild, openEvents, createReadOncePolicy, evaluateNativeReadPermission,
  evaluateAcpReadPermission, findNativeToolOrder, childExitState, ensureAcpTestModel, writeResult, TEST_MODEL,
} from './lib.mjs'

const libUrl = pathToFileURL(path.resolve('docs/research/opencode-v2/lib.mjs')).href
const smokeRoot = await mkdtemp(path.join(os.tmpdir(), 'clowder-opencode-v2-smoke-'))
const unhandled = []
const onUnhandled = (reason) => { unhandled.push(reason) }
process.on('unhandledRejection', onUnhandled)

let passed = 0
let failed = 0
async function test(name, fn) {
  try {
    await fn()
    passed += 1
    console.log(`ok ${passed + failed} - ${name}`)
  } catch (e) {
    failed += 1
    console.error(`FAIL ${passed + failed} - ${name}: ${e?.stack ?? e}`)
  }
}
async function waitGone(pid, timeoutMs = 2000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    try { process.kill(pid, 0) } catch { return true }
    await new Promise((r) => setTimeout(r, 30))
  }
  return false
}
async function waitForLine(child, prefix, timeoutMs = 5000) {
  return new Promise((resolve, reject) => {
    let buf = ''
    const timer = setTimeout(() => reject(new Error(`timeout waiting ${prefix}; got ${buf}`)), timeoutMs)
    const onData = (d) => {
      buf += d.toString()
      const line = buf.split('\n').find((l) => l.startsWith(prefix))
      if (line) {
        clearTimeout(timer)
        child.stdout.off('data', onData)
        resolve(line)
      }
    }
    child.stdout.on('data', onData)
    child.once('exit', (code) => {
      clearTimeout(timer)
      reject(new Error(`child exited early code=${code} output=${buf}`))
    })
  })
}

const children = []
const servers = []

try {
  // ----- 1. run-root safety: absolute, relative, same-name existing, root refusal -----
  await test('createRunRoot uses mkdtemp under an absolute existing parent and preserves it', async () => {
    const parent = path.join(smokeRoot, 'abs-parent')
    await mkdir(parent, { recursive: true })
    await writeFile(path.join(parent, 'keep.txt'), 'absolute-keep\n')
    const a = await createRunRoot(parent)
    const b = await createRunRoot(parent)
    assert.notEqual(a, b)
    assert.equal(path.dirname(a), parent)
    assert.equal(await readFile(path.join(parent, 'keep.txt'), 'utf8'), 'absolute-keep\n')
    assert.equal(await readFile(path.join(a, '.probe-owned'), 'utf8').then((s) => JSON.parse(s).pid), process.pid)
  })

  await test('createRunRoot accepts a relative parent without deleting it', async () => {
    const parent = path.join(smokeRoot, 'rel-parent')
    await mkdir(parent, { recursive: true })
    await writeFile(path.join(parent, 'keep.txt'), 'relative-keep\n')
    const rel = path.relative(process.cwd(), parent)
    const runRoot = await createRunRoot(rel)
    assert.equal(path.dirname(runRoot), parent)
    assert.equal(await readFile(path.join(parent, 'keep.txt'), 'utf8'), 'relative-keep\n')
  })

  await test('createRunRoot does not clobber a same-name existing path and creates unique children', async () => {
    const same = path.join(smokeRoot, 'same-name')
    await mkdir(same, { recursive: true })
    await writeFile(path.join(same, 'keep.txt'), 'same-name-keep\n')
    await mkdir(path.join(same, 'native'), { recursive: true })
    await writeFile(path.join(same, 'native', 'keep.txt'), 'nested-keep\n')
    const r1 = await createRunRoot(path.join(same, 'native'))
    const r2 = await createRunRoot(path.join(same, 'native'))
    assert.notEqual(r1, r2)
    assert.equal(await readFile(path.join(same, 'keep.txt'), 'utf8'), 'same-name-keep\n')
    assert.equal(await readFile(path.join(same, 'native', 'keep.txt'), 'utf8'), 'nested-keep\n')
    const retry = await createRunRoot(r1)
    assert.equal(path.dirname(retry), r1)
    assert.equal(await readFile(path.join(r1, '.probe-owned'), 'utf8').then((s) => JSON.parse(s).pid), process.pid)
  })

  await test('createRunRoot refuses the filesystem root', async () => {
    await assert.rejects(() => createRunRoot('/'), /refusing filesystem root/)
  })

  // ----- 2. stopChild exit states, timeout escalation, no waiting on exited children -----
  await test('stopChild returns immediately for a child that already exited or was signal-killed', async () => {
    const exited = spawn(process.execPath, ['-e', 'process.exit(0)'], { stdio: 'ignore' })
    children.push(exited)
    await new Promise((r) => exited.once('exit', r))
    const t0 = Date.now()
    assert.deepEqual(await stopChild(exited), { code: 0, signal: null })
    assert.ok(Date.now() - t0 < 200, 'already-exited child must not wait for a future exit')

    const signaled = spawn(process.execPath, ['-e', "process.kill(process.pid, 'SIGTERM')"], { stdio: 'ignore' })
    children.push(signaled)
    await new Promise((r) => signaled.once('exit', r))
    assert.equal(childExitState(signaled)?.signal, 'SIGTERM')
    const t1 = Date.now()
    const state = await stopChild(signaled)
    assert.equal(state.code, null)
    assert.equal(state.signal, 'SIGTERM')
    assert.ok(Date.now() - t1 < 200, 'signal-killed child must not wait for a future exit')
  })

  await test('stopChild escalates SIGTERM to SIGKILL for a stubborn child', async () => {
    const stubborn = spawn(process.execPath, ['-e', "process.on('SIGTERM', () => {}); console.log('READY'); setInterval(() => {}, 1000)"], { stdio: ['ignore', 'pipe', 'ignore'] })
    children.push(stubborn)
    await waitForLine(stubborn, 'READY')
    const t0 = Date.now()
    const state = await stopChild(stubborn, { timeoutMs: 200, killTimeoutMs: 1000 })
    assert.equal(state.signal, 'SIGKILL')
    assert.ok(Date.now() - t0 < 2500)
    assert.equal(await waitGone(stubborn.pid), true)
  })

  await test('SIGINT/SIGTERM cleanup stops only own children and preserves existing data', async () => {
    const script = path.join(smokeRoot, 'cleanup-child.mjs')
    const marker = path.join(smokeRoot, 'cleanup-marker.txt')
    await writeFile(script, `
import { spawn } from 'node:child_process'
import { writeFile } from 'node:fs/promises'
import { createCleanup } from ${JSON.stringify(libUrl)}
const cleanup = createCleanup()
const owned = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' })
cleanup.add(async () => {
  owned.kill('SIGTERM')
  await new Promise((r) => owned.once('exit', r))
  await writeFile(${JSON.stringify(marker)}, 'cleaned\\n')
})
console.log('READY ' + owned.pid)
setInterval(() => {}, 1000)
`)
    for (const [signal, expectedCode] of [['SIGTERM', 143], ['SIGINT', 130]]) {
      await rm(marker, { force: true })
      const unrelated = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' })
      children.push(unrelated)
      const child = spawn(process.execPath, [script], { stdio: ['ignore', 'pipe', 'pipe'] })
      children.push(child)
      const line = await waitForLine(child, 'READY ')
      const ownedPid = Number(line.split(' ')[1])
      child.kill(signal)
      const [code, sig] = await new Promise((resolve) => child.once('exit', (c, s) => resolve([c, s])))
      assert.equal(sig, null)
      assert.equal(code, expectedCode)
      assert.equal(await readFile(marker, 'utf8'), 'cleaned\n')
      assert.equal(await waitGone(ownedPid), true)
      assert.equal(process.kill(unrelated.pid, 0), true, 'unrelated process must survive cleanup')
      await stopChild(unrelated)
    }
  })

  // ----- 3. SSE pump errors are bounded and active abort has no unhandled rejection -----
  await test('openEvents aborts/closes and stream failures produce no unhandled rejection', async () => {
    const startSse = (onConnected) => new Promise((resolve) => {
      const srv = http.createServer((req, res) => {
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        res.write('data: {"type":"server.connected","data":{"stream":"smoke"}}\n\n')
        onConnected(req, res)
      })
      srv.listen(0, '127.0.0.1', () => {
        servers.push(srv)
        resolve({ srv, url: `http://127.0.0.1:${srv.address().port}` })
      })
    })
    const { url: url1 } = await startSse((req, res) => { setTimeout(() => res.destroy(), 60) })
    const stream1 = await openEvents({ url: url1, auth: '' })
    await assert.rejects(() => stream1.waitFor(() => false, 2000, 'never'), /stream closed|socket|terminated|other side closed/i)
    await stream1.close()

    const { url: url2 } = await startSse((req, res) => { setTimeout(() => res.write('data: {not-json}\n\n'), 60) })
    const stream2 = await openEvents({ url: url2, auth: '' })
    await assert.rejects(() => stream2.waitFor(() => false, 2000, 'never'), SyntaxError)
    await stream2.close()

    const { url: url3 } = await startSse(() => {})
    const stream3 = await openEvents({ url: url3, auth: '' })
    await stream3.close()
    await stream3.close()
    await new Promise((r) => setTimeout(r, 100))
    assert.equal(unhandled.length, 0, `unhandled rejections: ${unhandled.map(String).join('; ')}`)
  })

  // ----- 4. read-once permission policy: exact match only, all mismatches reject -----
  await test('native read-once policy allows one exact scoped read and rejects mismatches', async () => {
    const work = path.join(smokeRoot, 'native-policy-work')
    await mkdir(work, { recursive: true })
    await writeFile(path.join(work, 'probe-note.txt'), 'MARKER=SMOKE\n')
    const request = (overrides = {}) => ({
      id: 'per_1', sessionID: 'ses_a', action: 'read', resources: ['probe-note.txt'],
      source: { type: 'tool', id: 'call_1' }, ...overrides,
    })
    const good = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: 'probe-note.txt', allow: true })
    const first = evaluateNativeReadPermission({ request: request(), toolName: 'read', policy: good })
    assert.equal(first.decision, 'once')
    assert.deepEqual(first.reasons, [])
    assert.equal(good.approved, true)
    const second = evaluateNativeReadPermission({ request: request({ id: 'per_2', source: { type: 'tool', id: 'call_2' } }), toolName: 'read', policy: good })
    assert.equal(second.decision, 'reject')
    assert.ok(second.reasons.includes('duplicate-approval'))
    const duplicate = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: 'probe-note.txt', allow: true })
    assert.equal(evaluateNativeReadPermission({ request: request(), toolName: 'read', policy: duplicate }).decision, 'once')
    const dup2 = evaluateNativeReadPermission({ request: request(), toolName: 'read', policy: duplicate })
    assert.equal(dup2.decision, 'reject')
    assert.ok(dup2.reasons.includes('duplicate-request'))

    const cases = [
      ['different session', request({ sessionID: 'ses_b' }), 'read', 'different-session'],
      ['unknown request id', request({ id: undefined }), 'read', 'unknown-request'],
      ['unexpected action', request({ action: 'write' }), 'read', 'unexpected-action'],
      ['unexpected tool name', request(), 'write', 'unexpected-tool'],
      ['out-of-bounds target', request({ resources: ['../outside.txt'] }), 'read', 'out-of-scope-target'],
      ['absolute outside target', request({ resources: ['/etc/passwd'] }), 'read', 'out-of-scope-target'],
      ['multiple targets', request({ resources: ['probe-note.txt', 'probe-note.txt'] }), 'read', 'unexpected-target-count'],
    ]
    for (const [label, req, toolName, reason] of cases) {
      const policy = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: 'probe-note.txt', allow: true })
      const record = evaluateNativeReadPermission({ request: req, toolName, policy })
      assert.equal(record.decision, 'reject', label)
      assert.ok(record.reasons.includes(reason), `${label}: ${JSON.stringify(record.reasons)}`)
    }
    const rejectPolicy = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: 'probe-note.txt', allow: false })
    const rejected = evaluateNativeReadPermission({ request: request(), toolName: 'read', policy: rejectPolicy })
    assert.equal(rejected.decision, 'reject')
    assert.deepEqual(rejected.reasons, ['policy-reject'])
  })

  await test('ACP read-once policy allows one exact synthetic .env read and rejects mismatches', async () => {
    const work = path.join(smokeRoot, 'acp-policy-work')
    await mkdir(work, { recursive: true })
    await writeFile(path.join(work, '.env'), 'PROBE_DUMMY=SMOKE\n')
    const options = [
      { optionId: 'once', kind: 'allow_once', name: 'Allow once' },
      { optionId: 'always', kind: 'allow_always', name: 'Always allow' },
      { optionId: 'reject', kind: 'reject_once', name: 'Reject' },
    ]
    const params = (overrides = {}) => ({
      sessionId: 'ses_a',
      toolCall: {
        toolCallId: 'call_1', name: 'read', kind: 'read',
        rawInput: { path: '.env' }, locations: [{ path: path.join(work, '.env') }],
      },
      options,
      ...overrides,
    })
    const good = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: '.env', allow: true })
    const first = evaluateAcpReadPermission({ params: params(), policy: good, workdir: work })
    assert.equal(first.record.decision, 'once')
    assert.deepEqual(first.response, { outcome: { outcome: 'selected', optionId: 'once' } })
    assert.equal(first.response.outcome.optionId === 'always', false)
    const second = evaluateAcpReadPermission({
      params: params({ toolCall: { ...params().toolCall, toolCallId: 'call_2' } }),
      policy: good, workdir: work,
    })
    assert.equal(second.record.decision, 'reject')
    assert.ok(second.record.reasons.includes('duplicate-approval'))

    const duplicate = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: '.env', allow: true })
    assert.equal(evaluateAcpReadPermission({ params: params(), policy: duplicate, workdir: work }).record.decision, 'once')
    const dup = evaluateAcpReadPermission({ params: params(), policy: duplicate, workdir: work })
    assert.equal(dup.record.decision, 'reject')
    assert.ok(dup.record.reasons.includes('duplicate-tool-call'))

    const cases = [
      ['different session', params({ sessionId: 'ses_b' }), 'different-session'],
      ['unknown tool call id', params({ toolCall: { ...params().toolCall, toolCallId: undefined } }), 'unknown-request'],
      ['wrong tool', params({ toolCall: { ...params().toolCall, name: 'write' } }), 'unexpected-action'],
      ['wrong kind', params({ toolCall: { ...params().toolCall, kind: 'edit' } }), 'unexpected-kind'],
      ['out-of-bounds raw path', params({ toolCall: { ...params().toolCall, rawInput: { path: '../outside' } } }), 'out-of-scope-target'],
      ['out-of-bounds location', params({ toolCall: { ...params().toolCall, locations: [{ path: '/etc/passwd' }] } }), 'out-of-scope-target'],
      ['missing once option', params({ options: [{ optionId: 'always', kind: 'allow_always' }, { optionId: 'reject', kind: 'reject_once' }] }), 'missing-once-option'],
    ]
    for (const [label, ps, reason] of cases) {
      const policy = createReadOncePolicy({ sessionId: 'ses_a', workdir: work, target: '.env', allow: true })
      const out = evaluateAcpReadPermission({ params: ps, policy, workdir: work })
      assert.equal(out.record.decision, 'reject', label)
      assert.ok(out.record.reasons.includes(reason), `${label}: ${JSON.stringify(out.record.reasons)}`)
      assert.notEqual(out.response.outcome.optionId, 'once', label)
      assert.notEqual(out.response.outcome.optionId, 'always', label)
    }
  })

  await test('native tool ordering helper detects called before asked', async () => {
    const id = 'call_order'
    const events = [
      { ev: { type: 'session.tool.called', data: { id } } },
      { ev: { type: 'permission.asked', data: { source: { id } } } },
    ]
    assert.equal(findNativeToolOrder(events, id).calledBeforeAsked, true)
    events.reverse()
    assert.equal(findNativeToolOrder(events, id).calledBeforeAsked, false)
  })

  await test('ACP model selection explicitly switches and confirms only the authorized test model', async () => {
    const serverSideDefault = {
      id: 'model', currentValue: 'opencode/muse-ember-1.1-free',
      options: [{ value: 'opencode/muse-ember-1.1-free' }, { value: TEST_MODEL.acpValue }],
    }
    const eff = { id: 'effort', currentValue: 'default', options: [{ value: 'high' }] }
    const mode = { id: 'mode', currentValue: 'build', options: [] }
    const calls = []
    const client = {
      async request(method, params) {
        calls.push({ method, params })
        return { configOptions: [{ ...serverSideDefault, currentValue: TEST_MODEL.acpValue }, mode] }
      },
    }
    const selected = await ensureAcpTestModel(client, 'ses_mock', [serverSideDefault, eff, mode])
    assert.equal(calls.length, 1)
    assert.equal(calls[0].method, 'session/set_config_option')
    assert.equal(calls[0].params.value, TEST_MODEL.acpValue)
    assert.equal(selected.selected, true)
    assert.equal(selected.currentModel, TEST_MODEL.acpValue)
    assert.equal(selected.effortOption, null)
    assert.deepEqual(selected.defaultConfigOptionIds, ['model', 'effort', 'mode'])
    assert.deepEqual(selected.configOptionIds, ['model', 'mode'])

    const noCall = { async request() { throw new Error('should not call set_config_option') } }
    const already = await ensureAcpTestModel(noCall, 'ses_mock', [{ ...serverSideDefault, currentValue: TEST_MODEL.acpValue }, mode])
    assert.equal(already.selected, false)
    assert.equal(already.currentModel, TEST_MODEL.acpValue)
    await assert.rejects(() => ensureAcpTestModel(noCall, 'ses_mock', [{ ...serverSideDefault, options: [{ value: 'opencode/muse-ember-1.1-free' }] }]), /not offered/)
    await assert.rejects(() => ensureAcpTestModel(noCall, 'ses_mock', [mode]), /missing model config option/)
    await assert.rejects(
      () => ensureAcpTestModel({ async request() { return { configOptions: [serverSideDefault, mode] } } }, 'ses_mock', [serverSideDefault, eff, mode]),
      /not confirmed/,
    )
  })

  // ----- 4b. ACP cancel handles prompt rejection and event-wait failure without unhandled rejections -----
  await test('ACP cancel success path waits for the shell event then sends cancel and awaits prompt', async () => {
    const { runAcpCancel } = await import(pathToFileURL(path.resolve('docs/research/opencode-v2/probe-acp.mjs')).href)
    const calls = []
    let resolvePrompt
    const eventPromise = Promise.resolve({ method: 'session/update' })
    const client = {
      request(method, params) {
        calls.push({ kind: 'request', method, params })
        return new Promise((resolve) => { resolvePrompt = resolve })
      },
      waitEvent(pred, timeoutMs, label, { signal } = {}) {
        calls.push({ kind: 'waitEvent', label, signal: Boolean(signal) })
        return eventPromise
      },
      notify(method, params) {
        calls.push({ kind: 'notify', method, params })
        resolvePrompt({ stopReason: 'cancelled' })
      },
    }
    const response = await runAcpCancel(client, { sessionId: 'ses_mock', sleepMs: 1, waitTimeoutMs: 1000 })
    assert.deepEqual(response, { stopReason: 'cancelled' })
    assert.deepEqual(calls.map((c) => c.kind), ['request', 'waitEvent', 'notify'])
    assert.equal(calls[1].signal, true)
    assert.equal(calls[2].method, 'session/cancel')
  })

  await test('ACP cancel prompt rejection aborts event wait promptly and never sends cancel', async () => {
    const { runAcpCancel } = await import(pathToFileURL(path.resolve('docs/research/opencode-v2/probe-acp.mjs')).href)
    let notified = false
    const t0 = Date.now()
    const client = {
      request() { return Promise.reject(new Error('prompt rejected early')) },
      waitEvent(pred, timeoutMs, label, { signal } = {}) {
        return new Promise((resolve, reject) => {
          const timer = setTimeout(() => reject(new Error('timeout waiting event')), timeoutMs)
          signal?.addEventListener('abort', () => { clearTimeout(timer); reject(new Error('aborted waiting event')) }, { once: true })
        })
      },
      notify() { notified = true },
    }
    await assert.rejects(
      () => runAcpCancel(client, { sessionId: 'ses_mock', sleepMs: 1, waitTimeoutMs: 5000 }),
      /prompt rejected early/,
    )
    assert.equal(notified, false, 'cancel must not be sent when prompt already rejected')
    assert.ok(Date.now() - t0 < 1500, 'event wait must stop promptly after prompt rejection')
  })

  await test('ACP cancel event-wait failure returns without sending cancel and keeps prompt rejection handled', async () => {
    const { runAcpCancel } = await import(pathToFileURL(path.resolve('docs/research/opencode-v2/probe-acp.mjs')).href)
    let notified = false
    let resolvePrompt
    const client = {
      request() { return new Promise((resolve) => { resolvePrompt = resolve }) },
      waitEvent() { return Promise.reject(new Error('timeout waiting shell event')) },
      notify() { notified = true },
    }
    await assert.rejects(
      () => runAcpCancel(client, { sessionId: 'ses_mock', sleepMs: 1, waitTimeoutMs: 1000 }),
      /timeout waiting shell event/,
    )
    assert.equal(notified, false, 'cancel must not be sent when the shell event wait failed')
    resolvePrompt({})
    await new Promise((r) => setTimeout(r, 30))
  })

  // ----- 4c. result write failures are reported with redacted errors -----
  await test('writeResult reports redacted write failures and writes valid JSON on success', async () => {
    const dir = path.join(smokeRoot, 'write-result')
    await mkdir(dir, { recursive: true })
    const secret = 'secret-result-path-token'
    const blocker = path.join(dir, secret)
    await writeFile(blocker, 'not a directory\n')
    const replacements = [[dir, '<base>'], [secret, '<redacted>']]
    const bad = await writeResult(path.join(blocker, 'result.json'), { ok: 1 }, replacements)
    assert.equal(bad.ok, false)
    assert.equal(typeof bad.message, 'string')
    assert.equal(bad.message.includes(dir), false, `unredacted base in ${bad.message}`)
    assert.equal(bad.message.includes(secret), false, `unredacted secret in ${bad.message}`)
    assert.ok(bad.message.includes('<base>') || bad.message.includes('<redacted>'), bad.message)
    const goodFile = path.join(dir, 'result.json')
    assert.deepEqual(await writeResult(goodFile, { ok: 1 }, replacements), { ok: true })
    assert.deepEqual(JSON.parse(await readFile(goodFile, 'utf8')), { ok: 1 })
  })

  // ----- 4d. native two-turn validation rejects failures, missing files, marker mismatch and extra tools -----
  await test('validateNativeTwoTurn requires succeeded turns, completed write/read, markers and results', async () => {
    const { validateNativeTwoTurn } = await import(pathToFileURL(path.resolve('docs/research/opencode-v2/probe-native.mjs')).href)
    const t1 = 'T1-AAAA1111'
    const t2 = 'T2-BBBB2222'
    const sid = 'ses_validation'
    const workdir = '/tmp/work'
    const target = path.join(workdir, 'probe-note.txt')
    const messages1 = [
      { id: 'u1', type: 'user', text: 'write' },
      { id: 'a1', type: 'assistant', content: [{ type: 'tool', id: 'call_w', name: 'write', status: 'completed', input: { content: `MARKER=${t1}\n`, path: target } }] },
      { id: 'a2', type: 'assistant', content: [{ type: 'text', text: `TURN1_OK ${t1}` }] },
      { id: 'i1', type: 'idle', outcome: 'succeeded' },
    ]
    const messages2 = [
      ...messages1,
      { id: 'u2', type: 'user', text: 'read' },
      { id: 'a3', type: 'assistant', content: [{ type: 'tool', id: 'call_r', name: 'read', status: 'completed', input: { path: 'probe-note.txt' } }] },
      { id: 'a4', type: 'assistant', content: [{ type: 'text', text: `TURN2_OK ${t1} ${t2}` }] },
      { id: 'i2', type: 'idle', outcome: 'succeeded' },
    ]
    const events1 = [
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_w', name: 'write' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_w', content: [{ type: 'text', text: 'Created file successfully: probe-note.txt' }] } },
      { type: 'session.text.ended', data: { sessionID: sid, assistantMessageID: 'a2', ordinal: 0, text: `TURN1_OK ${t1}` } },
    ]
    const events2 = [
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_r', name: 'read' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_r', content: [{ type: 'text', text: `1: MARKER=${t1}` }] } },
      { type: 'session.text.ended', data: { sessionID: sid, assistantMessageID: 'a4', ordinal: 1, text: `TURN2_OK ${t1} ${t2}` } },
    ]
    const base = { t1, t2, workdir, terminal1: 'session.execution.succeeded', terminal2: 'session.execution.succeeded', messages1, messages2, events1, events2, file: `MARKER=${t1}\n` }
    validateNativeTwoTurn(base)
    assert.throws(() => validateNativeTwoTurn({ ...base, terminal2: 'session.execution.failed' }), /turn2 terminal/)
    assert.throws(() => validateNativeTwoTurn({ ...base, file: { error: 'ENOENT' } }), /probe-note\.txt/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      messages1: [messages1[0], { ...messages1[1], content: [{ ...messages1[1].content[0], name: 'shell' }] }, messages1[2], messages1[3]],
    }), /expected write tool/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: [events2[0], { ...events2[1], data: { sessionID: sid, id: 'call_r', content: [{ type: 'text', text: 'empty' }] } }, events2[2]],
    }), /read result must contain/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events1: [events1[0], events1[1], { ...events1[2], data: { ...events1[2].data, ordinal: undefined } }],
    }), /text\.ended ordinal/)
  })

  await test('validateNativeTwoTurn accepts the real write-then-confirm-read and repeated same-file reads, and rejects other files, unknown tools, failed/incomplete actions and ID mismatches', async () => {
    const { validateNativeTwoTurn } = await import(pathToFileURL(path.resolve('docs/research/opencode-v2/probe-native.mjs')).href)
    const t1 = 'T1-CCCC3333'
    const t2 = 'T2-DDDD4444'
    const sid = 'ses_validation_real'
    const workdir = '/tmp/work'
    const target = path.join(workdir, 'probe-note.txt')
    const other = '/tmp/other/probe-note.txt'
    const tool = (id, name, input) => ({ type: 'tool', id, name, state: { status: 'completed', input } })
    const messages1 = [
      { id: 'u1', type: 'user', text: 'write' },
      { id: 'a1', type: 'assistant', content: [
        tool('call_w', 'write', { path: target, content: `MARKER=${t1}\n` }),
        tool('call_r1', 'read', { path: 'probe-note.txt' }),
      ] },
      { id: 'a2', type: 'assistant', content: [{ type: 'text', text: `TURN1_OK ${t1}` }] },
      { id: 'i1', type: 'idle', outcome: 'succeeded' },
    ]
    const messages2 = [
      ...messages1,
      { id: 'u2', type: 'user', text: 'read' },
      { id: 'a3', type: 'assistant', content: [
        tool('call_r2', 'read', { path: 'probe-note.txt' }),
        tool('call_r3', 'read', { path: target }),
      ] },
      { id: 'a4', type: 'assistant', content: [{ type: 'text', text: `TURN2_OK ${t1} ${t2}` }] },
      { id: 'i2', type: 'idle', outcome: 'succeeded' },
    ]
    const events1 = [
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_w', name: 'write' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_w', content: [{ type: 'text', text: 'Created file successfully: probe-note.txt' }] } },
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_r1', name: 'read' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_r1', content: [{ type: 'text', text: `1: MARKER=${t1}` }] } },
      { type: 'session.text.ended', data: { sessionID: sid, assistantMessageID: 'a2', ordinal: 0, text: `TURN1_OK ${t1}` } },
    ]
    const events2 = [
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_r2', name: 'read' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_r2', content: [{ type: 'text', text: `1: MARKER=${t1}` }] } },
      { type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_r3', name: 'read' } },
      { type: 'session.tool.success', data: { sessionID: sid, id: 'call_r3', content: [{ type: 'text', text: `1: MARKER=${t1}` }] } },
      { type: 'session.text.ended', data: { sessionID: sid, assistantMessageID: 'a4', ordinal: 1, text: `TURN2_OK ${t1} ${t2}` } },
    ]
    const base = { t1, t2, workdir, terminal1: 'session.execution.succeeded', terminal2: 'session.execution.succeeded', messages1, messages2, events1, events2, file: `MARKER=${t1}\n` }
    validateNativeTwoTurn(base)

    const editTool = (messages, id, fn) => messages.map((m) => m.type === 'assistant'
      ? { ...m, content: m.content.map((c) => c.type === 'tool' && c.id === id ? fn(c) : c) }
      : m)
    const editEvents = (events, fn) => { const copy = JSON.parse(JSON.stringify(events)); fn(copy); return copy }

    for (const [label, mutate] of [
      ['turn1 write other dir', (b) => ({ ...b, messages1: editTool(b.messages1, 'call_w', (c) => ({ ...c, state: { ...c.state, input: { ...c.state.input, path: other } } })) })],
      ['turn1 read other dir', (b) => ({ ...b, messages1: editTool(b.messages1, 'call_r1', (c) => ({ ...c, state: { ...c.state, input: { ...c.state.input, path: other } } })) })],
      ['turn2 read other dir', (b) => ({ ...b, messages2: editTool(b.messages2, 'call_r2', (c) => ({ ...c, state: { ...c.state, input: { ...c.state.input, path: other } } })) })],
    ]) {
      assert.throws(() => validateNativeTwoTurn(mutate(base)), /working directory|probe-note\.txt/, label)
    }

    assert.throws(() => validateNativeTwoTurn({
      ...base,
      messages1: editTool(messages1, 'call_w', (c) => ({ ...c, name: 'shell' })),
    }), /expected write tool/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      messages2: editTool(messages2, 'call_r2', (c) => ({ ...c, name: 'write' })),
    }), /must not write/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      messages2: editTool(messages2, 'call_r3', (c) => ({ ...c, state: { ...c.state, status: 'running' } })),
    }), /must complete/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      messages2: editTool(messages2, 'call_r3', (c) => ({ ...c, state: { ...c.state, status: 'error' } })),
    }), /must complete/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => { e.push({ type: 'session.tool.failed', data: { sessionID: sid, id: 'call_r2' } }) }),
    }), /failed tools/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => { e.splice(3, 1) }),
    }), /success event/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => {
        e[2].data.id = 'call_other'
        e[3].data.id = 'call_other'
      }),
    }), /ids must match/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => { e[2].data.name = 'write' }),
    }), /names must match/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => { e.push({ type: 'session.tool.called', data: { sessionID: sid, id: 'call_unknown', input: {} } }) }),
    }), /must reference a started tool id/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events1: editEvents(events1, (e) => { e.push({ type: 'session.tool.input.started', data: { sessionID: sid, id: 'call_extra', name: 'read' } }) }),
    }), /must match|must only call/)
    assert.throws(() => validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => {
        for (const ev of e) if (ev.type === 'session.tool.success') ev.data.content = [{ type: 'text', text: 'empty' }]
      }),
    }), /read result must contain/)

    // At least one completed read must return the marker; another same-file read may be harmless.
    validateNativeTwoTurn({
      ...base,
      events2: editEvents(events2, (e) => { e[1].data.content = [{ type: 'text', text: 'empty' }] }),
    })
  })

  // ----- 5. all probe entry points fail non-zero, redact secrets, and preserve caller dir -----
  await test('all seven probes exit non-zero on early failure without leaking secrets or deleting caller data', async () => {
    const parent = path.join(smokeRoot, 'probe-parent')
    await mkdir(parent, { recursive: true })
    await writeFile(path.join(parent, 'keep.txt'), 'probe-parent-keep\n')
    const fakeBin = path.join(smokeRoot, 'fake-opencode.mjs')
    await writeFile(fakeBin, `#!/usr/bin/env node
process.stderr.write('fake failure secret=' + (process.env.LITELLM_API_KEY || '') + ' base=' + (process.env.LITELLM_BASE_URL || '') + '\\n')
process.exit(1)
`)
    await chmod(fakeBin, 0o755)
    const secret = randomBytes(24).toString('hex')
    const baseUrl = 'http://127.0.0.1:9/private-litellm'
    const probes = ['probe-native.mjs', 'probe-controls.mjs', 'probe-decline.mjs', 'probe-reconnect.mjs', 'probe-restart.mjs', 'probe-service.mjs', 'probe-acp.mjs']
    for (const probe of probes) {
      const env = {
        ...process.env,
        OPENCODE_BIN: fakeBin,
        LITELLM_API_KEY: secret,
        LITELLM_BASE_URL: baseUrl,
      }
      const res = await new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [path.resolve('docs/research/opencode-v2', probe), parent], { env, stdio: ['ignore', 'pipe', 'pipe'] })
        let stdout = ''
        let stderr = ''
        const timer = setTimeout(() => { child.kill('SIGKILL'); reject(new Error(`${probe} timed out`)) }, 20000)
        child.stdout.on('data', (d) => { stdout += d.toString() })
        child.stderr.on('data', (d) => { stderr += d.toString() })
        child.once('error', reject)
        child.once('exit', (code, signal) => { clearTimeout(timer); resolve({ code, signal, stdout, stderr }) })
      })
      assert.notEqual(res.code, 0, `${probe} exit code: ${res.code} stderr=${res.stderr}`)
      assert.equal(res.signal, null, `${probe} signal: ${res.signal}`)
      const combined = res.stdout + res.stderr
      assert.equal(combined.includes(secret), false, `${probe} leaked LITELLM_API_KEY in output`)
      assert.equal(combined.includes(baseUrl), false, `${probe} leaked LITELLM_BASE_URL in output`)
      assert.equal(await readFile(path.join(parent, 'keep.txt'), 'utf8'), 'probe-parent-keep\n')
    }
    const entries = await readdir(parent)
    assert.ok(entries.includes('keep.txt'))
    assert.ok(entries.length >= 2, 'each probe should create its own unique run directory under parent')
  })
} finally {
  process.off('unhandledRejection', onUnhandled)
  for (const srv of servers) {
    try { srv.closeAllConnections?.() } catch {}
    await new Promise((r) => srv.close(r))
  }
  for (const child of children) {
    if (child.exitCode === null && child.signalCode === null) {
      try { child.kill('SIGKILL') } catch {}
      await new Promise((r) => child.once('exit', r))
    }
  }
  await rm(smokeRoot, { recursive: true, force: true })
}

if (unhandled.length > 0 && failed === 0) {
  failed += 1
  console.error(`FAIL unhandled rejections: ${unhandled.map(String).join('; ')}`)
}
console.log(JSON.stringify({ passed, failed, unhandledRejections: unhandled.length }))
if (failed > 0) process.exitCode = 1
