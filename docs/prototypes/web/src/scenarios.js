// The tour runs entirely in the browser. It never submits account or device data.
const seen = new Set()
const scenariosExtra = [
  ['files', '命令与文件差异', '两条命令、两处修改、未知工具', 'file-diff'],
  ['branch', '会话与消息管理', '编辑后分叉、置顶、归档和恢复', 'git-fork'],
  ['attach', '图片与文件', 'CSV 表格、Markdown、图片预览', 'paperclip'],
  ['device', '接入运行环境', '模拟配对、核对系统账号、添加实例', 'monitor'],
  ['child', '原生子会话', '打开子会话查看进度，再回到主会话', 'network'],
  ['reconnect', '断线与补齐', '查看失联状态，重连后找回结果', 'unplug'],
  ['stale', '审批失效', '重启后核实操作是否真正执行', 'shield-alert'],
  ['quota', '额度耗尽', '本轮失败，手动选择另一个实例', 'circle-alert'],
  ['layout', '自定义工作空间', '在独立布局中尝试拆分和合并', 'panels-top-left']
]
function dismiss() {
  $('pop').close()
}
function demoPicker() {
  const cards = [...scenarios.map((d, i) => [i, d.title, d.desc, d.icon]), ...scenariosExtra]
  modal(
    'Web 体验清单',
    '<div class="row guide"><span class="fill">点击场景直接体验，可随时从顶部重新进入。</span><span class="tag">' +
      seen.size +
      ' / ' +
      cards.length +
      ' 已打开</span></div><div class="tour-grid">' +
      cards
        .map(
          ([key, title, desc, ic], i) =>
            '<button class="demo-card ' +
            (seen.has(i) ? 'visited' : '') +
            '" onclick="launch(' +
            i +
            ')"><span class="pic">' +
            icon(ic) +
            '</span><span class="fill"><b>' +
            title +
            '</b><small>' +
            desc +
            '</small></span>' +
            icon(seen.has(i) ? 'circle-check' : 'chevron-right') +
            '</button>'
        )
        .join('') +
      '</div><div class="tour-foot"><span>' +
      icon('flask-conical') +
      ' 仅模拟交互，刷新后重置会话和设备，保留布局与主题。</span><div><button class="main" onclick="enterLab()">联动体验</button> <button class="outline" onclick="openExample()">文件预览</button> <button class="outline" onclick="settings()">打开设置 ' +
      icon('settings') +
      '</button></div></div>'
  )
  $('pop').className = 'tour'
}
function demoSession(name, base = 1) {
  const orig = session(base)
  let s = ready({
    id: sessions.length,
    name,
    e: orig.e,
    path: orig.path,
    inst: orig.inst,
    project: orig.project,
    draft: '',
    ...modelSettings(orig),
    messages: []
  })
  sessions.push(s)
  stamp(s)
  return s
}
function launch(i) {
  seen.add(i)
  dismiss()
  if (i < scenarios.length) {
    startDemo(i)
    return
  }
  const [k, title] = scenariosExtra[i - scenarios.length]
  if (k === 'device') {
    settings('devices')
    return
  }
  if (k === 'layout') {
    editSpace()
    $('base').selectedIndex = 1
    $('wname').value = '划区练习 ' + (spaces.length + 1)
    return
  }
  if (k === 'files') {
    const s = demoSession('滚动位置修复 · 变更记录')
    s.messages.push(entry(true, '展示上次修改的记录，看看哪些文件改了。'))
    const m = answer(s)
    m.steps = codeCalls()
    m.text = '两个文件共新增 **3 行**、删除 **2 行**。展开「修改了 2 个文件」可逐条检查差异。'
    s.status = 'ok'
    activate(s.id)
    return
  }
  if (k === 'branch') {
    const s = demoSession('会话管理练习')
    s.messages.push(entry(true, '帮我整理今天的调试记录。'))
    answer(s).text = '已整理 **2 项**记录。你可以编辑上面的消息，试试让另一条分支改用不同的整理方式。'
    s.status = 'ok'
    activate(s.id)
    note('点击消息旁的铅笔，或打开会话列表里的 ···')
    return
  }
  if (k === 'attach') {
    let s = demoSession('附件演示')
    activate(s.id)
    s.draft = '请检查这些附件。'
    s.attachments = [sampleFile()]
    refreshChat(s, true)
    return
  }
  if (k === 'child') {
    const parent = demoSession('检查会话恢复 · 主会话')
    const child = demoSession('复核审批状态 · 子会话')
    child.parent = parent.id
    child.readonly = true
    child.status = 'ok'
    child.messages.push(entry(true, '只读检查重启后的审批状态。'))
    const result = answer(child)
    result.steps = [researchCalls()[2]]
    result.text = '重启后旧审批可能失效。建议先查询待处理请求，确认有效再允许操作。'
    parent.status = 'ok'
    parent.messages.push(entry(true, '帮我找出会话恢复后还要处理的问题。'))
    let m = answer(parent)
    m.child = child.id
    m.steps = [simCall('subagent', { name: '复核审批状态', location: parent.path }, '已返回 1 条建议', 2360)]
    m.text = '子会话已完成检查。建议单独核对仍在等待的审批。'
    activate(parent.id)
    return
  }
  const s = demoSession(title, k === 'quota' ? 1 : 0)
  s.problem = k
  s.status = { reconnect: 'offline', quota: 'failed', stale: 'unknown' }[k]
  s.messages.push(
    entry(
      true,
      k === 'quota'
        ? '继续整理现有调研资料。'
        : k === 'stale'
          ? '检查自动选择规则。'
          : '帮我复测一下新加坡节点的延迟。'
    )
  )
  const m = answer(s)
  if (k === 'reconnect') {
    m.text = '已收到请求，开始测试新加坡节点。'
    s.request = 'probe-' + s.id
  }
  if (k === 'quota') m.text = '当前实例额度已用尽，本轮未完成。'
  if (k === 'stale') {
    m.text = '已请求读取配置。等待审批期间，OpenCode 服务重启了。'
    s.status = 'expired'
  }
  activate(s.id)
}
function fault(s) {
  if (!s.problem) return ''
  let title, text, act, label, ic
  if (s.problem === 'reconnect') {
    title = '运行环境失联'
    text = '最后收到的状态为「已开始」。设备可能仍在执行，重连时只查询原请求 ' + s.request + '。'
    act = 'resolveFault(' + s.id + ')'
    label = '模拟重连'
    ic = 'unplug'
  } else if (s.problem === 'quota') {
    title = '本轮失败 · ' + s.inst
    text = '没有自动切换账号。可以用另一实例新建会话，只带入上次请求。'
    act = 'chooseRetry(' + s.id + ')'
    label = '选择其他实例'
    ic = 'circle-alert'
  } else {
    title = '旧审批已失效'
    text = '旧请求不能再次批准。当前还无法确认是否读到了 config.yaml。'
    act = 'resolveFault(' + s.id + ')'
    label = '核对执行记录'
    ic = 'shield-alert'
  }
  return (
    '<div class="permit issue-card"><div class="row">' +
    icon(ic) +
    '<b>' +
    esc(title) +
    '</b></div><p>' +
    esc(text) +
    '</p><div class="row end">' +
    (s.problem === 'stale' ? '<button class="outline" disabled>允许一次</button>' : '') +
    '<button class="main" onclick="' +
    act +
    '">' +
    label +
    '</button></div></div>'
  )
}
function resolveFault(id) {
  const s = session(id),
    k = s.problem
  if (!k) return
  s.problem = null
  stamp(s)
  if (k === 'reconnect') {
    s.status = 'ok'
    s.messages.push({ notice: '已重连 · 找回 1 条结果，未重新发起请求' })
    const m = answer(s)
    m.steps = [simCall('network.latency', { request: s.request, node: '新加坡 01' }, '42 ms · 0% 丢包', 740)]
    m.text = '新加坡 01 的响应延迟为 **42 ms**，本次没有丢包。'
  } else {
    s.status = 'stop'
    s.messages.push({ notice: '已核对 · 读取中断，旧审批已撤销' })
    const m = answer(s)
    m.steps = [{ ...simCall('read', { path: 'config.yaml' }, '', 240), cancelled: true }]
    m.text = '本轮有回复，但没有读到配置。需要重新发起请求才能继续。'
  }
  render(id)
}
function chooseRetry(id) {
  const s = session(id)
  const list = instances[s.e].filter((x) => x.name !== s.inst)
  modal(
    '更换实例后新建会话',
    '<p class="muted">原会话保留失败记录。只复制以下请求，不转移历史和登录凭据。</p><pre>' +
      esc(s.messages[0].text) +
      '</pre><label>目标实例<select id="newinst">' +
      opts(
        list.map((x) => x.name),
        list[0]?.name
      ) +
      '</select></label><div class="row end"><button class="outline" onclick="dismiss()">取消</button><button class="main" onclick="retryAt(' +
      id +
      ')" ' +
      (list.length ? '' : 'disabled') +
      '>确认新建</button></div>'
  )
}
function retryAt(id) {
  const s = session(id),
    name = $('newinst').value
  const cfg = instances[s.e].find((x) => x.name === name)
  if (!cfg || inactive.has(s.e)) return
  const next = demoSession('调研重试 · ' + name, id)
  next.inst = name
  next.model = cfg.model
  next.effort = cfg.effort
  next.parent = id
  activate(next.id)
  begin(next, s.messages[0].text, 'report')
}
