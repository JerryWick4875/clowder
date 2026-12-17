// Prototype setup and pairing use synthetic choices only, including the extra OS account.
const instances = envs.map((_, i) =>
  ['默认', '备用配置'].map((name, j) => ({
    name,
    profile: (i === 2 ? 'D:\\profiles\\' : '~/.config/') + (j ? 'opencode-alt' : 'opencode'),
    model: allModels[j],
    effort: 'High'
  }))
)
const inactive = new Set()
const tabsSetup = [
  ['appearance', 'sun', '外观与偏好'],
  ['devices', 'monitor', '运行环境'],
  ['instances', 'blocks', 'OpenCode 实例'],
  ['projects', 'folders', '项目目录'],
  ['account', 'user-round', '登录与身份']
]
let selectedEnv = 0
function settings(tab = 'appearance') {
  dismiss()
  const html =
    '<div class="setup"><aside><div class="row set-title">' +
    icon('settings') +
    ' 设置</div>' +
    tabsSetup
      .map(
        ([key, ic, txt]) =>
          '<button class="nav ' +
          (tab === key ? 'on' : '') +
          '" onclick="settings(\'' +
          key +
          '\')">' +
          icon(ic) +
          txt +
          '</button>'
      )
      .join('') +
    '<div class="fill"></div><small>原型 · 仅模拟配置</small></aside><section class="setup-body scroll"><div class="head"><span class="fill">' +
    tabsSetup.find((x) => x[0] === tab)[2] +
    '</span>' +
    btn('x', '返回工作台', 'dismiss()') +
    '</div><div id="settingsBody"></div></section></div>'
  $('pop').className = 'sheet'
  $('pop').innerHTML = html
  $('pop').showModal()
  if (tab === 'appearance') {
    const selected = theme === 'dark' || theme === 'light' ? theme : 'system'
    $('settingsBody').innerHTML =
      '<p class="muted">选择工作台主题，偏好保存在当前浏览器。</p><div class="appear">' +
      [
        ['light', '浅色'],
        ['dark', '深色'],
        ['system', '跟随系统']
      ]
        .map(
          ([mode, label]) =>
            '<button class="style-sample ' +
            (mode === selected ? 'chosen' : '') +
            '" onclick="chooseTheme(\'' +
            mode +
            '\')"><div class="sample ' +
            mode +
            '"><i></i><b></b><span></span></div>' +
            label +
            '</button>'
        )
        .join('') +
      '</div><h4>工作空间</h4>' +
      spaces
        .map(
          (w, i) =>
            '<button class="item" onclick="dismiss();switchSpace(' +
            i +
            ')">' +
            icon(w.ico) +
            '<span class="fill cut">' +
            esc(w.name) +
            '</span><small>' +
            w.areas.length +
            ' 个区域</small>' +
            icon('arrow-right') +
            '</button>'
        )
        .join('') +
      '<p class="muted">在顶部「工作空间」菜单中复制、重命名或恢复布局。</p>'
  } else if (tab === 'devices') envSetup()
  else if (tab === 'instances') instanceSetup()
  else if (tab === 'projects')
    $('settingsBody').innerHTML =
      '<p class="muted">同一个项目可关联多台设备上的目录。创建会话时也可以不选项目。</p>' +
      Object.keys(projects)
        .map(
          (k, i) =>
            '<div class="set-block"><div class="row"><b class="fill cut">' +
            esc(k) +
            '</b><button class="outline" onclick="projectEditor(' +
            i +
            ')">编辑</button></div>' +
            Object.entries(projects[k])
              .map(
                ([e, path]) =>
                  '<div class="row path"><small>' +
                  esc(envs[e]) +
                  ' / ' +
                  users[e] +
                  '</small><code class="cut">' +
                  esc(path) +
                  '</code></div>'
              )
              .join('') +
            '</div>'
        )
        .join('') +
      '<button class="main" onclick="projectEditor(-1)">添加项目</button>'
  else
    $('settingsBody').innerHTML =
      '<div class="row set-block"><div class="avatar">M</div><div class="fill"><b>master</b><div class="muted">内置账号 · 已登录</div></div><button class="outline" onclick="loginDemo()">预览登录页</button></div><p class="muted">仅展示内置账号的交互流程。无需输入个人信息，也不会变更真实登录状态。</p>'
}
function loginDemo() {
  $('settingsBody').innerHTML =
    '<div class="demo-login">' +
    logo +
    '<p>登录自己的工作台</p><label>账号<input readonly value="master"></label><label>密码<input readonly value="••••••••"></label><button class="main" onclick="dismiss()">模拟登录</button><p class="muted">使用预填的示例身份，不收集密码。</p></div>'
}
function chooseTheme(v) {
  theme = v
  applyTheme()
  saveTheme()
  const u = new URL(location)
  u.searchParams.delete('theme')
  history.replaceState(null, '', u)
  settings()
}
function envSetup() {
  $('settingsBody').innerHTML =
    '<div class="row"><p class="fill muted">按设备和系统账号分别接入。</p><button class="main" onclick="invitation()">' +
    icon('plus') +
    '配对环境</button></div>' +
    envs
      .map(
        (e, i) =>
          '<div class="set-block"><div class="row"><i class="dot ' +
          (inactive.has(i) ? '' : 'ok') +
          '"></i><b>' +
          esc(e) +
          '</b><small class="fill">/ ' +
          users[i] +
          '</small><small>' +
          (inactive.has(i) ? '已撤销' : '在线') +
          '</small></div><p class="muted">' +
          oses[i] +
          ' · OpenCode v2.5.1 · ' +
          instances[i].length +
          ' 个实例</p><div class="row"><button class="outline" onclick="selectedEnv=' +
          i +
          ';settings(\'instances\')">管理实例</button><span class="fill"></span>' +
          (inactive.has(i)
            ? '<button class="outline" onclick="invitation(' + i + ')">重新配对</button>'
            : '<button onclick="revokeEnv(' +
              i +
              ')">撤销授权</button><button class="outline" onclick="newChat(' +
              i +
              ",'')\">新建会话</button>") +
          '</div></div>'
      )
      .join('')
}
function invitation(existing = -1) {
  const options = [
    ['workstation', 'ops', 'Linux'],
    ['win-assistant', 'tester', 'Windows'],
    ['lab-linux', 'sandbox', 'Linux']
  ].filter(([host, user]) => !envs.some((e, i) => e === host && users[i] === user))
  if (existing === -1 && !options.length) {
    $('settingsBody').innerHTML =
      '<p>三个测试环境均已接入。可以撤销任一环境后尝试重新配对。</p><button onclick="envSetup()">返回</button>'
    return
  }
  const list = existing < 0 ? options : [[envs[existing], users[existing], oses[existing]]]
  $('settingsBody').innerHTML =
    '<button onclick="envSetup()">' +
    icon('arrow-left') +
    '环境列表</button><h3>1　生成一次性邀请</h3><div class="set-block"><span class="tag">演示邀请 · 不可用于真实配对</span><h2>DEMO · ' +
    String(Math.floor(1000 + Math.random() * 9000)) +
    '</h2><p class="muted">选择一个模拟 Daemon，代替在另一台设备上输入邀请。</p><select id="joining">' +
    list
      .map(
        ([host, user, os], i) => '<option value="' + i + '">' + host + ' / ' + user + ' · ' + os + '</option>'
      )
      .join('') +
    '</select></div><button class="main" id="simulate">模拟 Daemon 接入</button>'
  $('simulate').onclick = () => {
    const [host, user, os] = list[Number($('joining').value)]
    $('settingsBody').innerHTML =
      '<h3>2　核对设备和系统账号</h3><div class="set-block"><h3>' +
      host +
      ' / ' +
      user +
      '</h3><p>' +
      os +
      ' · OpenCode v2.5.1</p><p class="muted">确认后，这个账号会成为独立的运行环境。其他账号的授权不变。</p></div><div class="row end"><button class="outline" onclick="envSetup()">拒绝</button><button class="main" id="acceptPair">确认配对</button></div>'
    $('acceptPair').onclick = () => {
      if (existing >= 0) {
        inactive.delete(existing)
        selectedEnv = existing
      } else {
        selectedEnv = envs.length
        envs.push(host)
        users.push(user)
        oses.push(os)
        const path = os === 'Windows' ? 'D:\\dev' : '~'
        paths.push(path)
        stars.push([path])
        instances.push([
          {
            name: '默认',
            profile: os === 'Windows' ? 'D:\\profiles\\opencode' : '~/.config/opencode',
            model: allModels[0],
            effort: 'High'
          }
        ])
      }
      render()
      envSetup()
      $('settingsBody').insertAdjacentHTML(
        'afterbegin',
        '<div class="set-block notice-good">' +
          icon('circle-check') +
          ' 已配对 ' +
          host +
          ' / ' +
          user +
          '，邀请已失效。</div>'
      )
    }
  }
}
function revokeEnv(i) {
  $('settingsBody').innerHTML =
    '<h3>撤销 ' +
    esc(envs[i]) +
    ' / ' +
    users[i] +
    ' 的模拟授权？</h3><p>该环境将无法启动新会话或接收新消息。保留已有记录，其他账号不受影响。</p><div class="row end"><button onclick="envSetup()">取消</button><button id="revoke" class="main">确认撤销</button></div>'
  $('revoke').onclick = () => {
    inactive.add(i)
    for (const s of sessions.filter((s) => s.e === i)) {
      if (running(s)) finish(s, 'stop')
      if (s.problem) {
        s.problem = null
        s.status = 'unknown'
      }
      s.messages.push({ notice: '模拟授权已撤销。请核对远端的实际状态。' })
    }
    render()
    envSetup()
  }
}
function instanceSetup() {
  const i = selectedEnv
  $('settingsBody').innerHTML =
    '<select id="instanceEnv" onchange="selectedEnv=+this.value;instanceSetup()">' +
    envs
      .map(
        (e, j) =>
          '<option value="' +
          j +
          '" ' +
          (i === j ? 'selected' : '') +
          '>' +
          esc(e) +
          ' / ' +
          users[j] +
          '</option>'
      )
      .join('') +
    '</select><p class="muted">示例配置只影响此后的新会话。工具登录信息留在运行环境中。</p>' +
    instances[i]
      .map(
        (cfg, j) =>
          '<div class="set-block"><div class="row"><b class="fill cut">OpenCode · ' +
          esc(cfg.name) +
          '</b><button class="outline" onclick="instanceEditor(' +
          j +
          ')">编辑</button></div><div class="rootname">' +
          esc(cfg.profile) +
          '</div><small>' +
          esc(cfg.model) +
          ' · ' +
          cfg.effort +
          '</small></div>'
      )
      .join('') +
    '<button class="main" onclick="instanceEditor(-1)">添加实例</button>'
}
function instanceEditor(j) {
  const i = selectedEnv,
    arr = instances[i],
    cfg = arr[j] || { name: '', profile: '', model: allModels[0], effort: 'High' }
  $('settingsBody').innerHTML =
    '<form id="cfg"><label>实例名称<input required maxlength="36" id="cfgname" value="' +
    esc(cfg.name) +
    '"></label><label>配置目录<input required id="cfgpath" value="' +
    esc(cfg.profile) +
    '" placeholder="只填示例路径"></label><label>默认模型<select id="cfgmodel">' +
    opts(allModels, cfg.model) +
    '</select></label><label>思考强度<select id="cfgeffort">' +
    opts(['Low', 'Medium', 'High'], cfg.effort) +
    '</select></label><p id="cfgerr" class="warn"></p><div class="row end"><button type="button" onclick="instanceSetup()">取消</button><button class="main">保存实例</button></div></form>'
  $('cfg').onsubmit = (e) => {
    e.preventDefault()
    const name = $('cfgname').value.trim(),
      profile = $('cfgpath').value.trim()
    if (!name || !profile || arr.some((v, k) => k !== j && (name === v.name || profile === v.profile))) {
      $('cfgerr').textContent = '请填写不同的名称和配置目录。'
      return
    }
    arr[j < 0 ? arr.length : j] = { name, profile, model: $('cfgmodel').value, effort: $('cfgeffort').value }
    instanceSetup()
  }
}
function projectEditor(i) {
  const k = Object.keys(projects)[i] || '',
    existing = projects[k] || {}
  $('settingsBody').innerHTML =
    '<form id="projectForm"><label>项目名称<input id="newproject" required value="' +
    esc(k) +
    '"></label>' +
    envs
      .map(
        (e, j) =>
          '<label>' +
          esc(e) +
          ' / ' +
          users[j] +
          '<input id="root' +
          j +
          '" placeholder="留空则不关联" value="' +
          esc(existing[j] || '') +
          '"></label>'
      )
      .join('') +
    '<p class="warn" id="perror"></p><div class="row end"><button type="button" onclick="settings(\'projects\')">取消</button><button class="main">保存项目</button></div></form>'
  $('projectForm').onsubmit = (e) => {
    e.preventDefault()
    const n = $('newproject').value.trim(),
      v = {}
    envs.forEach((_, j) => {
      if ($('root' + j).value.trim()) v[j] = $('root' + j).value.trim()
    })
    if (!n || (n !== k && n in projects) || !Object.keys(v).length) {
      $('perror').textContent = '名称不能重复，至少关联一个目录。'
      return
    }
    if (k && k !== n) {
      delete projects[k]
      for (let s of sessions) if (s.project === k) s.project = n
      if (lastProject === k) lastProject = n
    }
    projects[n] = v
    render()
    settings('projects')
  }
}
function refreshEnv(e = lastEnv) {
  const k = project()
  $('env').innerHTML = envs
    .map((x, i) =>
      (!k || projects[k][i]) && !inactive.has(i)
        ? '<option value="' +
          i +
          '" ' +
          (i === e ? 'selected' : '') +
          '>' +
          esc(x) +
          ' / ' +
          users[i] +
          ' · ' +
          oses[i] +
          '</option>'
        : ''
    )
    .join('')
  const available = $('env').options.length > 0
  $('pop').querySelector('button.main').disabled = !available
  if (!available) {
    $('env').innerHTML = '<option value="">没有已授权环境</option>'
    $('inst').innerHTML = ''
    $('path').value = ''
    return
  }
  refreshPath()
}
function refreshInstance() {
  const cfg = instances[+$('env').value].find((x) => x.name === $('inst').value)
  if (cfg) {
    $('model').value = cfg.model
    $('level').value = cfg.effort
  }
}
