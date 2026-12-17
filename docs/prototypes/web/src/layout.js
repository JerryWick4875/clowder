function topbar() {
  let tabs = spaces
    .map(
      (w, i) =>
        '<button class="' +
        (index === i ? 'chosen' : '') +
        '" aria-pressed="' +
        (index === i) +
        '" onclick="switchSpace(' +
        i +
        ')" ondblclick="editSpace(\'rename\')" title="' +
        esc(w.name) +
        '">' +
        icon(w.ico) +
        '<span style="max-width:126px" class="cut">' +
        esc(w.name) +
        '</span></button>'
    )
    .join('')
  return (
    '<nav class="top">' +
    logo +
    '<i class="sep"></i><div class="bar scroll">' +
    tabs +
    '</div>' +
    btn('plus', '新建工作空间', 'editSpace()') +
    '<div class="fill"></div><button class="demo-trigger" onclick="demoPicker()">' +
    icon('circle-play') +
    '体验清单</button><button onclick="todo()" class="layout">' +
    icon('inbox') +
    '待处理<span id="pendingCount">' +
    (waiting().length ? '<b class="badge">' + waiting().length + '</b>' : '') +
    '</span></button><span class="sep"></span><button class="ico" title="撤销布局调整" onclick="undo()" ' +
    (previous.length ? '' : 'disabled') +
    '>' +
    icon('undo-2') +
    '</button><button class="layout" onclick="workspaceMenu(this)">' +
    icon('panels-top-left') +
    '<span class="wide">工作空间</span>' +
    icon('chevron-down') +
    '</button><span class="sep"></span><div id="theme-toggle">' +
    btn('moon', '切换到深色模式', 'toggleTheme()', 'ico to-dark') +
    btn('sun', '切换到浅色模式', 'toggleTheme()', 'ico to-light') +
    '</div>' +
    btn('settings', '设置', 'settings()') +
    '<div class="avatar" title="master">M</div></nav>'
  )
}
function sidebar(a) {
  return (
    '<aside class="side scroll"><button class="main new" onclick="newChat()">' +
    icon('plus') +
    '新建会话</button><div class="row find">' +
    icon('search') +
    '<input aria-label="搜索" placeholder="搜索会话" value="' +
    esc(a.filter || '') +
    '" oninput="searchItems(' +
    a.id +
    ',this.value)"></div><button class="nav" onclick="projectList()">' +
    icon('folders') +
    '项目<span class="fill"></span>' +
    icon('chevron-right') +
    '</button><button class="nav" onclick="devices()">' +
    icon('monitor') +
    '设备<span class="fill"></span><small>' +
    onlineText() +
    ' 在线</small></button><div class="row group"><small class="fill">会话</small>' +
    btn(
      'star',
      '只看收藏',
      'area(' + a.id + ').starred=!area(' + a.id + ').starred;render()',
      a.starred ? 'tiny on' : 'tiny'
    ) +
    btn('archive', '归档与最近删除', 'library()', 'tiny') +
    pick(
      ['最近活动', '设备', '项目', '工作目录', '状态'],
      a.group || '最近活动',
      'area(' + a.id + ').group=this.value;render()',
      '会话分组'
    ) +
    '</div><div class="items" id="items' +
    a.id +
    '">' +
    items(a) +
    '</div></aside>'
  )
}
function searchItems(id, value) {
  let a = area(id)
  a.filter = value
  $('items' + id).innerHTML = items(a)
}
function devicesPanel() {
  return (
    '<div class="scroll fill"><button class="nav" onclick="devices()">' +
    icon('settings') +
    ' 管理运行环境</button>' +
    envs
      .map((e, i) =>
        inactive.has(i)
          ? ''
          : '<div class="row device"><i class="dot ok"></i><div class="fill"><strong>' +
            e +
            '</strong><small>' +
            oses[i] +
            ' · ' +
            users[i] +
            '</small><div class="muted">OpenCode v2.5.1</div></div>' +
            btn('plus', '在这台设备上新建会话', 'newChat(' + i + ",'')") +
            '</div>'
      )
      .join('') +
    '</div>'
  )
}
function pane(a) {
  let id = a.id,
    s = session(a.sid),
    [ic, title] = kinds[a.kind]
  let type =
    '<button class="type" title="切换区域内容" aria-label="切换区域内容 · ' +
    title +
    '" onclick="typeMenu(this,' +
    id +
    ')">' +
    icon(ic) +
    '<span class="label">' +
    title +
    '</span>' +
    icon('chevron-down') +
    '</button>'
  let heading = '',
    body = ''
  if (a.kind === 'chat') {
    heading =
      '<i class="sep"></i><button class="titlepick" title="切换会话" onclick="listChats(' +
      id +
      ')"><i class="dot ' +
      s.status +
      '"></i><span class="cut">' +
      esc(s.name) +
      '</span>' +
      icon('chevron-down') +
      '</button>' +
      btn('plus', '新建会话', 'focusArea(' + id + ');newChat()', 'quick')
    body = chat(s, id)
  } else if (a.kind === 'sessions') body = sidebar(a)
  else if (a.kind === 'devices') body = devicesPanel()
  else {
    heading = resourceHeading(a, s)
    body =
      a.kind === 'files'
        ? studioTree(a, s)
        : a.kind === 'terminal'
          ? terminalPane(a, s)
          : a.kind === 'review'
            ? reviewPane(a, s)
            : editorPane(a, s)
  }
  let actions = zoom
    ? btn('minimize', '还原区域', 'zoomArea(' + id + ')')
    : btn('columns-2', '左右拆分', 'split(' + id + ",'x')", 'quick') +
      btn('rows-2', '上下拆分', 'split(' + id + ",'y')", 'quick') +
      btn('maximize', '最大化区域', 'zoomArea(' + id + ')', 'zoom') +
      btn('ellipsis', '区域操作', 'areaMenu(this,' + id + ')', 'more') +
      '<span title="向内拖动拆分，拖到相邻区域合并" class="corner" onpointerdown="corner(event,' +
      id +
      ')"></span>'
  return (
    '<section class="area ' +
    (target() === a ? 'target' : '') +
    '" data-id="' +
    id +
    '" data-kind="' +
    a.kind +
    '" id="pane' +
    id +
    '" style="' +
    position(zoom ? { x: 0, y: 0, r: 100, b: 100 } : a) +
    '"><header class="ah" oncontextmenu="event.preventDefault();areaMenu({left:event.clientX,bottom:event.clientY},' +
    id +
    ')" ondblclick="if(!event.target.closest(\'button\'))zoomArea(' +
    id +
    ')">' +
    type +
    heading +
    '<span class="fill"></span>' +
    actions +
    '</header>' +
    body +
    '</section>'
  )
}
function status() {
  return (
    '<footer class="row status"><i class="dot ok"></i> 已连接 <span class="sep"></span>' +
    onlineText() +
    ' 台设备<span class="sep"></span>' +
    tiles().length +
    ' 个区域<span class="fill"></span><span class="tips">拖动分隔线调整大小　·　从右上角拖动划区</span>' +
    btn('circle-help', '划区操作说明', 'help()') +
    '<span class="fill"></span>' +
    (ws().lab ? '联动体验刷新后重置' : stored ? '布局保存在本机' : '临时布局') +
    '<span class="tag">原型 · 模拟数据</span></footer>'
  )
}
const resizeObserver = new ResizeObserver((entries) => {
  for (let e of entries) e.target.classList.toggle('compact', e.contentRect.height < 380)
})
function render(scrollId) {
  unmountDocs()
  bindPanels()
  const scrolls = {}
  document.querySelectorAll('.area').forEach((el) => {
    const item = el.querySelector('.timeline,.side,.tree,.preview')
    if (item)
      scrolls[el.dataset.id + '-' + el.dataset.kind + '-' + item.dataset.sid] = {
        top: item.scrollTop,
        end: item.scrollHeight - item.scrollTop - item.clientHeight < 4
      }
  })
  closeMenu()
  resizeObserver.disconnect()
  save()
  if (!area(zoom)) zoom = 0
  const list = zoom ? [area(zoom)] : tiles()
  let width = zoom ? 0 : Math.max(...list.map((t) => 19500 / (t.r - t.x)))
  let height = zoom ? 0 : Math.max(...list.map((t) => 17000 / (t.b - t.y)))
  $('app').innerHTML =
    topbar() +
    labGuide() +
    '<div class="stage"><div id="canvas" style="min-width:' +
    Math.ceil(width) +
    'px;min-height:' +
    Math.ceil(height) +
    'px">' +
    list.map(pane).join('') +
    (zoom ? '' : handles()) +
    '<div id="ghost" hidden></div></div></div>' +
    status()
  for (const t of list) {
    const el = $('pane' + t.id),
      item = el.querySelector('.timeline,.side,.tree,.preview')
    resizeObserver.observe(el)
    if (item) {
      item.dataset.sid = t.sid
      const prev = scrolls[t.id + '-' + t.kind + '-' + t.sid]
      if (t.kind === 'chat' && (prev?.end || scrollId === t.sid || (!prev && session(t.sid).messages.length)))
        item.scrollTop = item.scrollHeight
      else if (prev) item.scrollTop = prev.top
    }
  }
  mountDocs()
  document.querySelector('.bar .chosen').scrollIntoView({ block: 'nearest', inline: 'nearest' })
}
function selectSession(sid, dest) {
  $('pop').close()
  let t = area(dest) || target()
  if (!t) {
    const a = area(active) || tiles()[0]
    if (a.kind !== 'chat') {
      split(a.id, 'x', a.x + (a.r - a.x) * (a.kind === 'preview' ? 0.5 : 0.28), 'chat', sid)
      return
    }
    t = a
  }
  t.sid = sid
  ws().target = t.id
  if (zoom && zoom !== t.id) zoom = 0
  active = t.id
  render(sid)
  $('pane' + t.id).scrollIntoView({ block: 'nearest', inline: 'nearest' })
}
function listChats(id) {
  modal(
    '切换会话',
    sessions
      .filter((s) => !s.deleted && !s.archived)
      .map(
        (s) =>
          '<button class="item" onclick="activate(' +
          s.id +
          ',' +
          id +
          ')"><i class="dot ' +
          s.status +
          '"></i><div class="cut fill">' +
          esc(s.name) +
          '</div><small>' +
          envs[s.e] +
          '</small></button>'
      )
      .join('')
  )
}
function browse(sid) {
  selectResource(active, 'files', sid)
}
