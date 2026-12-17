import { mkdir } from 'node:fs/promises'
import path from 'node:path'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, startServer, api, openEvents, waitExecutionDone, writeResult,
  listMessages, redact, sleep, createCleanup, probeReplacements, TEST_MODEL,
} from './lib.mjs'

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/restart'
  const base = await createRunRoot(parent, { prefix: 'restart-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const out = { steps: {}, exit: {} }
  let server
  let stream
  let failed = false
  async function readLog(target, sid, after = 0) {
    const res = await fetch(target.url + `/api/experimental/session/${sid}/log?after=${after}`, { headers: { Authorization: target.auth } })
    const text = await res.text()
    return { status: res.status, items: text.split('\n\n').filter((f) => f.startsWith('data: ')).map((f) => JSON.parse(f.slice(6))).map((i) => ({ type: i.type, seq: i.seq, aggregateID: i.aggregateID })) }
  }
  try {
    server = await startServer(base, env, { cwd: work, cleanup })
    const { request } = api(server)
    stream = await openEvents(server)
    cleanup.add(() => stream.close())
    const created = await request('POST', '/api/session', { body: { location: { directory: work }, model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id } } })
    if (created.data?.model?.providerID !== TEST_MODEL.providerID || created.data?.model?.id !== TEST_MODEL.id) {
      throw new Error(`session model not selected as authorized test model: ${JSON.stringify(created.data?.model)}`)
    }
    const sid = created.data.id
    const t1 = 'R1-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    {
      const start = stream.events.length
      await request('POST', `/api/session/${sid}/prompt`, { body: { text: `Reply with exactly: TURN1 ${t1}` } })
      const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
      await sleep(150)
      out.steps.turn1 = { sid, token: t1, terminal: done.event.type, messages: (await listMessages(server, sid)).map((m) => ({ id: m.id, type: m.type })) }
    }
    const t2 = 'R2-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    let beforeKill
    {
      const start = stream.events.length
      await request('POST', `/api/session/${sid}/prompt`, { body: { text: `Use the shell tool to run: sleep 6\nAfter it finishes, reply exactly: RESTART_DONE ${t2}` } })
      const called = await stream.waitFor((ev) => ev.type === 'session.tool.called' && ev.data?.sessionID === sid, 120000, 'tool.called before kill')
      await sleep(300)
      beforeKill = stream.events.slice(start).filter((e) => e.ev.data?.sessionID === sid).map((e) => e.ev.type)
      out.steps.turn2BeforeKill = { sid, token: t2, toolCallId: called.ev.data.id, token2: t2, events: beforeKill, active: (await request('GET', '/api/session/active')).data }
    }
    const killedAt = Date.now()
    const killResult = await server.stop('SIGKILL')
    await stream.close().catch(() => {})
    out.steps.kill = { signal: 'SIGKILL', result: killResult, sessionID: sid }

    server = await startServer(base, env, { cwd: work, cleanup })
    const { request: r2 } = api(server)
    stream = await openEvents(server)
    cleanup.add(() => stream.close())
    await sleep(1200)
    const info = (await r2('GET', `/api/session/${sid}`)).data
    const active = (await r2('GET', '/api/session/active')).data
    const msgs = await listMessages(server, sid)
    out.steps.afterRestart = {
      secondsSinceKill: Math.round((Date.now() - killedAt) / 100) / 10,
      session: { id: info.id, outcome: info.outcome, time: info.time },
      active,
      eventsAfterRestart: stream.events.filter((e) => e.ev.type !== 'server.connected').map((e) => e.ev.type),
      messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'user' ? { text: m.text } : {}), ...(m.type === 'synthetic' ? { text: m.text, description: m.description, metadata: m.metadata } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      log: await readLog(server, sid, 0),
    }
    // wait longer to see if shell finish or auto-resume occurs
    await sleep(5000)
    const info2 = (await r2('GET', `/api/session/${sid}`)).data
    const msgs2 = await listMessages(server, sid)
    out.steps.afterRestart5s = {
      outcome: info2.outcome,
      active: (await r2('GET', '/api/session/active')).data,
      events: stream.events.filter((e) => e.ev.type !== 'server.connected').map((e) => e.ev.type),
      messageTypes: msgs2.map((m) => m.type),
      lastAssistantText: msgs2.filter((m) => m.type === 'assistant').flatMap((m) => m.content.filter((c) => c.type === 'text').map((c) => c.text)).slice(-2),
    }
    // try new prompt on same session after restart
    const t3 = 'R3-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const start3 = stream.events.length
    try {
      await r2('POST', `/api/session/${sid}/prompt`, { body: { text: `Reply exactly: AFTER_RESTART ${t3}` } })
      const done3 = await waitExecutionDone(server, stream, sid, { afterIndex: start3, timeoutMs: 45000 })
      await sleep(200)
      const msgs3 = await listMessages(server, sid)
      out.steps.turn3AfterRestart = {
        terminal: done3.event.type,
        lastTexts: msgs3.filter((m) => m.type === 'assistant').flatMap((m) => m.content.filter((c) => c.type === 'text').map((c) => c.text)).slice(-2),
        messageTypes: msgs3.map((m) => m.type),
      }
    } catch (e) {
      out.steps.turn3AfterRestart = { error: e.message, session: (await r2('GET', `/api/session/${sid}`)).data, active: (await r2('GET', '/api/session/active')).data }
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
    console.log(JSON.stringify(safe, null, 2))
    if (failed) process.exitCode = 1
  }
}

main().catch((e) => {
  console.error('[probe] fatal:', e?.message ?? e)
  process.exitCode = 1
})
