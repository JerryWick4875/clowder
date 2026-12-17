// Normalized demo records. No tool or shell is invoked.
const simCall = (tool, input, output, ms = null, stats = null) => ({
  kind: 'tool',
  tool,
  input,
  output,
  ms,
  stats
})
function measurements() {
  return simCall('network.latency', { nodes: ['东京 01', '香港 02', '新加坡 01'] }, netOutput, 1280)
}
function researchCalls() {
  const data = [
    ['session.md', '断开浏览器后，已保存的会话可重新打开。'],
    ['permission.md', '本次读取可单独批准或拒绝。工具重启后应重新确认请求。'],
    ['delegation.md', '已完成单机调度试验。跨设备调用待验证。']
  ]
  return [
    simCall('glob', { pattern: 'notes/*.md' }, data.map((row) => 'notes/' + row[0]).join('\n'), 250),
    ...data.map(([file, body], i) => simCall('read', { path: 'notes/' + file }, body, [410, 320, 470][i]))
  ]
}
function codeCalls() {
  return [
    simCall('shell', { command: 'git status --short' }, ' M src/list.ts\n M src/scroll.ts', 212),
    simCall('shell', { command: 'git diff --stat' }, '2 files changed, 3 insertions(+), 2 deletions(-)', 308),
    simCall('edit', { path: 'src/list.ts' }, '已更新滚动定位逻辑。', 485, {
      before: 'const anchor = items[0]',
      after: 'const anchor = firstVisible(items)'
    }),
    simCall('edit', { path: 'src/scroll.ts' }, '已保留原有位置。', 482, {
      before: 'scrollToBottom()',
      after: 'if (anchor) restore(anchor)\nelse scrollToBottom()'
    }),
    simCall('checks.summary', { suite: 'scroll' }, '3 项通过，0 项失败', 270)
  ]
}
// Use observable targets only. Unrecognized tools keep their native name.
function toolAction(x) {
  const a = x.input || {},
    str = (v) => (typeof v === 'string' ? v.trim() : '')
  const path = str(a.path) || str(a.file_path)
  switch (x.tool) {
    case 'read':
      return ['读取', '读取文件', path]
    case 'edit':
      return ['修改', '修改文件', path]
    case 'glob':
      return ['搜索', '搜索文件', str(a.pattern)]
    case 'grep':
      return ['搜索', '搜索内容', str(a.pattern)]
    case 'shell':
      return ['执行', '执行命令', str(a.command)]
    case 'webfetch':
      return ['访问', '访问网页', str(a.url)]
    case 'subagent':
      return ['委派', '委派任务', str(a.name)]
    case 'network.latency': {
      const nodes = Array.isArray(a.nodes) ? a.nodes.map(str).filter(Boolean) : []
      return ['测量延迟', '测量延迟', nodes.length ? nodes.join('、') : str(a.node)]
    }
    default:
      return null
  }
}
const mergeable = (x) => ['glob', 'grep', 'read', 'edit', 'shell', 'webfetch'].includes(x.tool)
function callLabel(x, live = false) {
  const info = toolAction(x)
  if (!info) return [x.tool, '原始工具名']
  const [verb, operation, target] = info
  return [
    live ? '正在' + operation : target ? verb + ' ' + target : operation,
    target ? '根据参数生成' : '根据工具名生成'
  ]
}
function seconds(ms) {
  return ms < 1000
    ? Math.round(ms) + ' ms'
    : (ms / 1000).toFixed(2).replace(/0+$/, '').replace(/\.$/, '') + ' s'
}
function toolState(x) {
  return x.cancelled ? '已中断' : x.error ? '失败' : x.busy ? '执行中' : '完成'
}
function timeLabel(x) {
  return x.busy ? '执行中' : Number.isFinite(x.ms) ? seconds(x.ms) : '耗时未知'
}
function traceIcon(x) {
  return icon(x.cancelled ? 'circle-stop' : x.error ? 'circle-x' : x.busy ? 'loader-circle' : 'circle-check')
}
function groupLabel(calls) {
  if (calls.length === 1) return callLabel(calls[0])[0]
  const groups = new Map()
  for (const c of calls) {
    if (toolState(c) !== '完成') continue
    const [verb, , target] = toolAction(c)
    if (!groups.has(verb)) groups.set(verb, [])
    groups.get(verb).push(target)
  }
  const parts = []
  for (const [verb, targets] of groups) {
    const n = targets.length
    if (verb === '读取' || verb === '修改') {
      parts.push(
        targets.every(Boolean) ? verb + '了 ' + new Set(targets).size + ' 个文件' : verb + '操作 ' + n + ' 次'
      )
    } else if (verb === '执行' && targets.every(Boolean)) parts.push('执行了 ' + n + ' 条命令')
    else parts.push(verb + '了 ' + n + ' 次')
  }
  if (!parts.length) return '工具调用'
  return parts.join('，')
}
function diffText(c) {
  const lines = c.stats.before
    .split('\n')
    .map((line) => ['minus', '−', line])
    .concat(c.stats.after.split('\n').map((line) => ['plus', '+', line]))
  return (
    '<div class="patch">' +
    lines
      .map(([cls, sym, line]) => '<code class="' + cls + '">' + sym + ' ' + esc(line) + '</code>')
      .join('') +
    '</div>'
  )
}
function editStats(list) {
  const edits = list.filter((x) => x.stats && toolState(x) === '完成')
  if (!edits.length) return ''
  const count = (k) => edits.reduce((sum, x) => sum + x.stats[k].split('\n').length, 0)
  return (
    '<small class="changes"><span>+' +
    count('after') +
    '</span> <span>−' +
    count('before') +
    '</span></small>'
  )
}
function callBody(x) {
  const [, source] = callLabel(x)
  const value = x.cancelled
    ? '本次调用已中断，未取得结果。'
    : x.error || (x.busy ? '等待工具返回…' : (x.output ?? '未返回内容'))
  return (
    '<div class="call-body"><div class="call-meta"><code>' +
    esc(x.tool) +
    '</code><span>标题来源 · ' +
    source +
    '</span><b>' +
    toolState(x) +
    '</b></div><div class="caption">参数</div><code class="params">' +
    esc(JSON.stringify(x.input, null, 2)) +
    '</code><div class="caption">结果</div><pre>' +
    esc(typeof value === 'string' ? value : JSON.stringify(value, null, 2)) +
    '</pre>' +
    (x.stats && toolState(x) === '完成' ? diffText(x) : '') +
    '</div>'
  )
}
function callRow(c, key) {
  const label = callLabel(c)[0]
  const state = toolState(c)
  const status =
    state === '完成'
      ? ''
      : state === '执行中'
        ? '<small class="active-tool">执行中</small>'
        : '<small class="tool-alert">' + state + '</small>'
  return (
    '<details data-key="' +
    key +
    '" class="call"><summary>' +
    icon('chevron-right') +
    '<span class="cut" title="' +
    esc(label) +
    '">' +
    esc(label) +
    '</span>' +
    editStats([c]) +
    status +
    (c.busy ? '' : '<small>' + timeLabel(c) + '</small>') +
    '</summary>' +
    callBody(c) +
    '</details>'
  )
}
function toolGroup(calls, key) {
  const current = calls.findLast((c) => toolState(c) === '执行中')
  const failed = calls.filter((c) => toolState(c) === '失败').length
  const stopped = calls.filter((c) => toolState(c) === '已中断').length
  const state = current || calls.find((c) => c.error || c.cancelled) || calls[0]
  const label = current ? callLabel(current, true)[0] : groupLabel(calls)
  const target = current && toolAction(current)?.[2]
  const detail = target
    ? '<span class="tool-target cut" title="' + esc(target) + '">' + esc(target) + '</span>'
    : ''
  const timing = current
    ? ''
    : calls.every((c) => Number.isFinite(c.ms))
      ? seconds(calls.reduce((sum, c) => sum + c.ms, 0))
      : '耗时未知'
  const alerts = [failed && failed + ' 次失败', stopped && stopped + ' 次中断'].filter(Boolean).join(' · ')
  const status = alerts ? '<small class="tool-alert">' + alerts + '</small>' : ''
  const body =
    calls.length === 1
      ? callBody(calls[0])
      : '<div class="calls">' + calls.map((c, k) => callRow(c, key + '-call-' + k)).join('') + '</div>'
  const css = current ? 'live' : alerts ? 'problem' : 'done'
  return (
    '<details class="trace group-call ' +
    css +
    '" data-key="' +
    key +
    '"><summary>' +
    traceIcon(state) +
    '<span class="tool-label" title="' +
    esc(label) +
    '">' +
    esc(label) +
    '</span>' +
    detail +
    editStats(calls) +
    status +
    icon('chevron-right') +
    (timing ? '<small title="调用耗时合计">' + timing + '</small>' : '') +
    '</summary>' +
    body +
    '</details>'
  )
}
function traceHTML(steps, i) {
  const groups = []
  steps.forEach((x, j) => {
    const g = groups.at(-1)
    if (x.kind === 'tool' && g?.first.kind === 'tool' && mergeable(x) && mergeable(g.first)) g.calls.push(x)
    else groups.push({ first: x, calls: [x], key: i + '-' + j })
  })
  return groups
    .map(({ first: x, calls, key }) => {
      if (x.kind === 'summary')
        return (
          '<details class="trace ' +
          (x.busy ? 'live' : '') +
          '" data-key="' +
          key +
          '"><summary>' +
          icon('brain') +
          '<span class="cut">' +
          esc(x.title) +
          '</span>' +
          icon('chevron-right') +
          '<small>' +
          (x.cancelled ? '已中断' : x.busy ? '进行中' : x.duration || '') +
          '</small></summary><div class="brief">' +
          esc(x.body) +
          '</div></details>'
        )
      return toolGroup(calls, key)
    })
    .join('')
}
function startTools(s, m, records, ms) {
  let t = s.task
  t.upcoming = records
  t.stepMs = ms || Math.round(3200 / records.length)
  nextCall(s, m)
}
function nextCall(s, m) {
  const t = s.task
  let c = t.upcoming.shift()
  m.steps.push({ ...c, busy: true, ms: null })
  t.since = Date.now()
  schedule(s, t.stepMs)
}
function markSettled(t, m) {
  const x = m.steps.at(-1)
  if (!x?.busy) return
  x.busy = false
  if (x.kind === 'tool') x.ms = Math.max(1, Date.now() - t.since)
  else x.duration = duration(t)
}
