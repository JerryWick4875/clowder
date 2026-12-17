function modal(t, body) {
  $('pop').className = ''
  $('pop').innerHTML =
    '<div class="head"><span class="fill">' +
    t +
    '</span>' +
    btn('x', '关闭', "document.getElementById('pop').close()") +
    '</div>' +
    body
  $('pop').showModal()
}
function devices() {
  settings('devices')
}
function info(id) {
  instanceInfo(id)
}
function projectList() {
  modal(
    '项目与工作目录',
    Object.keys(projects)
      .map(
        (k, i) =>
          '<div class="device"><b>' +
          esc(k) +
          '</b>' +
          Object.entries(projects[k])
            .map(
              ([e, path]) =>
                '<button class="item" onclick="newChat(' +
                e +
                ',Object.keys(projects)[' +
                i +
                '])">' +
                icon('folder') +
                '<span class="fill cut">' +
                envs[e] +
                ' / ' +
                users[e] +
                '<small>' +
                esc(path) +
                '</small></span>' +
                icon('plus') +
                '</button>'
            )
            .join('') +
          '</div>'
      )
      .join('') + '<div class="row end"><button class="main" onclick="addProject()">新建项目</button></div>'
  )
}
function addProject() {
  settings('projects')
  projectEditor(-1)
}
function newChat(e = lastEnv, k = lastProject) {
  modal(
    '新建会话',
    '<label>项目 · 可选<select id="proj" onchange="refreshEnv()">' +
      opts(['不关联项目', ...Object.keys(projects)], k) +
      '</select></label><label>设备与系统账号<select id="env" onchange="refreshPath()"></select></label><label>OpenCode 实例<select id="inst" onchange="refreshInstance()"><option>默认</option><option>备用配置</option></select></label><label>工作目录<div class="row"><input class="fill" id="path" list="recent"><datalist id="recent"></datalist>' +
      btn('folder-open', '选择目录', 'showPaths()', 'outline') +
      btn('star', '收藏当前目录', 'star()', 'outline') +
      '</div></label><div id="picker"></div><div class="row"><label class="fill">模型<select id="model">' +
      opts(allModels, now().model) +
      '</select></label><label>思考强度<select id="level">' +
      opts(['Low', 'Medium', 'High'], now().effort) +
      '</select></label><label>模式<select id="mode">' +
      opts(['Build', 'Plan'], now().mode) +
      '</select></label></div><div class="end row"><small class="fill">模拟配置 · 不会连接实际设备</small><button class="main" onclick="createChat()">开始会话</button></div>'
  )
  refreshEnv(e)
}
function project() {
  return $('proj').selectedIndex ? $('proj').value : ''
}
let dirs = [],
  stars = paths.map((p) => [p])
function refreshPath() {
  let e = Number($('env').value)
  if ($('env').value === '') return
  $('inst').innerHTML = opts(
    instances[e].map((x) => x.name),
    instances[e][0].name
  )
  refreshInstance()
  let past = sessions
    .filter((s) => s.e === e)
    .sort((a, b) => (b.latest || 0) - (a.latest || 0))
    .map((s) => s.path)
  dirs = [
    ...new Set([
      ...stars[e],
      ...past,
      ...Object.values(projects)
        .map((p) => p[e])
        .filter(Boolean),
      oses[e] === 'Windows' ? 'D:\\dev' : '~'
    ])
  ]
  $('path').value = project() ? projects[project()][e] : past[0] || paths[e]
  $('recent').innerHTML = opts(dirs, '')
  $('picker').innerHTML = ''
}
function showPaths() {
  let e = Number($('env').value)
  $('picker').innerHTML =
    '<small>收藏与最近使用</small>' +
    dirs
      .map(
        (p, i) =>
          '<button class="item" onclick="useDir(' +
          i +
          ')">' +
          icon(stars[e].includes(p) ? 'star' : 'folder') +
          '<span class="cut">' +
          esc(p) +
          '</span></button>'
      )
      .join('') +
    '<div class="row"><small>子目录</small>' +
    ['docs', 'src', 'logs']
      .map(
        (p) =>
          '<button type="button" class="outline" onclick="subDir(\'' +
          p +
          '\')">' +
          icon('folder') +
          p +
          '</button>'
      )
      .join('') +
    '</div>'
}
function subDir(k) {
  $('path').value += (oses[+$('env').value] === 'Windows' ? '\\' : '/') + k
}
function useDir(i) {
  $('path').value = dirs[i]
  $('picker').innerHTML = ''
}
function star() {
  let e = Number($('env').value),
    p = $('path').value.trim()
  if (!p) return
  stars[e] = stars[e].includes(p) ? stars[e].filter((x) => x !== p) : [...stars[e], p]
  if (!dirs.includes(p)) dirs.push(p)
  showPaths()
}
function createChat() {
  if (!$('env').value) return
  let e = Number($('env').value),
    k = project(),
    id = sessions.length
  if (!$('path').value.trim()) return $('path').focus()
  lastProject = k
  lastEnv = e
  sessions.push({
    id,
    e,
    name: '新会话',
    status: 'idle',
    project: k,
    path: $('path').value.trim(),
    inst: $('inst').value,
    mode: $('mode').value,
    model: $('model').value,
    effort: $('level').value,
    draft: '',
    messages: [],
    queue: [],
    msgSeq: 0,
    round: 0,
    time: '刚刚',
    latest: Date.now()
  })
  activate(id)
  document.querySelector('.target textarea')?.focus()
}
