import assert from 'node:assert/strict'
import { mkdir, readFile } from 'node:fs/promises'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, startServer, api, openEvents, waitExecutionDone, dumpJson, writeResult,
  listMessages, summarizeEvent, redact, sleep, createCleanup, probeReplacements, TEST_MODEL,
} from './lib.mjs'

function eventToolResultText(ev) {
  return (ev?.data?.content ?? []).map((c) => (c?.type === 'text' ? c.text : '')).join('\n')
}

function toolCallsFromMessages(messages) {
  return messages.flatMap((m) => m.type === 'assistant'
    ? (m.content ?? []).filter((c) => c.type === 'tool').map((c) => {
        const state = c.state ?? c
        return { id: c.id, name: c.name, status: state.status, input: state.input }
      })
    : [])
}

function assistantTextFromMessages(messages) {
  return messages.flatMap((m) => m.type === 'assistant'
    ? (m.content ?? []).filter((c) => c.type === 'text').map((c) => c.text)
    : []).join('\n')
}

function assertProbeTargetFile(tool, label, workdir, target) {
  const rawPath = tool.input?.path
  assert.equal(typeof rawPath, 'string', `${label} ${tool.name} tool must include a path resolving to probe-note.txt in the working directory`)
  assert.ok(rawPath.length > 0, `${label} ${tool.name} tool path must resolve to probe-note.txt in the working directory`)
  assert.equal(
    path.resolve(workdir, rawPath),
    target,
    `${label} ${tool.name} tool must resolve to probe-note.txt in the working directory; got ${rawPath}`,
  )
}

function assertCorrelatedToolEvents({ label, tools, events, workdir, target }) {
  const started = events.filter((e) => e.type === 'session.tool.input.started')
  assert.equal(events.some((e) => e.type === 'session.tool.failed'), false, `${label} must not contain failed tools`)
  assert.deepEqual(
    started.map((e) => e.data?.name),
    tools.map((t) => t.name),
    `${label} SSE tool names must match messages`,
  )
  const startedIds = started.map((e) => e.data?.id)
  assert.ok(startedIds.every((id) => typeof id === 'string' && id.length > 0), `${label} SSE tool events must include tool ids`)
  assert.deepEqual(startedIds, tools.map((t) => t.id), `${label} message and SSE tool ids must match`)
  assert.equal(new Set(startedIds).size, startedIds.length, `${label} SSE tool ids must be unique`)

  for (const type of ['session.tool.input.ended', 'session.tool.called', 'session.tool.progress', 'session.tool.success']) {
    for (const ev of events.filter((e) => e.type === type)) {
      assert.ok(
        startedIds.includes(ev.data?.id),
        `${label} ${type} event must reference a started tool id; got ${String(ev.data?.id)}`,
      )
    }
  }
  const successes = events.filter((e) => e.type === 'session.tool.success')
  const successIds = successes.map((e) => e.data?.id)
  assert.equal(new Set(successIds).size, successIds.length, `${label} SSE success events must be unique per tool id`)
  const successesById = new Map(successes.map((e) => [e.data?.id, e]))
  for (const tool of tools) {
    assert.equal(tool.status, 'completed', `${label} ${tool.name} tool must complete`)
    assertProbeTargetFile(tool, label, workdir, target)
    assert.ok(successesById.has(tool.id), `${label} ${tool.name} tool ${String(tool.id)} must have a success event`)
  }
  return successesById
}

export function validateNativeTwoTurn({ t1, t2, terminal1, terminal2, messages1, messages2, events1, events2, file, workdir }) {
  assert.equal(terminal1, 'session.execution.succeeded', `turn1 terminal=${String(terminal1)}`)
  assert.equal(terminal2, 'session.execution.succeeded', `turn2 terminal=${String(terminal2)}`)
  assert.equal(file, `MARKER=${t1}\n`, 'probe-note.txt must contain the synthetic write marker')
  assert.ok(typeof workdir === 'string' && workdir.length > 0, 'workdir must be provided to resolve tool paths')
  const target = path.resolve(workdir, 'probe-note.txt')
  const seen1 = new Set(messages1.map((m) => m.id))
  const newMessages2 = messages2.filter((m) => !seen1.has(m.id))

  const tools1 = toolCallsFromMessages(messages1)
  assert.ok(tools1.every((t) => t.name === 'write' || t.name === 'read'), `turn1 must only call the expected write tool and harmless same-file reads; got ${tools1.map((t) => t.name).join(', ')}`)
  assert.ok(tools1.some((t) => t.name === 'write'), 'turn1 must complete at least one expected write tool')
  assert.ok(tools1.every((t) => typeof t.id === 'string' && t.id.length > 0), 'turn1 message tools must include ids')
  const successes1 = assertCorrelatedToolEvents({ label: 'turn1', tools: tools1, events: events1, workdir, target })
  for (const tool of tools1.filter((t) => t.name === 'write')) {
    assert.equal(tool.input?.content, `MARKER=${t1}\n`, 'turn1 write input must carry the synthetic marker')
    assert.ok(eventToolResultText(successes1.get(tool.id)).length > 0, 'turn1 write tool must return a result')
  }

  const tools2 = toolCallsFromMessages(newMessages2)
  assert.ok(tools2.length > 0, 'turn2 must complete at least one expected read tool')
  assert.ok(tools2.every((t) => t.name === 'read'), `turn2 must only call the expected read tool and must not write; got ${tools2.map((t) => t.name).join(', ')}`)
  assert.ok(tools2.every((t) => typeof t.id === 'string' && t.id.length > 0), 'turn2 message tools must include ids')
  const successes2 = assertCorrelatedToolEvents({ label: 'turn2', tools: tools2, events: events2, workdir, target })
  assert.ok(
    tools2.some((t) => eventToolResultText(successes2.get(t.id)).includes(t1)),
    'turn2 read result must contain the synthetic marker',
  )

  const text1 = assistantTextFromMessages(messages1)
  assert.ok(text1.includes('TURN1_OK') && text1.includes(t1), `turn1 assistant text missing marker: ${text1}`)
  const text2 = assistantTextFromMessages(newMessages2)
  assert.ok(text2.includes('TURN2_OK') && text2.includes(t1) && text2.includes(t2), `turn2 assistant text missing markers: ${text2}`)

  for (const [label, events, token] of [['turn1', events1, t1], ['turn2', events2, t2]]) {
    const ended = events.find((e) => e.type === 'session.text.ended' && typeof e.data?.sessionID === 'string')
    assert.ok(ended, `${label} must contain session.text.ended for the session`)
    assert.equal(typeof ended.data.assistantMessageID, 'string', `${label} text.ended assistantMessageID`)
    assert.ok(Number.isInteger(ended.data.ordinal), `${label} text.ended ordinal`)
    assert.ok(String(ended.data.text ?? '').includes(token), `${label} text.ended must include the synthetic result marker`)
  }
}

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/native'
  const base = await createRunRoot(parent, { prefix: 'native-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const result = { steps: [], exit: {} }
  let server
  let stream
  let failed = false
  try {
    server = await startServer(base, env, { cwd: work, cleanup })
    const { request } = api(server)
    const info = await request('GET', '/api/info')
    result.serverInfo = { version: info.version, urls: info.urls, capabilities: info.capabilities }
    let target
    for (let i = 0; i < 40; i++) {
      const models = await request('GET', '/api/model?location[directory]=' + encodeURIComponent(work))
      const list = Array.isArray(models) ? models : models.data ?? models
      target = list.find((m) => m.providerID === TEST_MODEL.providerID && (m.id === TEST_MODEL.id || m.modelID === TEST_MODEL.id))
      if (target) break
      await sleep(250)
    }
    result.model = target ? {
      providerID: target.providerID, id: target.id, name: target.name,
      capabilities: target.capabilities, variants: target.variants, limit: target.limit, enabled: target.enabled,
      cost: target.cost, status: target.status, package: target.package,
    } : { missing: true }
    const agents = await request('GET', '/api/agent?location[directory]=' + encodeURIComponent(work))
    const agentList = Array.isArray(agents) ? agents : agents.data ?? []
    result.agents = agentList.map((a) => ({ id: a.id, mode: a.mode, hidden: a.hidden, permissions: a.permissions }))

    const created = await request('POST', '/api/session', {
      body: { location: { directory: work }, model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id } },
    })
    const session = created.data
    result.session = { id: session.id, agent: session.agent, model: session.model, location: session.location, title: session.title, time: session.time }
    if (session.model?.providerID !== TEST_MODEL.providerID || session.model?.id !== TEST_MODEL.id) {
      throw new Error(`session model not selected as authorized test model: ${JSON.stringify(session.model)}`)
    }

    stream = await openEvents(server)
    cleanup.add(() => stream.close())
    const t1 = 'T1-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const t2 = 'T2-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    result.tokens = { t1, t2 }
    const startIdx1 = stream.events.length
    const p1 = await request('POST', `/api/session/${session.id}/prompt`, {
      body: { text: `Use the write tool to create a file named probe-note.txt in the current working directory. The file must contain exactly one line: MARKER=${t1}\nThen reply with exactly this text and nothing else: TURN1_OK ${t1}` },
    })
    result.turn1PromptResponse = { dataKeys: Object.keys(p1.data ?? {}), inboxID: p1.data?.id, sessionID: p1.data?.sessionID }
    const done1 = await waitExecutionDone(server, stream, session.id, { afterIndex: startIdx1 })
    result.turn1Terminal = done1.event.type
    await sleep(250)
    result.turn1EventTypes = stream.events.slice(startIdx1).map((e) => e.ev.type)
    const msgs1 = await listMessages(server, session.id)
    result.turn1Messages = msgs1.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'user' ? { text: m.text } : {}), ...(m.type === 'assistant' ? { agent: m.agent, model: m.model, finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: c.type, id: c.id, name: c.name, status: c.state.status, input: c.state.input } : c.type === 'text' ? { type: c.type, text: c.text } : { type: c.type }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) }))

    const startIdx2 = stream.events.length
    const p2 = await request('POST', `/api/session/${session.id}/prompt`, {
      body: { text: `Use the read tool to read probe-note.txt in the current working directory. Then reply with exactly this text and nothing else: TURN2_OK <the marker value from the file> ${t2}` },
    })
    result.turn2PromptResponse = { inboxID: p2.data?.id }
    const done2 = await waitExecutionDone(server, stream, session.id, { afterIndex: startIdx2 })
    result.turn2Terminal = done2.event.type
    await sleep(250)
    result.turn2EventTypes = stream.events.slice(startIdx2).map((e) => e.ev.type)
    const msgs2 = await listMessages(server, session.id)
    result.turn2Messages = msgs2.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'user' ? { text: m.text } : {}), ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: c.type, id: c.id, name: c.name, status: c.state.status } : c.type === 'text' ? { type: c.type, text: c.text } : { type: c.type }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) }))
    result.file = await readFile(path.join(work, 'probe-note.txt'), 'utf8').catch((e) => ({ error: e.message }))
    const rawEvents1 = stream.events.slice(startIdx1, done1.index + 1).map((e) => e.ev)
    const rawEvents2 = stream.events.slice(startIdx2, done2.index + 1).map((e) => e.ev)
    validateNativeTwoTurn({
      t1, t2,
      terminal1: result.turn1Terminal,
      terminal2: result.turn2Terminal,
      messages1: msgs1,
      messages2: msgs2,
      events1: rawEvents1,
      events2: rawEvents2,
      file: result.file,
      workdir: work,
    })
    result.checks = { twoTurnsSucceeded: true, writeMarker: true, readMarker: true, toolsCompleted: true }

    const sess = await request('GET', `/api/session/${session.id}`)
    result.sessionAfter = { id: sess.data.id, agent: sess.data.agent, model: sess.data.model, outcome: sess.data.outcome, location: sess.data.location, parentID: sess.data.parentID }
    const listByDir = await request('GET', '/api/session?directory=' + encodeURIComponent(work))
    result.listByDir = listByDir.data.map((s) => s.id)
    const active = await request('GET', '/api/session/active')
    result.activeAfter = active.data

    // Durable session log
    async function readLog(after) {
      const res = await fetch(server.url + `/api/experimental/session/${session.id}/log?after=${after}`, { headers: { Authorization: server.auth } })
      if (!res.ok) throw new Error(`log HTTP ${res.status} ${await res.text()}`)
      const txt = await res.text()
      const items = txt.split('\n\n').filter((f) => f.startsWith('data: ')).map((f) => JSON.parse(f.slice(6)))
      return items
    }
    const log0 = await readLog(0)
    const synced = log0.find((i) => i.type === 'log.synced')
    result.log = { count: log0.length, lastSeq: synced?.seq, types: log0.map((i) => i.type), sample: log0.slice(0, 4).map((i) => ({ type: i.type, seq: i.seq, sessionID: i.data?.sessionID, aggregateID: i.aggregateID })) }
    const after = synced?.seq ?? 0
    const logAfter = await readLog(after)
    result.logAfter = { after, count: logAfter.length, types: logAfter.map((i) => i.type), lastSeq: logAfter.find((i) => i.type === 'log.synced')?.seq }

    result.eventsDetail = stream.events.map((e) => summarizeEvent(e.ev))
    await dumpJson(path.join(base, 'events-raw.json'), stream.events.map((e) => ({ at: e.at, ev: e.ev })))
  } catch (e) {
    failed = true
    result.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 5) }
    if (server) result.logs = server.logs()
  } finally {
    if (stream) await stream.close().catch(() => {})
    if (server) result.exit.normalStop = await server.stop('SIGTERM')
    await cleanup.run()
    cleanup.dispose()
    const extra = server?.redactions?.() ?? []
    const replacements = probeReplacements({ work, base, extra })
    const safe = redact(result, replacements)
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
