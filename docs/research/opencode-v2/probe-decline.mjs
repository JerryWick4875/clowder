import { mkdir, writeFile } from 'node:fs/promises'
import path from 'node:path'
import {
  createRunRoot, createEnv, startServer, api, openEvents, waitExecutionDone, sleep,
  listMessages, writeResult, redact, createCleanup, probeReplacements, TEST_MODEL,
  createReadOncePolicy, evaluateNativeReadPermission, findNativeToolOrder,
} from './lib.mjs'

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/decline'
  const base = await createRunRoot(parent, { prefix: 'decline-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  await writeFile(path.join(work, 'probe-note.txt'), 'MARKER=SIMPLE\n')
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  const out = {}
  let server
  let stream
  let failed = false
  try {
    server = await startServer(base, env, { cwd: work, cleanup })
    const { request } = api(server)
    stream = await openEvents(server)
    cleanup.add(() => stream.close())
    const created = await request('POST', '/api/session', {
      body: {
        location: { directory: work },
        model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id },
        permissions: [{ action: 'read', resource: '*', effect: 'ask' }],
      },
    })
    if (created.data?.model?.providerID !== TEST_MODEL.providerID || created.data?.model?.id !== TEST_MODEL.id) {
      throw new Error(`session model not selected as authorized test model: ${JSON.stringify(created.data?.model)}`)
    }
    const sid = created.data.id
    const start = stream.events.length
    await request('POST', `/api/session/${sid}/prompt`, { body: { text: 'You must use the read tool to read probe-note.txt in the current working directory. Then reply exactly: READ_OK <contents>' } })
    const hit = await stream.waitFor((ev) => ev.type === 'permission.asked' && ev.data?.sessionID === sid, 120000, 'permission')
    const ordering = findNativeToolOrder(stream.events, hit.ev.data.source?.id)
    const policy = createReadOncePolicy({ sessionId: sid, workdir: work, target: 'probe-note.txt', allow: false })
    const record = evaluateNativeReadPermission({ request: hit.ev.data, toolName: ordering.toolName, policy })
    await request('POST', `/api/session/${sid}/permission/${hit.ev.data.id}/reply`, { body: { decision: 'reject' } })
    if (record.decision !== 'reject' || JSON.stringify(record.reasons) !== JSON.stringify(['policy-reject'])) {
      throw new Error(`unexpected permission request: ${JSON.stringify(record)}`)
    }
    if (!ordering.calledBeforeAsked) throw new Error(`expected tool.called before permission.asked: ${JSON.stringify(ordering)}`)
    const done = await waitExecutionDone(server, stream, sid, { afterIndex: start })
    await sleep(200)
    const msgs = await listMessages(server, sid)
    out.result = {
      sessionID: sid,
      permissionPolicy: policy.records,
      ordering,
      terminal: done.event.type,
      terminalReason: done.event.data?.reason,
      events: stream.events.slice(start).filter((e) => (e.ev.data?.sessionID) === sid && e.ev.type !== 'session.reasoning.delta').map((e) => ({ type: e.ev.type, ...(e.ev.type === 'permission.asked' ? { id: e.ev.data.id, action: e.ev.data.action } : {}), ...(e.ev.type === 'permission.replied' ? { reply: e.ev.data.reply } : {}), ...(['session.execution.interrupted','session.execution.failed','session.execution.succeeded','session.step.failed'].includes(e.ev.type) ? { reason: e.ev.data.reason, error: e.ev.data.error } : {}) })),
      messages: msgs.map((m) => ({ type: m.type, ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', name: c.name, status: c.state.status, error: c.state.error?.type ?? c.state.error?.message } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
    }
  } catch (e) {
    failed = true
    out.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 6) }
    if (server) out.logs = server.logs()
  } finally {
    if (stream) await stream.close().catch(() => {})
    if (server) out.stop = await server.stop('SIGTERM')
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
