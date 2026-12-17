const $ = (id) => document.getElementById(id),
  esc = (v) =>
    String(v)
      .replaceAll('&', '&amp;')
      .replaceAll('<', '&lt;')
      .replaceAll('>', '&gt;')
      .replaceAll('"', '&quot;')
const icon = (n) => '<svg aria-hidden="true"><use href="#i-' + n + '"/></svg>',
  btn = (i, t, a, c = 'ico') =>
    '<button type="button" class="' +
    c +
    '" title="' +
    t +
    '" aria-label="' +
    t +
    '" onclick="' +
    a +
    '">' +
    icon(i) +
    '</button>'
const mark = '<span class="mark">' + icon('cat') + '</span>',
  logo = '<div class="logo">' + mark + 'Clowder</div>'
const envs = ['workstation-agent', 'workstation', 'win-assistant'],
  users = ['agent', 'master', 'assistant'],
  oses = ['Linux', 'Linux', 'Windows']
const paths = ['~/services/mihomo', '~/work/clowder', 'D:\\dev\\clowder'],
  projects = { 家庭网络: { 0: paths[0] }, Clowder: { 0: '~/dev/clowder', 1: paths[1], 2: paths[2] } }
const allModels = ['GPT-5.4', 'Claude Sonnet 4.6', 'Gemini 3 Pro']
let sessions = [
  [
    '家庭网络延迟排查',
    0,
    '家庭网络',
    'wait',
    '现在',
    '最近家里的网络有点慢，帮我看看代理节点的延迟。',
    '已检测 3 个节点。当前使用的东京节点延迟最高，新加坡节点最快，丢包率为 0%。'
  ],
  [
    '检查会话恢复逻辑',
    1,
    'Clowder',
    'ok',
    '8 分钟',
    '检查 Server 重启后，同一个会话能否继续使用。',
    '历史消息可以恢复。发现一条未完成的审批，恢复会话时需要重新核对它是否仍然有效。'
  ],
  [
    'Android 连接检查',
    2,
    'Clowder',
    'ok',
    '22 分钟',
    '帮我看看手机有没有连接到助理电脑。',
    '检测到一台已授权的 Android 测试设备，当前处于在线状态。'
  ],
  [
    '整理本周运维记录',
    0,
    '家庭网络',
    'ok',
    '1 小时',
    '帮我整理一下本周的运维记录。',
    '本周完成 3 次连通性检查，最近一次检测报告可以从文件面板打开。'
  ],
  [
    '优化消息列表滚动',
    1,
    'Clowder',
    'ok',
    '2 小时',
    '看一下打开历史记录时的滚动行为。',
    '建议按消息标识保留滚动位置，加载旧消息后再恢复阅读位置。'
  ],
  [
    '整理调研资料',
    1,
    '',
    'ok',
    '昨天',
    '把已有的调研资料分类。',
    '已按客户端、分布式会话和工具接入分成三组。'
  ],
  ['Windows 测试环境', 2, '', 'ok', '昨天', '检查测试用工作目录。', '已找到测试目录，可用于本地验证。']
].map(([name, e, project, status, time, q, a], id) => ({
  id,
  name,
  e,
  project,
  status,
  time,
  q,
  a,
  path: project ? projects[project][e] : oses[e] === 'Windows' ? 'D:\\dev' : '~',
  messages: [],
  draft: '',
  model: allModels[0],
  mode: 'Build',
  effort: 'High',
  inst: '默认'
}))
function opts(a, v) {
  return a.map((x) => '<option ' + (x === v ? 'selected' : '') + '>' + esc(x) + '</option>').join('')
}
function pick(a, v, action, title) {
  return (
    '<select aria-label="' +
    title +
    '" title="' +
    title +
    '" onchange="' +
    action +
    '">' +
    opts(a, v) +
    '</select>'
  )
}
function items(a) {
  return sessionList(a)
}
function context(s, secondary) {
  const offline = inactive.has(s.e) || s.status === 'offline'
  return (
    '<div class="row context"><button title="运行环境" onclick="devices()"><i class="dot ' +
    (offline ? '' : 'ok') +
    '"></i>' +
    envs[s.e] +
    '<span class="account">/ ' +
    users[s.e] +
    '</span></button><i class="sep"></i><button title="浏览文件" class="dir" onclick="browse(' +
    s.id +
    ')">' +
    icon('folder') +
    '<span class="cut">' +
    esc(s.path) +
    '</span></button><span class="fill"></span>' +
    btn('info', '会话信息', 'info(' + s.id + ')') +
    '</div>'
  )
}
function results() {
  const rows = [
    ['东京 01 · 当前', '238 ms', '6%'],
    ['香港 02', '83 ms', '1%'],
    ['新加坡 01', '42 ms', '0%']
  ]
  return (
    '<div class="table"><div class="tr"><span>代理节点</span><span>响应延迟</span><span>丢包率</span></div>' +
    rows
      .map((row) => '<div class="tr">' + row.map((v) => '<span>' + v + '</span>').join('') + '</div>')
      .join('') +
    '</div>'
  )
}
