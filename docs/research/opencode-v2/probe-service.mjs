import { spawnSync } from 'node:child_process'
import net from 'node:net'
import { existsSync } from 'node:fs'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import path from 'node:path'
import crypto from 'node:crypto'
import {
  createRunRoot, createEnv, api, openEvents, waitExecutionDone, sleep, listMessages, writeResult, redact,
  createCleanup, probeReplacements, opencodeBin, writeProcessLog, TEST_MODEL,
} from './lib.mjs'

async function main() {
  const cleanup = createCleanup()
  const parent = process.argv[2] ?? '.scratch/opencode-v2/service'
  const base = await createRunRoot(parent, { prefix: 'service-' })
  const work = path.join(base, 'work')
  await mkdir(work, { recursive: true })
  console.error(`[probe] runRoot=${base}`)
  const env = createEnv(base)
  await mkdir(path.join(base, 'config', 'opencode'), { recursive: true })
  // pick a free port
  const port = await new Promise((resolve) => { const s = net.createServer(); s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)) }) }).catch(() => null)
  const portNum = port ?? 47321
  await writeFile(path.join(base, 'config', 'opencode', 'service.json'), JSON.stringify({ port: portNum }) + '\n')
  const registrationPath = path.join(base, 'state', 'opencode', 'service.json')
  function run(args) {
    const r = spawnSync(opencodeBin(), args, { cwd: work, env, encoding: 'utf8', timeout: 60000 })
    writeProcessLog(base, `cli ${args.join(' ')} status=${r.status} signal=${r.signal}`)
    return r
  }
  let serviceStarted = false
  let serviceStopAttempted = false
  function stopOwnService() {
    if (!serviceStarted || serviceStopAttempted) return { skipped: true }
    serviceStopAttempted = true
    const stop = run(['service', 'stop'])
    if (stop.stderr) process.stderr.write(redact(String(stop.stderr).slice(0, 300), probeReplacements({ work, base })) + '\n')
    return stop
  }
  cleanup.add(async () => { stopOwnService() })
  const out = { steps: {} }
  let reg
  let failed = false
  async function registration() {
    const d = JSON.parse(await readFile(registrationPath, 'utf8'))
    if (typeof d.url !== 'string' || !d.url.startsWith('http://127.0.0.1:')) {
      throw new Error('isolated service registration did not expose a loopback URL')
    }
    writeProcessLog(base, `service pid=${d.pid} registered`)
    return { url: d.url, pid: d.pid, version: d.version, id: d.id, auth: 'Basic ' + Buffer.from('opencode:' + d.password).toString('base64') }
  }
  async function readLog(server, sid, after = 0) {
    const res = await fetch(server.url + `/api/experimental/session/${sid}/log?after=${after}`, { headers: { Authorization: server.auth } })
    const text = await res.text()
    return text.split('\n\n').filter((f) => f.startsWith('data: ')).map((f) => JSON.parse(f.slice(6))).map((i) => ({ type: i.type, seq: i.seq }))
  }
  try {
    if (existsSync(registrationPath)) throw new Error('fresh probe root already contains a service registration')
    const start = run(['service', 'start'])
    out.steps.serviceStart = { status: start.status, url: start.stdout.trim(), stderr: start.stderr.slice(0, 300) }
    if (start.status !== 0) throw new Error(`service start failed with status ${start.status}`)
    serviceStarted = true
    reg = await registration()
    const server = { url: reg.url, auth: reg.auth }
    const req = api(server)
    const info = await req.request('GET', '/api/info')
    out.steps.info = { version: info.version, pid: info.pid, urls: info.urls }
    const created = await req.request('POST', '/api/session', { body: { location: { directory: work }, model: { providerID: TEST_MODEL.providerID, id: TEST_MODEL.id } } })
    if (created.data?.model?.providerID !== TEST_MODEL.providerID || created.data?.model?.id !== TEST_MODEL.id) {
      throw new Error(`session model not selected as authorized test model: ${JSON.stringify(created.data?.model)}`)
    }
    const sid = created.data.id
    // turn 1 complete
    {
      const stream = await openEvents(server)
      cleanup.add(() => stream.close())
      try {
        const s = stream.events.length
        await req.request('POST', `/api/session/${sid}/prompt`, { body: { text: 'Reply exactly: BEFORE_KILL ' + crypto.randomBytes(3).toString('hex') } })
        const done = await waitExecutionDone(server, stream, sid, { afterIndex: s })
        await sleep(100)
        out.steps.turn1 = { terminal: done.event.type, messages: (await listMessages(server, sid)).map((m) => m.type) }
        // start turn2 long tool and kill service mid-turn
        const token2 = 'KILL2-' + crypto.randomBytes(3).toString('hex')
        const s2 = stream.events.length
        await req.request('POST', `/api/session/${sid}/prompt`, { body: { text: `Use the shell tool to run: sleep 8\nAfter it finishes reply exactly: AFTER_RESTART ${token2}` } })
        await stream.waitFor((ev) => ev.type === 'session.tool.called' && ev.data?.sessionID === sid, 120000, 'tool.called')
        await sleep(300)
        out.steps.beforeKill = { token2, active: (await req.request('GET', '/api/session/active')).data, events: stream.events.slice(s2).filter((e) => e.ev.data?.sessionID === sid).map((e) => e.ev.type) }
        if (!Number.isInteger(reg.pid) || reg.pid <= 1 || reg.pid === process.pid) {
          throw new Error(`refusing to signal invalid service pid: ${reg.pid}`)
        }
        writeProcessLog(base, `kill-service pid=${reg.pid}`)
        process.kill(reg.pid, 'SIGKILL')
      } finally {
        await stream.close().catch(() => {})
      }
    }
    await sleep(500)
    // restart managed service
    const start2 = run(['service', 'start'])
    out.steps.serviceRestart = { status: start2.status, url: start2.stdout.trim(), stderr: start2.stderr.slice(0, 300) }
    if (start2.status !== 0) throw new Error(`service restart failed with status ${start2.status}`)
    reg = await registration()
    const server2 = { url: reg.url, auth: reg.auth }
    const req2 = api(server2)
    const stream2 = await openEvents(server2)
    cleanup.add(() => stream2.close())
    const t0 = Date.now()
    let info2, msgs
    const deadline = Date.now() + 45000
    while (Date.now() < deadline) {
      info2 = (await req2.request('GET', `/api/session/${sid}`)).data
      msgs = await listMessages(server2, sid)
      const idleCount = msgs.filter((m) => m.type === 'idle').length
      if (idleCount >= 2) break
      await sleep(300)
    }
    await sleep(800)
    msgs = await listMessages(server2, sid)
    out.steps.afterRestart = {
      seconds: Math.round((Date.now() - t0) / 100) / 10,
      session: { outcome: info2.outcome, active: (await req2.request('GET', '/api/session/active')).data },
      events: stream2.events.filter((e) => e.ev.type !== 'server.connected').map((e) => e.ev.type),
      messages: msgs.map((m) => ({ id: m.id, type: m.type, ...(m.type === 'user' ? { text: m.text } : {}), ...(m.type === 'synthetic' ? { text: m.text, description: m.description, metadata: m.metadata } : {}), ...(m.type === 'assistant' ? { finish: m.finish, content: m.content.map((c) => c.type === 'tool' ? { type: 'tool', id: c.id, name: c.name, status: c.state.status } : { type: c.type, text: c.type === 'text' ? c.text : undefined }) } : {}), ...(m.type === 'idle' ? { outcome: m.outcome } : {}) })),
      log: await readLog(server2, sid, 0),
    }
    await stream2.close().catch(() => {})
    const stop = stopOwnService()
    out.steps.serviceStop = { status: stop.status, stderr: stop.stderr?.slice(0, 200) ?? '' }
    if (stop.status !== 0) failed = true
  } catch (e) {
    failed = true
    out.error = { message: e.message, stack: e.stack?.split('\n').slice(0, 6) }
    const stop = stopOwnService()
    if (stop && !stop.skipped) out.cleanup = { status: stop.status }
  } finally {
    await cleanup.run()
    cleanup.dispose()
    const urls = new Set([
      out.steps?.serviceStart?.url,
      ...(out.steps?.info?.urls ?? []),
      out.steps?.serviceRestart?.url,
    ].filter(Boolean))
    const extra = [
      ...Array.from(urls, (u) => [u, 'http://127.0.0.1:<port>']),
      ...(out.steps?.serviceStart?.url ? [[out.steps.serviceStart.url, 'http://127.0.0.1:<port>']] : []),
    ]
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
