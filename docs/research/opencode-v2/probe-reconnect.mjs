import { mkdir } from 'node:fs/promises'
import path from 'node:path'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, startServer, api, openEvents, writeResult, listMessages, redact, sleep,
  createCleanup, probeReplacements, TEST_MODEL,
} from './lib.mjs'

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/reconnect'
  const base = await createRunRoot(parent, { prefix: 'reconnect-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const out = { tests: {}, exit: {} }
  let server
  const streams = []
  let failed = false
  try {
    server = await startServer(base, env, { cwd: work, cleanup })
    const { request } = api(server)
    const created = await request('POST', '/api/session', { body: { location: { directory: work }, model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id } } })
    if (created.data?.model?.providerID !== TEST_MODEL.providerID || created.data?.model?.id !== TEST_MODEL.id) {
      throw new Error(`session model not selected as authorized test model: ${JSON.stringify(created.data?.model)}`)
    }
    const sid = created.data.id
    const token = 'DISC-' + crypto.randomBytes(4).toString('hex').toUpperCase()
    const s1 = await openEvents(server)
    streams.push(s1)
    cleanup.add(() => s1.close())
    const i1 = s1.events.length
    await request('POST', `/api/session/${sid}/prompt`, { body: { text: `You must use the shell tool to run the command: sleep 5\nAfter it finishes, reply exactly: DISCONNECT_RECOVERED ${token}` } })
    await s1.waitFor((ev) => ev.type === 'session.tool.called' && ev.data?.sessionID === sid, 120000, 'tool.called')
    await sleep(300)
    const beforeClose = s1.events.slice(i1).filter((e) => e.ev.data?.sessionID === sid).map((e) => e.ev.type)
    await s1.close()
    // wait until idle while disconnected
    const deadline = Date.now() + 60000
    let info
    while (Date.now() < deadline) {
      info = (await request('GET', `/api/session/${sid}`)).data
      if (info.outcome) break
      await sleep(250)
    }
    const infoWhileDisconnected = { outcome: info.outcome, timeUpdated: info.time.updated, timeIdle: info.time.idle }
    const s2 = await openEvents(server)
    streams.push(s2)
    cleanup.add(() => s2.close())
    await sleep(1500)
    const afterReconnect = s2.events.filter((e) => e.ev.type !== 'server.connected').map((e) => e.ev.type)
    const msgs = await listMessages(server, sid)
    // log endpoint
    const resLog = await fetch(server.url + `/api/experimental/session/${sid}/log?after=0`, { headers: { Authorization: server.auth } })
    const logText = await resLog.text()
    const logItems = logText.split('\n\n').filter((f) => f.startsWith('data: ')).map((f) => JSON.parse(f.slice(6)))
    out.tests.disconnect = {
      sessionID: sid, token,
      eventsBeforeClose: beforeClose,
      infoWhileDisconnected,
      eventsAfterReconnect: afterReconnect,
      recoveredText: msgs.filter((m) => m.type === 'assistant').flatMap((m) => m.content.filter((c) => c.type === 'text').map((c) => c.text)),
      messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      logEndpoint: { status: resLog.status, items: logItems.map((i) => ({ type: i.type, seq: i.seq, aggregateID: i.aggregateID })) },
      sessionAfter: { id: info.id, outcome: info.outcome, model: info.model, location: info.location },
    }
    await s2.close()
  } catch (e) {
    failed = true
    out.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 5) }
    if (server) out.logs = server.logs()
  } finally {
    for (const s of streams) await s.close().catch(() => {})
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
