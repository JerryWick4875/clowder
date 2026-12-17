import { mkdir, writeFile } from 'node:fs/promises'
import path from 'node:path'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, startServer, api, openEvents, waitExecutionDone, writeResult,
  listMessages, redact, sleep, createCleanup, probeReplacements, TEST_MODEL,
  createReadOncePolicy, evaluateNativeReadPermission, findNativeToolOrder,
} from './lib.mjs'

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/controls'
  const base = await createRunRoot(parent, { prefix: 'controls-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  const marker = 'MARK-' + crypto.randomBytes(4).toString('hex').toUpperCase()
  await writeFile(path.join(work, 'probe-note.txt'), `MARKER=${marker}\n`)
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const out = { marker, tests: {}, exit: {} }
  let server
  let stream
  let failed = false
  try {
    server = await startServer(base, env, { cwd: work, cleanup })
    const { request } = api(server)
    stream = await openEvents(server)
    cleanup.add(() => stream.close())

    async function createSession(extra = {}) {
      const r = await request('POST', '/api/session', {
        body: {
          location: { directory: work },
          model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id },
          ...extra,
        },
      })
      if (r.data?.model?.providerID !== TEST_MODEL.providerID || r.data?.model?.id !== TEST_MODEL.id) {
        throw new Error(`session model not selected as authorized test model: ${JSON.stringify(r.data?.model)}`)
      }
      return r.data
    }
    async function prompt(sid, text) {
      const r = await request('POST', `/api/session/${sid}/prompt`, { body: { text } })
      return r.data
    }
    function evsFor(sid, from = 0, to = Infinity) {
      return stream.events.slice(from, to).filter((e) => {
        const ev = e.ev
        const id = ev.data?.sessionID ?? ev.data?.form?.sessionID
        return id === sid || (ev.type === 'permission.asked' && ev.data?.sessionID === sid)
      }).map((e) => e.ev)
    }
    function detail(ev) {
      if (ev.type === 'session.tool.input.started') return { type: ev.type, id: ev.data.id, name: ev.data.name, assistantMessageID: ev.data.assistantMessageID }
      if (ev.type === 'session.tool.called') return { type: ev.type, id: ev.data.id, assistantMessageID: ev.data.assistantMessageID, inputKeys: Object.keys(ev.data.input ?? {}), executed: ev.data.executed }
      if (ev.type === 'session.tool.success' || ev.type === 'session.tool.failed') return { type: ev.type, id: ev.data.id, assistantMessageID: ev.data.assistantMessageID }
      if (ev.type === 'permission.asked') return { type: ev.type, id: ev.data.id, sessionID: ev.data.sessionID, action: ev.data.action, resources: ev.data.resources?.map((r) => path.basename(r)), save: ev.data.save, source: ev.data.source, metadataKeys: Object.keys(ev.data.metadata ?? {}) }
      if (ev.type === 'permission.replied') return { type: ev.type, sessionID: ev.data.sessionID, requestID: ev.data.requestID, reply: ev.data.reply }
      if (ev.type === 'form.created') return { type: ev.type, id: ev.data.form.id, sessionID: ev.data.form.sessionID, title: ev.data.form.title, metadata: ev.data.form.metadata, fields: ev.data.form.fields.map((f) => ({ key: f.key, type: f.type, title: f.title, description: f.description, options: f.options?.map((o) => o.label), custom: f.custom })) }
      if (ev.type === 'form.replied' || ev.type === 'form.cancelled') return { type: ev.type, ...ev.data }
      if (ev.type === 'session.text.started' || ev.type === 'session.text.ended') return { type: ev.type, assistantMessageID: ev.data.assistantMessageID, ordinal: ev.data.ordinal, text: ev.data.text }
      if (ev.type === 'session.text.delta') return { type: ev.type, assistantMessageID: ev.data.assistantMessageID, ordinal: ev.data.ordinal, delta: ev.data.delta }
      if (ev.type === 'session.execution.started' || ev.type === 'session.execution.succeeded' || ev.type === 'session.execution.failed' || ev.type === 'session.execution.interrupted') return { type: ev.type, sessionID: ev.data.sessionID, reason: ev.data.reason, error: ev.data.error }
      return { type: ev.type, sessionID: ev.data?.sessionID }
    }
    function assertRecord(record, decision, reasons) {
      if (record.decision !== decision || JSON.stringify(record.reasons) !== JSON.stringify(reasons)) {
        throw new Error(`permission policy mismatch: ${JSON.stringify(record)}`)
      }
    }

    // wait for model catalog
    let models = []
    for (let i = 0; i < 40; i++) {
      const r = await request('GET', '/api/model?location[directory]=' + encodeURIComponent(work))
      models = r.data ?? r
      if (models.length > 0) break
      await sleep(250)
    }
    const target = models.find((m) => m.providerID === TEST_MODEL.providerID && m.id === TEST_MODEL.id)
    out.model = target ? { id: target.id, providerID: target.providerID, capabilities: target.capabilities, variants: target.variants, limit: target.limit, cost: target.cost } : { missing: true, count: models.length }
    // find integration after plugin load
    for (let i = 0; i < 20; i++) {
      const r = await request('GET', '/api/integration?location[directory]=' + encodeURIComponent(work))
      const list = r.data ?? r
      if (list.length > 0) {
        out.integrations = list.map((x) => ({ id: x.id, name: x.name, connections: x.connections?.map((c) => ({ type: c.type, name: c.name, label: c.label })), methodTypes: x.methods?.map((m) => m.type) }))
        break
      }
      await sleep(300)
    }

    // ---- Test approval: reject (session permissions ask for read) ----
    {
      const sid = (await createSession({ permissions: [{ action: 'read', resource: '*', effect: 'ask' }] })).id
      const start = stream.events.length
      const p = await prompt(sid, 'You must use the read tool to read the file probe-note.txt in the current working directory. It is a synthetic test file, not a secret. After reading, reply exactly: READ_OK <file contents>')
      const hit = await stream.waitFor((ev) => ev.type === 'permission.asked' && ev.data?.sessionID === sid, 120000, 'permission.asked reject')
      const rid = hit.ev.data.id
      const liveList = await request('GET', `/api/session/${sid}/permission`)
      const liveGet = await request('GET', `/api/session/${sid}/permission/${rid}`)
      const pending = { listCount: liveList.data.length, action: liveGet.data.action, resourceBase: liveGet.data.resources?.map((r) => path.basename(r)), source: liveGet.data.source, metadata: liveGet.data.metadata }
      const ordering = findNativeToolOrder(stream.events, hit.ev.data.source?.id)
      const policy = createReadOncePolicy({ sessionId: sid, workdir: work, target: 'probe-note.txt', allow: false })
      const record = evaluateNativeReadPermission({ request: hit.ev.data, toolName: ordering.toolName, policy })
      await request('POST', `/api/session/${sid}/permission/${rid}/reply`, { body: { decision: 'reject', message: 'Probe denied this read; continue without reading the file.' } })
      const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
      await sleep(200)
      const msgs = await listMessages(server, sid)
      const after = await request('GET', `/api/session/${sid}/permission`)
      assertRecord(record, 'reject', ['policy-reject'])
      if (!ordering.calledBeforeAsked) throw new Error(`expected tool.called before permission.asked: ${JSON.stringify(ordering)}`)
      out.tests.approvalReject = {
        sessionID: sid,
        promptInboxID: p.id,
        permissionRequest: { id: rid, action: hit.ev.data.action, resourcesBase: hit.ev.data.resources?.map((r) => path.basename(r)), metadataKeys: Object.keys(hit.ev.data.metadata ?? {}) },
        pending,
        permissionPolicy: policy.records,
        ordering,
        terminal: done.event.type,
        events: evsFor(sid, start).map(detail),
        messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status, error: c.state.error?.type ?? c.state.error?.message } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'user' ? { text: m.text } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
        pendingAfter: after.data.length,
      }
    }

    // ---- Test approval: allow once ----
    {
      const sid = (await createSession({ permissions: [{ action: 'read', resource: '*', effect: 'ask' }] })).id
      const start = stream.events.length
      const p = await prompt(sid, 'You must use the read tool to read the file probe-note.txt in the current working directory. It is a synthetic test file, not a secret. After reading, reply exactly: READ_OK <file contents>')
      const hit = await stream.waitFor((ev) => ev.type === 'permission.asked' && ev.data?.sessionID === sid, 120000, 'permission.asked allow')
      const rid = hit.ev.data.id
      const ordering = findNativeToolOrder(stream.events, hit.ev.data.source?.id)
      const policy = createReadOncePolicy({ sessionId: sid, workdir: work, target: 'probe-note.txt', allow: true })
      const record = evaluateNativeReadPermission({ request: hit.ev.data, toolName: ordering.toolName, policy })
      const reply = record.decision === 'once'
        ? { decision: 'once' }
        : { decision: 'reject', message: 'Probe policy rejected an unexpected permission request.' }
      await request('POST', `/api/session/${sid}/permission/${rid}/reply`, { body: reply })
      if (record.decision !== 'once') throw new Error(`permission policy did not allow exact read once: ${JSON.stringify(record)}`)
      const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
      await sleep(200)
      const msgs = await listMessages(server, sid)
      assertRecord(record, 'once', [])
      if (!policy.approved || policy.records.filter((r) => r.decision === 'once').length !== 1) {
        throw new Error(`expected exactly one once approval: ${JSON.stringify(policy.records)}`)
      }
      if (!ordering.calledBeforeAsked) throw new Error(`expected tool.called before permission.asked: ${JSON.stringify(ordering)}`)
      out.tests.approvalAllow = {
        sessionID: sid,
        permissionRequest: { id: rid, action: hit.ev.data.action, resourcesBase: hit.ev.data.resources?.map((r) => path.basename(r)), save: hit.ev.data.save },
        permissionPolicy: policy.records,
        ordering,
        terminal: done.event.type,
        events: evsFor(sid, start).map(detail),
        messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status, contentText: c.state.status === 'completed' ? c.state.content?.find((x) => x.type === 'text')?.text : undefined } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      }
    }

    // ---- Test question tool: reply ----
    {
      const sid = (await createSession()).id
      const start = stream.events.length
      await prompt(sid, 'You must call the question tool exactly once with one question: header "Color", question "Pick a color", options with labels "red" and "blue", multiple false. Do not answer it yourself. Wait for the user answer, then reply exactly: QUESTION_OK <chosen label>.')
      const hit = await stream.waitFor((ev) => ev.type === 'form.created' && ev.data?.form?.sessionID === sid, 120000, 'form.created')
      const form = hit.ev.data.form
      const list = await request('GET', `/api/session/${sid}/form`)
      const got = await request('GET', `/api/session/${sid}/form/${form.id}`)
      await request('POST', `/api/session/${sid}/form/${form.id}/reply`, { body: { answer: { q0: 'blue' } } })
      const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
      await sleep(200)
      const msgs = await listMessages(server, sid)
      out.tests.questionReply = {
        sessionID: sid,
        form: detail(hit.ev),
        pendingListCount: list.data.length,
        stateWhilePending: got.data.state,
        terminal: done.event.type,
        events: evsFor(sid, start).map(detail),
        messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', name: c.name, status: c.state.status, metadata: c.state.metadata } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      }

      // cancel path in same session
      const start2 = stream.events.length
      await prompt(sid, 'You must call the question tool exactly once with one question: header "Color", question "Pick a color", options with labels "red" and "blue", multiple false. Do not answer it yourself. Wait for the user answer, then reply exactly: QUESTION_OK <chosen label>.')
      const hit2 = await stream.waitFor((ev) => ev.type === 'form.created' && ev.data?.form?.sessionID === sid && ev.data.form.id !== form.id, 120000, 'second form.created')
      const form2 = hit2.ev.data.form
      await request('DELETE', `/api/session/${sid}/form/${form2.id}?message=` + encodeURIComponent('Probe cancelled the question; continue without an answer.'))
      const done2 = await waitExecutionDone(server, stream, sid, { afterIndex: start2 })
      await sleep(200)
      const msgs2 = await listMessages(server, sid)
      out.tests.questionCancel = {
        formID: form2.id,
        terminal: done2.event.type,
        events: evsFor(sid, start2).map(detail),
        lastMessages: msgs2.slice(-3).map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', name: c.name, status: c.state.status } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      }
    }

    // ---- Test interrupt ----
    {
      const sid = (await createSession()).id
      const start = stream.events.length
      await prompt(sid, 'You must use the shell tool to run the command: sleep 25\nWait for the command to finish, then reply exactly: SLEEP_DONE')
      const called = await stream.waitFor((ev) => ev.type === 'session.tool.called' && ev.data?.sessionID === sid, 120000, 'shell tool.called')
      await sleep(500)
      const interruptRes = await request('POST', `/api/session/${sid}/interrupt`)
      const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
      await sleep(300)
      const msgs = await listMessages(server, sid)
      const idleInterrupt = await request('POST', `/api/session/${sid}/interrupt`)
      out.tests.interrupt = {
        sessionID: sid,
        interruptResponse: interruptRes,
        idleInterruptResponse: idleInterrupt,
        terminal: done.event.type,
        terminalReason: done.event.data?.reason,
        events: evsFor(sid, start).map(detail),
        messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status, error: c.state.error?.type ?? c.state.error?.message } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      }
    }

    // ---- Directory filter ----
    {
      const other = path.join(base, 'other')
      await mkdir(other, { recursive: true })
      const byWork = await request('GET', '/api/session?directory=' + encodeURIComponent(work))
      const byOther = await request('GET', '/api/session?directory=' + encodeURIComponent(other))
      out.tests.directory = { byWorkCount: byWork.data.length, byOtherCount: byOther.data.length, allInWork: byWork.data.every((s) => s.location?.directory === work) }
    }
  } catch (e) {
    failed = true
    out.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 6) }
    if (server) out.logs = server.logs()
  } finally {
    if (stream) await stream.close().catch(() => {})
    if (server) out.exit.stop = await server.stop('SIGTERM')
    await cleanup.run()
    cleanup.dispose()
    const extra = server?.redactions?.() ?? []
    const replacements = probeReplacements({ work, base, extra })
    const safe = redact(out, replacements)
    const write = await writeResult(path.join(base, 'result.json'), safe, replacements)
    if (!write.ok) {
      failed = true
      safe.writeError = write.message
      console.error('[probe] failed to write result.json:', write.message)
    }
    if (stream) {
      const eventsWrite = await writeResult(path.join(base, 'events-raw.json'), stream.events.map((e) => e.ev), replacements)
      if (!eventsWrite.ok) {
        failed = true
        safe.eventsWriteError = eventsWrite.message
        console.error('[probe] failed to write events-raw.json:', eventsWrite.message)
      }
    }
    console.log(JSON.stringify(safe, null, 2))
    if (failed) process.exitCode = 1
  }
}

main().catch((e) => {
  console.error('[probe] fatal:', e?.message ?? e)
  process.exitCode = 1
})
