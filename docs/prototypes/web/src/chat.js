// In-memory demo only. Each session owns its own turn, queue and pending interaction.
const labels = {
  offline: '已失联',
  failed: '执行失败',
  unknown: '待核对',
  expired: '审批失效',
  wait: '等待审批',
  ask: '等待回答',
  run: '执行中',
  ok: '已完成',
  stop: '已中断',
  denied: '已拒绝',
  idle: '未开始'
}
const scenarios = [
  {
    title: '家庭网络延迟排查',
    prompt: '最近家里的网络有点慢，帮我看看代理节点的延迟。',
    icon: 'activity',
    type: 'net',
    desc: '检测节点 · 选择范围 · 文件审批',
    src: 0
  },
  {
    title: '检查会话恢复逻辑',
    prompt: '看看会话重连后为什么会重复收到消息，给出修改建议。',
    icon: 'code-xml',
    type: 'dev',
    desc: '查阅文件 · 展开工具输出 · 查看建议代码',
    src: 1
  },
  {
    title: '整理调研资料',
    prompt: '整理现有资料，列出下一轮需要验证的重点。',
    icon: 'notebook-text',
    type: 'report',
    desc: '搜索与读取 · 展开参数与结果 · 排队与插话',
    src: 5
  }
]
const running = (s) => ['run', 'wait', 'ask'].includes(s.status)
const pending = (s) => s.status === 'wait' || s.status === 'ask'
const modelSettings = (s) => ({ mode: s.mode, model: s.model, effort: s.effort })
const stamp = (s) => {
  s.latest = Date.now()
  s.time = '刚刚'
}
const clockText = () => new Date().toTimeString().slice(0, 5)
const entry = (user, text, meta = {}) => ({ user, text, at: clockText(), ...meta })
const mockSummary = '比较当前节点和两个备用节点的延迟与丢包率，再核对自动选择规则。'
const netOutput = '东京 01      238 ms     6%\n香港 02       83 ms     1%\n新加坡 01     42 ms     0%'
const netResult = '当前的 **东京 01** 延迟最高。新加坡节点只需 **42 ms**，这次检测没有丢包。'
function ready(s) {
  s.queue ??= []
  s.msgSeq ??= 0
  s.round ??= 0
  if (!s.q && !s.messages.length && !s.task) s.status = 'idle'
  return s
}
function answer(s, title = '') {
  const m = entry(false, '', {
    ...modelSettings(s),
    origin: envs[s.e] + ' / ' + users[s.e] + ' · ' + s.inst,
    steps: [],
    title
  })
  s.messages.push(m)
  return m
}
for (let s of sessions) {
  ready(s)
  s.messages.push(entry(true, s.q, { at: '' }))
  const m = answer(s)
  m.text = s.a
  m.at = ''
  if (s.id === 5) m.steps = researchCalls()
  if (s.id === 4) {
    m.steps = codeCalls()
    m.text = '示例改动已保留阅读位置。展开修改记录可查看逐行差异。'
  }
  if (s.id === 0) {
    m.steps = [{ kind: 'summary', title: '思考摘要', body: mockSummary }, measurements()]
    m.table = true
    m.text = netResult
    s.task = {
      type: 'net',
      phase: 'permission',
      since: Date.now(),
      instructions: [],
      i: 1,
      file: 0,
      round: ++s.round
    }
    s.status = 'wait'
  }
}
function startDemo(i) {
  const d = scenarios[i],
    src = session(d.src),
    sid = sessions.length
  const n = sessions.filter((x) => x.name === d.title || x.name.startsWith(d.title + ' · ')).length
  const s = ready({
    id: sid,
    e: src.e,
    name: d.title + (n ? ' · ' + (n + 1) : ''),
    path: src.path,
    project: src.project,
    inst: src.inst,
    draft: '',
    ...modelSettings(src),
    messages: []
  })
  sessions.push(s)
  stamp(s)
  activate(s.id)
  begin(s, d.prompt, d.type)
}
function planType(s, t) {
  if (/节点|丢包|网络延迟/.test(t)) return 'net'
  if (/代码|重连|恢复逻辑/.test(t)) return 'dev'
  if (/调研|整理资料|资料整理/.test(t)) return 'report'
  return 'text'
}
function begin(s, text, type = planType(s, text), queued = false, attachments = []) {
  if (inactive.has(s.e) || s.problem || s.readonly) return
  if (attachments.length && !text)
    text = attachments.some((a) => a.items?.length)
      ? '请按批注检查本轮变更。'
      : attachments.some((a) => a.ref)
        ? '请检查引用的内容。'
        : '查看附件'
  if (!s.messages.length && s.name === '新会话') s.name = Array.from(text).slice(0, 18).join('')
  s.messages.push(entry(true, text, { attachments, tag: queued ? '从队列发送' : '' }))
  let m = answer(s)
  const task = (s.task = {
    attachments,
    type,
    phase: 'summary',
    i: s.messages.length - 1,
    round: ++s.round,
    instructions: [],
    file: type === 'dev' ? 1 : 0,
    since: Date.now()
  })
  s.status = 'run'
  stamp(s)
  m.steps.push({
    kind: 'summary',
    title: '思考摘要',
    busy: true,
    body: {
      net: mockSummary,
      dev: '检查会话标识与同步位置，区分重复投递和重复展示。',
      report: '按已有证据、缺少的验证和建议顺序整理资料。',
      text: '这是会话交互演示。展示一轮消息从接收到完成的过程，不会读取实际设备。'
    }[type]
  })
  schedule(s, 2300)
  refreshChat(s, true)
}
const timeouts = new Map()
function cancelTick(s) {
  clearTimeout(timeouts.get(s.id))
  timeouts.delete(s.id)
}
function schedule(s, ms) {
  cancelTick(s)
  const ref = s.task
  timeouts.set(
    s.id,
    setTimeout(() => {
      if (ref && s.task === ref) advance(s.id)
    }, ms)
  )
}
function duration(t) {
  return Math.max(0.1, (Date.now() - t.since) / 1000).toFixed(1) + ' s'
}
function deliver(s, task) {
  for (let msg of s.messages) if (msg.steer === task.round && msg.tag === '待插话') msg.tag = '已插话'
}
function finish(s, status = 'ok') {
  cancelTick(s)
  const t = s.task
  if (!t) return
  let m = s.messages[t.i]
  if (m.steps.at(-1)?.busy) m.steps.at(-1).cancelled = true
  markSettled(t, m)
  m.streaming = false
  for (let msg of s.messages) if (msg.steer === t.round && msg.tag === '待插话') msg.tag = '未送达'
  s.task = null
  s.status = status
  stamp(s)
  s.unread = !chats(s).length
  if (status !== 'ok') {
    s.messages.push({ notice: status === 'denied' ? '已拒绝读取，本轮已中断。' : '已中断本轮执行。' })
    if (s.queue.length) s.paused = true
  }
  refreshChat(s)
  if (status === 'ok' && s.queue.length && !s.paused) nextQueued(s.id)
}
function advance(id, skip = false) {
  let s = session(id),
    t = s.task
  if (!t || s.status !== 'run') return
  cancelTick(s)
  let m = s.messages[t.i]
  if (t.phase === 'writing') {
    const chars = Array.from(t.output)
    t.cursor = skip ? chars.length : Math.min(chars.length, t.cursor + 2)
    m.text = chars.slice(0, t.cursor).join('')
    if (t.cursor < chars.length) {
      schedule(s, 76)
      updateStream(s, t)
      return
    }
    m.streaming = false
    if (t.instructions.length > t.used) {
      writeAnswer(s)
      return
    }
    finish(s)
    return
  }
  markSettled(t, m)
  if (t.upcoming?.length) {
    if (skip) {
      m.steps.push(...t.upcoming)
      t.upcoming = []
    } else {
      nextCall(s, m)
      refreshChat(s)
      return
    }
  }
  if (t.phase === 'summary') {
    deliver(s, t)
    if (t.type === 'dev') {
      t.phase = 'permission'
      s.status = 'wait'
    } else if (t.type === 'net') {
      t.phase = 'test'
      startTools(s, m, [measurements()])
    } else if (t.type === 'report') {
      t.phase = 'collect'
      startTools(s, m, researchCalls())
    } else return writeAnswer(s)
  } else if (t.phase === 'test') {
    deliver(s, t)
    m.table = true
    m.text = netResult
    t.phase = 'scope'
    s.status = 'ask'
  } else if (t.phase === 'collect' || t.phase === 'read') {
    return writeAnswer(s)
  }
  refreshChat(s)
}
function writeAnswer(s) {
  const t = s.task
  deliver(s, t)
  const latest = t.instructions.at(-1) || ''
  const short = /简短|精简|只看|只要|一句话|简洁/.test(latest)
  let m = s.messages[t.i]
  if (s.messages.at(-1) !== m || m.table) {
    let config = { mode: m.mode, model: m.model, effort: m.effort }
    m = answer(s)
    Object.assign(m, config)
    t.i = s.messages.length - 1
  }
  const file = files(s)[t.file][0]
  let result = {
    net:
      t.scope === 'timing'
        ? '**新加坡 01** 的延迟最低，为 42 ms。只做了测速，没有读取配置或切换节点。'
        : '已查看 `' +
          file +
          '`。' +
          (file === 'config.yaml'
            ? '自动测速间隔为 **300 秒**。建议先试用新加坡 01，再观察几分钟。'
            : '示例文件里没有代理选择规则。按本次测速，新加坡 01 的延迟最低。') +
          ' 没有修改配置。',
    dev: '**建议在合并消息前按 ID 去重。** 示例会话没有记录每条消息是否已处理，重连后同一条消息可能再次出现。\n\n下面是建议代码，尚未改动文件。',
    report:
      '**先验证两件事**\n\n1. 断开浏览器后，核对执行结果能否从原会话找回。\n2. 等待审批时重启工具，检查旧请求是否已经失效。\n\n单机记录还无法说明跨设备的实际表现。',
    text:
      '已收到消息。当前是 **' +
      envs[s.e] +
      '** 上的模拟会话。你可以继续发送消息，或者从顶部的「体验清单」体验工具调用和审批。'
  }[t.type]
  if (t.type === 'text' && t.attachments?.length)
    result =
      '此消息附有 **' + t.attachments.length + '** 份文件。当前仅模拟发送流程，可以在消息中再次预览附件。'
  if (t.attachments?.some((a) => a.ref)) {
    const count = t.attachments.filter((a) => a.ref).length,
      comments = t.attachments.reduce((n, a) => n + (a.items?.length || 0), 0)
    result = comments
      ? '已收到 **' +
        comments +
        ' 条批注**。每条都保留了文件名、行号和当时的代码。此处仅模拟交接，文件尚未修改。'
      : '已收到 **' + count + ' 份引用**。点击消息中的引用可以核对来源和发送时的内容。'
  }
  if (short)
    result = {
      net: '新加坡 01 最快，延迟为 **42 ms**，没有切换节点。',
      dev: '建议按消息 ID 去重，避免重连后重复展示。',
      report: '优先验证断线续聊和审批失效这两个场景。',
      text: '收到。当前为模拟会话。'
    }[t.type]
  if (t.instructions.length)
    m.extra = '已收到 ' + t.instructions.length + ' 条插话' + (short ? ' · 精简回复' : '')
  t.phase = 'writing'
  t.output = result
  t.cursor = 0
  t.used = t.instructions.length
  m.streaming = true
  m.snippet = t.type === 'dev' && !short
  schedule(s, 100)
  refreshChat(s)
}
function chooseScope(id, round, scope) {
  const s = session(id),
    t = s.task
  if (!t || t.round !== round || s.status !== 'ask') return
  t.scope = scope
  s.messages.push(
    entry(true, scope === 'timing' ? '只看测速结果' : '继续检查自动选择规则', { tag: '已回答' })
  )
  if (scope === 'timing') {
    s.status = 'run'
    writeAnswer(s)
    return
  }
  s.status = 'wait'
  t.phase = 'permission'
  refreshChat(s, true)
}
function decide(id, round, allow) {
  const s = session(id),
    t = s.task
  if (!t || t.round !== round || s.status !== 'wait') return
  if (!allow) {
    finish(s, 'denied')
    return
  }
  s.messages.push({ notice: '已允许本次读取 · ' + files(s)[t.file][0] })
  s.status = 'run'
  t.phase = 'read'
  const m = answer(s)
  t.i = s.messages.length - 1
  const [name, body] = files(s)[t.file]
  startTools(s, m, [simCall('read', { path: name }, body)])
  refreshChat(s, true)
}
function submit(id, kind = 'steer') {
  const s = ready(session(id)),
    text = s.draft.trim()
  if (!text && !s.attachments?.length) {
    document.querySelector('.target textarea')?.focus()
    return
  }
  const attachments = s.attachments || []
  s.attachments = []
  s.draft = ''
  if (!running(s) && !s.paused) {
    begin(s, text, undefined, false, attachments)
    return
  }
  if (kind === 'queue' || s.paused) {
    s.queue.push({ key: ++s.msgSeq, text: text || '查看附件', attachments })
  } else {
    let t = s.task
    t.instructions.push(text)
    s.messages.push(entry(true, text, { attachments, tag: '待插话', steer: t.round }))
  }
  refreshChat(s, true)
}
function queueAction(id, key, action) {
  const s = session(id),
    i = s.queue.findIndex((q) => q.key === key)
  if (i < 0) return
  if (action === 'edit') {
    modal(
      '编辑排队消息',
      '<textarea id="editText" style="height:120px" aria-label="排队消息">' +
        esc(s.queue[i].text) +
        '</textarea><div class="end row"><button class="main" id="saveText">保存</button></div>'
    )
    $('saveText').onclick = () => {
      const msg = s.queue.find((q) => q.key === key),
        text = $('editText').value.trim()
      if (!text) return
      if (msg) msg.text = text
      else note('该消息已发送')
      $('pop').close()
      refreshChat(s)
    }
    return
  }
  const [q] = s.queue.splice(i, 1)
  if (action === 'steer' && s.task) {
    s.task.instructions.push(q.text)
    s.messages.push(entry(true, q.text, { attachments: q.attachments, tag: '待插话', steer: s.task.round }))
  }
  if (!s.queue.length) s.paused = false
  refreshChat(s, true)
}
function nextQueued(id) {
  const s = session(id)
  if (!running(s) && s.queue.length) {
    s.paused = false
    const q = s.queue.shift()
    begin(s, q.text, undefined, true, q.attachments)
  }
}
function syncInput(id, el) {
  let s = session(id)
  s.draft = el.value
  for (let input of document.querySelectorAll('.chat[data-sid="' + id + '"] textarea'))
    if (input !== el) input.value = s.draft
}
function chatKey(e, id) {
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
    e.preventDefault()
    submit(id, e.ctrlKey || e.metaKey ? 'queue' : 'steer')
  }
}
function tune(id, field, v) {
  const s = session(id)
  s[field] = v
  for (let el of document.querySelectorAll('.chat[data-sid="' + id + '"] [data-setting="' + field + '"]'))
    el.value = v
}
function formatReply(text) {
  return esc(text)
    .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>')
    .replace(/`([^`]+)`/g, '<code>$1</code>')
    .replace(/\n/g, '<br>')
}
function messageHTML(s, m, i) {
  if (m.notice) return '<div class="event-note">' + esc(m.notice) + '</div>'
  if (m.user) return userMessage(s, m, i)
  let steps = traceHTML(m.steps, i)
  const code =
    m.snippet && !m.streaming
      ? '<div class="snippet"><div class="row"><span class="fill">TypeScript · 建议片段</span>' +
        btn('copy', '复制代码', 'copySnippet(this)', 'tiny') +
        '</div><pre>if (!seen.has(message.id)) {\n  seen.add(message.id)\n  display(message)\n}</pre></div>'
      : ''
  return (
    '<div class="name"><span class="oc"></span>OpenCode <small class="cut">' +
    esc(m.model) +
    ' · ' +
    esc(m.effort) +
    '</small><small>' +
    m.at +
    '</small></div><div class="reply"><span class="origin">' +
    esc(m.origin) +
    '</span>' +
    steps +
    (m.child != null ? linkCard(m.child, '子会话') : '') +
    (m.table ? results() : '') +
    (m.extra ? '<small>' + esc(m.extra) + '</small>' : '') +
    '<div class="response ' +
    (m.streaming ? 'typing' : '') +
    '">' +
    (m.streaming ? esc(m.text) : formatReply(m.text)) +
    '</div>' +
    code +
    turnCard(s, m) +
    '</div>'
  )
}
function copySnippet(el) {
  const tmp = document.createElement('textarea')
  tmp.value = el.closest('.snippet').querySelector('pre').textContent
  tmp.style.position = 'fixed'
  tmp.style.left = '-9999px'
  document.body.append(tmp)
  tmp.select()
  let ok = document.execCommand('copy')
  tmp.remove()
  note(ok ? '已复制' : '请选中代码后手动复制')
}
function interaction(s) {
  let t = s.task,
    id = s.id
  if (s.status === 'ask') {
    return (
      '<div class="permit question"><div class="row">' +
      icon('message-circle-question-mark') +
      '<b>还要核对自动选择规则吗？</b></div><p>仅查看测速结果可以跳过配置读取。</p><div class="row end"><button class="outline" onclick="chooseScope(' +
      id +
      ',' +
      t.round +
      ',\'timing\')">只看测速</button><button class="main" onclick="chooseScope(' +
      id +
      ',' +
      t.round +
      ",'check')\">继续检查</button></div></div>"
    )
  }
  if (s.status !== 'wait') return ''
  let file = files(s)[t.file][0],
    action = 'decide(' + id + ',' + t.round + ','
  let path = s.path + (oses[s.e] === 'Windows' ? '\\' : '/') + file
  return (
    '<div class="permit"><div class="row">' +
    icon('shield-check') +
    '<b>请求读取文件</b><span class="fill"></span><small>等待审批</small></div><p>' +
    (t.type === 'dev' ? '核对示例会话的保存方式。' : '核对自动选择规则。') +
    '仅允许读取这一个文件。</p><button title="预览文件" class="resource" onclick="openFile(' +
    t.file +
    ')">' +
    icon('file-text') +
    '<code>' +
    esc(path) +
    '</code>' +
    icon('arrow-up-right') +
    '</button><div class="row end"><button class="outline" onclick="' +
    action +
    'false)">拒绝</button><button class="main" onclick="' +
    action +
    'true)">允许一次</button></div></div>'
  )
}
function historyHTML(s) {
  if (!s.messages.length)
    return (
      '<div class="fresh"><span class="oc"></span><strong>想让 OpenCode 做什么？</strong><small>' +
      envs[s.e] +
      ' · ' +
      esc(s.path) +
      '</small><div class="prompts">' +
      scenarios
        .map(
          (d, i) =>
            '<button class="outline" onclick="example(' +
            s.id +
            ',' +
            i +
            ')">' +
            icon(d.icon) +
            d.title +
            '</button>'
        )
        .join('') +
      '</div></div>'
    )
  return (
    (s.parent != null ? linkCard(s.parent, '返回原会话') : '') +
    s.messages.map((m, i) => messageHTML(s, m, i)).join('') +
    interaction(s) +
    fault(s)
  )
}
function example(id, i) {
  const s = session(id)
  s.draft = scenarios[i].prompt
  refreshChat(s)
  document.querySelector('.target textarea')?.focus()
}
function queueHTML(s) {
  let n = s.queue.length
  if (!n) return ''
  return (
    '<div class="backlog"><div class="row"><b class="fill">' +
    (s.paused ? '队列已暂停' : '下一轮') +
    ' · ' +
    n +
    '</b>' +
    (s.paused
      ? '<button class="on" onclick="nextQueued(' + s.id + ')">' + icon('play') + '继续队列</button>'
      : '<small>依次发送</small>') +
    '</div><div class="pending-messages scroll">' +
    s.queue
      .map((q, i) => {
        const act = (k) => 'queueAction(' + s.id + ',' + q.key + ",'" + k + "')"
        return (
          '<div class="row"><small>' +
          (i + 1) +
          '</small><span class="cut fill" title="' +
          esc(q.text) +
          '">' +
          esc(q.text) +
          (q.attachments?.length ? ' · ' + q.attachments.length + ' 个附件' : '') +
          '</span>' +
          (running(s) ? btn('arrow-up-to-line', '改为插话', act('steer'), 'tiny') : '') +
          btn('pencil', '编辑排队消息', act('edit'), 'tiny') +
          btn('x', '移除排队消息', act('remove'), 'tiny') +
          '</div>'
        )
      })
      .join('') +
    '</div></div>'
  )
}
function stateLine(s) {
  if (!running(s)) return ''
  const current = s.messages[s.task.i].steps.at(-1)
  const text =
    current?.kind === 'tool' && current.busy
      ? callLabel(current, true)[0]
      : { summary: '思考中', scope: '等待你回答', permission: '等待你审批', writing: '正在回复' }[
          s.task.phase
        ] || '执行中'
  return (
    '<div class="row progress"><i class="dot ' +
    s.status +
    '"></i><span class="cut fill">' +
    text +
    '</span>' +
    (s.status === 'run'
      ? '<button title="加快演示" onclick="advance(' +
        s.id +
        ',true)">' +
        icon('step-forward') +
        '下一步</button>'
      : '<button onclick="showPending(' + s.id + ')">定位</button>') +
    '<button class="stop-action" onclick="finish(session(' +
    s.id +
    "),'stop')\">" +
    icon('square') +
    '中断</button></div>'
  )
}
function controls(s) {
  const id = s.id
  if (!running(s))
    return s.paused
      ? '<button class="main" onclick="submit(' + id + ",'queue')\">排队</button>"
      : btn('arrow-up', '发送', 'submit(' + id + ')', 'main send')
  return (
    '<button class="outline" title="当前工作结束后再发 · Ctrl / ⌘ + Enter" onclick="submit(' +
    id +
    ",'queue')\">" +
    icon('list-end') +
    '排队</button><button class="main" title="在下次模型调用前送达 · Enter" onclick="submit(' +
    id +
    ')">' +
    icon('arrow-up') +
    '插话</button>'
  )
}
function hintText(s) {
  return running(s)
    ? '补充本轮要求，或排到下一轮…'
    : s.paused
      ? '队列已暂停，可继续添加消息…'
      : '给 OpenCode 发消息…'
}
function chat(s, paneId) {
  ready(s)
  const id = s.id
  if (s.readonly || s.problem || inactive.has(s.e)) {
    const label = inactive.has(s.e)
      ? '当前环境已撤销授权，历史只读'
      : s.readonly
        ? '原生子会话 · 仅供查看'
        : '处理上方状态后继续'
    return (
      '<section class="chat" data-sid="' +
      id +
      '">' +
      context(s, paneId) +
      '<div class="timeline scroll fill" id="feed' +
      paneId +
      '"><div class="inner">' +
      historyHTML(s) +
      '</div></div><div class="inner"><div class="readonly">' +
      label +
      '</div></div></section>'
    )
  }
  const select = (choices, key, title) =>
    '<select data-setting="' +
    key +
    '" title="' +
    title +
    '" aria-label="' +
    title +
    '" onchange="tune(' +
    id +
    ",'" +
    key +
    '\',this.value)" ' +
    (running(s) ? 'disabled' : '') +
    '>' +
    opts(choices, s[key]) +
    '</select>'
  return (
    '<section class="chat" data-sid="' +
    id +
    '">' +
    context(s, paneId) +
    '<div class="timeline scroll fill" id="feed' +
    paneId +
    '"><div class="inner">' +
    historyHTML(s) +
    '</div></div><div class="inner dock"><div class="queueBox">' +
    queueHTML(s) +
    '</div><div class="compose" ondragover="if(event.dataTransfer.types.includes(&quot;application/x-clowder-file&quot;))event.preventDefault()" ondrop="dropRef(event,' +
    id +
    ')"><div class="runBox">' +
    stateLine(s) +
    '</div><div class="attach-box">' +
    attachmentHTML(s) +
    '</div><textarea aria-label="发送给 ' +
    envs[s.e] +
    '" placeholder="' +
    hintText(s) +
    '" oninput="syncInput(' +
    id +
    ',this)" onkeydown="chatKey(event,' +
    id +
    ')">' +
    esc(s.draft) +
    '</textarea><div class="tool">' +
    btn('paperclip', '添加附件', 'attachMenu(' + id + ')', 'attach-icon') +
    '<div class="row switches">' +
    select(['Build', 'Plan'], 'mode', '模式') +
    select(allModels, 'model', '示例模型') +
    select(['Low', 'Medium', 'High'], 'effort', '示例思考强度') +
    '</div><span class="fill"></span><div class="row actions">' +
    controls(s) +
    '</div></div></div></div></section>'
  )
}
function chats(s) {
  return document.querySelectorAll('.chat[data-sid="' + s.id + '"]')
}
function showPending(id) {
  for (let c of chats(session(id))) {
    const feed = c.querySelector('.timeline')
    feed.scrollTop = feed.scrollHeight
  }
}
function updateStream(s, t) {
  for (const c of chats(s)) {
    const feed = c.querySelector('.timeline'),
      tail = feed.querySelector('.typing')
    if (!tail) continue
    const stick = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 44
    tail.textContent = s.messages[t.i].text
    if (stick) feed.scrollTop = feed.scrollHeight
  }
}
function refreshChat(s, force = false) {
  for (let c of chats(s)) {
    const feed = c.querySelector('.timeline'),
      stick = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 44
    const shown = new Set([...feed.querySelectorAll('details[open]')].map((el) => el.dataset.key))
    // Preserve an inspected first call when the next event turns it into a group.
    for (const d of feed.querySelectorAll('.group-call[open]'))
      if (d.querySelector(':scope > .call-body')) shown.add(d.dataset.key + '-call-0')
    feed.querySelector('.inner').innerHTML = historyHTML(s)
    for (const d of feed.querySelectorAll('details')) d.open = shown.has(d.dataset.key)
    const title = c.closest('.area').querySelector('.titlepick')
    title.querySelector('span').textContent = s.name
    title.querySelector('i').className = 'dot ' + s.status
    if (!c.querySelector('.queueBox')) continue
    c.querySelector('.attach-box').innerHTML = attachmentHTML(s)
    c.querySelector('.queueBox').innerHTML = queueHTML(s)
    c.querySelector('.runBox').innerHTML = stateLine(s)
    for (let sel of c.querySelectorAll('select')) sel.disabled = running(s)
    const el = c.querySelector('textarea')
    el.placeholder = hintText(s)
    if (el.value !== s.draft) el.value = s.draft
    const box = c.querySelector('.actions'),
      html = controls(s)
    if (box.dataset.status !== s.status) {
      box.innerHTML = html
      box.dataset.status = s.status
    }
    if (stick || force) feed.scrollTop = feed.scrollHeight
  }
  for (let a of tiles())
    if ($('items' + a.id)) {
      const el = $('items' + a.id),
        html = items(a)
      if (el.innerHTML !== html) el.innerHTML = html
    }
  $('pendingCount').innerHTML = waiting().length ? '<b class="badge">' + waiting().length + '</b>' : ''
  if ($('todo-list')) $('todo-list').innerHTML = todoItems()
}
function todoItems() {
  return (
    waiting()
      .map(
        (s) =>
          '<button class="item" onclick="activate(' +
          s.id +
          ');showPending(' +
          s.id +
          ')">' +
          icon(s.status === 'wait' ? 'shield-check' : 'message-square') +
          '<span class="fill cut">' +
          esc(s.name) +
          '<small>' +
          envs[s.e] +
          ' · ' +
          labels[s.status] +
          '</small></span>' +
          icon('arrow-right') +
          '</button>'
      )
      .join('') || '当前没有待处理请求。'
  )
}
function todo() {
  modal('待处理', '<div id="todo-list">' + todoItems() + '</div>')
}
function fork(id) {
  const s = copy(session(id))
  if (s.task) {
    const m = s.messages[s.task.i]
    m.streaming = false
    if (m.steps.at(-1)?.busy) m.steps.at(-1).cancelled = true
    markSettled(s.task, m)
    s.messages.push({ notice: '仅复制已显示的对话，未继承本轮执行和审批。' })
  }
  s.task = null
  s.queue = []
  s.paused = false
  s.draft = ''
  s.attachments = []
  s.parent = id
  s.pin = s.starred = false
  s.id = sessions.length
  s.name += ' · 分叉'
  s.status = 'ok'
  stamp(s)
  for (const m of s.messages) if (m.tag === '待插话') m.tag = '未送达'
  sessions.push(s)
  activate(s.id)
}
