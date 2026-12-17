function sampleFile() {
  return { name: 'latency.csv', body: csvExample, size: '示例' }
}
function samplePicture() {
  let canvas = document.createElement('canvas')
  canvas.width = 500
  canvas.height = 194
  let c = canvas.getContext('2d')
  c.fillStyle = '#202333'
  c.fillRect(0, 0, 500, 194)
  c.font = 'bold 17px sans-serif'
  c.fillStyle = '#fff'
  c.fillText('Latency  /  ms', 24, 32)
  ;[
    ['Tokyo', 238],
    ['Hong Kong', 83],
    ['Singapore', 42]
  ].forEach(([name, ms], i) => {
    let y = 72 + 43 * i
    c.fillStyle = '#ddd'
    c.font = '15px sans-serif'
    c.fillText(name, 24, y)
    c.fillText(ms, 436, y)
    c.fillStyle = ['#df9c63', '#968ceb', '#5dc5a5'][i]
    c.fillRect(125, y - 12, ms * 1.2, 12)
  })
  return { name: 'latency.png', image: canvas.toDataURL(), size: '示例' }
}
function attachMenu(id) {
  modal(
    '添加附件',
    '<p class="muted">文件只在本页预览，不上传。最多 4 份，每份 2 MB 以内。</p><button class="item outline" onclick="addFile(' +
      id +
      ',samplePicture())">' +
      icon('image') +
      '添加示例图片</button><button class="item outline" onclick="addFile(' +
      id +
      ',sampleFile())">' +
      icon('file-text') +
      '添加示例表格</button><label>从本机选择<input type="file" id="local" accept=".png,.jpg,.jpeg,.webp,.txt,.md,.csv,.tsv,.json,.yaml,.yml,.log"></label><small id="filemsg">图片或文本文件，请勿选择敏感资料。</small>'
  )
  $('local').onchange = async (e) => {
    const f = e.target.files[0],
      msg = $('filemsg')
    if (!f) return
    if (f.size > 2 * 1024 * 1024) return (msg.textContent = '文件超过 2 MB。')
    const data = { name: f.name, size: Math.max(1, Math.round(f.size / 1024)) + ' KB' }
    if (['image/png', 'image/jpeg', 'image/webp'].includes(f.type)) data.image = URL.createObjectURL(f)
    else if (/\.(txt|md|csv|tsv|json|yaml|yml|log)$/i.test(f.name)) data.body = await f.text()
    else return (msg.textContent = '此类型暂不支持预览。')
    if ($('filemsg') === msg && $('pop').open) addFile(id, data)
  }
}
function addFile(id, f) {
  let s = session(id)
  s.attachments ??= []
  if (s.attachments.length >= 4) {
    dismiss()
    note('每条消息最多添加四个附件')
    return
  }
  s.attachments.push(f)
  dismiss()
  refreshChat(s, true)
}
function attachmentHTML(s, index = -1) {
  let list = index === -1 ? s.attachments : s.messages[index].attachments
  if (!list?.length) return ''
  return (
    '<div class="attachments">' +
    list
      .map(
        (f, i) =>
          '<div class="attachment"><button onclick="inspectFile(' +
          s.id +
          ',' +
          index +
          ',' +
          i +
          ')" title="' +
          (f.ref ? '预览引用' : '预览附件') +
          '">' +
          (f.ref ? icon(f.ref) : f.image ? '<img src="' + esc(f.image) + '" alt="">' : icon('file-text')) +
          '<span class="cut">' +
          esc(f.name) +
          '</span></button>' +
          (index === -1 ? btn('x', '移除附件', 'removeFile(' + s.id + ',' + i + ')', 'tiny') : '') +
          '</div>'
      )
      .join('') +
    '</div>'
  )
}
function removeFile(id, i) {
  let s = session(id)
  s.attachments.splice(i, 1)
  refreshChat(s)
}
function inspectFile(id, index, i) {
  const s = session(id),
    file = (index === -1 ? s.attachments : s.messages[index].attachments)[i]
  if (file.ref) return showRef(file)
  if (!file.image) {
    showViewer(viewState('upload', file.name, file.body))
    return
  }
  modal(
    esc(file.name),
    '<small>' +
      file.size +
      ' · 仅本地预览</small>' +
      (file.image
        ? '<img class="fullpic" src="' + esc(file.image) + '" alt="附件预览">'
        : '<pre>' + esc(file.body) + '</pre>')
  )
}
function linkCard(id, label) {
  const s = session(id)
  return (
    '<button class="link-card" onclick="activate(' +
    id +
    ')">' +
    icon('git-branch') +
    '<span class="fill cut">' +
    esc(label) +
    ' · ' +
    esc(s.name) +
    '</span>' +
    icon('arrow-up-right') +
    '</button>'
  )
}
function editMessage(id, i) {
  const s = session(id),
    msg = s.messages[i]
  modal(
    '编辑并分叉',
    '<p class="muted">原会话不变。新会话只继承这条消息之前的对话，不继承待审批和排队任务。</p><textarea id="rewrite" style="height:135px">' +
      esc(msg.text) +
      '</textarea><div class="row end"><button class="outline" onclick="dismiss()">取消</button><button id="forkSend" class="main">新建分支并发送</button></div>'
  )
  $('forkSend').onclick = () => {
    const text = $('rewrite').value.trim()
    if (!text) return
    const child = demoSession(s.name + ' · 分支', id)
    child.parent = id
    child.messages = copy(s.messages.slice(0, i))
    for (const m of child.messages)
      if (m.steps) {
        m.streaming = false
        for (const x of m.steps)
          if (x.busy) {
            x.busy = false
            x.cancelled = true
          }
      }
    activate(child.id)
    begin(child, text, undefined, false, msg.attachments || [])
  }
}
function retryMessage(id, i) {
  const s = session(id),
    msg = s.messages[i]
  if (running(s) || s.problem || s.paused) return
  begin(s, msg.text, undefined, false, msg.attachments || [])
}
function userMessage(s, m, i) {
  const editable = !s.readonly && !s.problem && !inactive.has(s.e)
  const controls = editable
    ? btn('pencil', '编辑并分叉', 'editMessage(' + s.id + ',' + i + ')', 'tiny') +
      (!running(s) && !s.paused
        ? btn('rotate-ccw', '重新发送', 'retryMessage(' + s.id + ',' + i + ')', 'tiny')
        : '')
    : ''
  return (
    '<div class="userline"><div class="message-tools">' +
    controls +
    '</div><div class="bubble">' +
    (m.tag ? '<span class="message-tag">' + m.tag + '</span>' : '') +
    attachmentHTML(s, i) +
    esc(m.text) +
    '</div></div>'
  )
}
function sessionList(a) {
  let filter = (a.filter || '').toLowerCase(),
    group = a.group || '最近活动',
    current = now().id
  let arr = sessions.filter(
    (s) =>
      !s.archived &&
      !s.deleted &&
      (!a.starred || s.starred) &&
      [s.name, s.project, s.path, envs[s.e], users[s.e], s.inst, ...s.messages.map((m) => m.text)]
        .join(' ')
        .toLowerCase()
        .includes(filter)
  )
  arr.sort((l, r) => Number(!!r.pin) - Number(!!l.pin) || (r.latest || 0) - (l.latest || 0))
  let key = (s) =>
    s.pin
      ? '置顶'
      : group === '设备'
        ? envs[s.e]
        : group === '项目'
          ? s.project || '未关联项目'
          : group === '工作目录'
            ? s.path
            : group === '状态'
              ? labels[s.status]
              : ''
  return (
    [...new Set(arr.map(key))]
      .map(
        (k) =>
          (k ? '<div class="caption cut">' + esc(k) + '</div>' : '') +
          arr
            .filter((s) => key(s) === k)
            .map((s) => {
              const id = s.id
              return (
                '<div class="session-row ' +
                (id === current ? 'picked' : '') +
                '" oncontextmenu="event.preventDefault();sessionMenu(this.lastElementChild,' +
                id +
                ')"><button class="item" onclick="activate(' +
                id +
                ')"><i class="dot ' +
                s.status +
                '"></i><div class="fill"><div class="cut">' +
                (s.unread ? '<i class="unread"></i>' : '') +
                (s.starred ? '★ ' : '') +
                esc(s.name) +
                '</div><small class="cut">' +
                esc(envs[s.e]) +
                (envs.filter((host) => host === envs[s.e]).length > 1 ? ' / ' + users[s.e] : '') +
                ' · ' +
                (s.status === 'ok' ? esc(s.project || s.path) : labels[s.status]) +
                '</small></div><small>' +
                s.time +
                '</small></button>' +
                btn('ellipsis', '管理会话', 'sessionMenu(this,' + id + ')', 'tiny manage') +
                '</div>'
              )
            })
            .join('')
      )
      .join('') || '<div class="caption">没有匹配的会话</div>'
  )
}
function sessionMenu(el, id) {
  const s = session(id)
  menu(
    el,
    action('pencil', '重命名', 'renameChat(' + id + ')') +
      action('pin', s.pin ? '取消置顶' : '置顶', 'flip(' + id + ",'pin')") +
      action('star', s.starred ? '取消收藏' : '收藏', 'flip(' + id + ",'starred')") +
      (s.readonly || s.problem || inactive.has(s.e)
        ? ''
        : action('git-fork', '分叉为新会话', 'fork(' + id + ')')) +
      action('info', '会话信息', 'info(' + id + ')') +
      '<hr>' +
      action('archive', '归档', 'hideChat(' + id + ',false)', running(s) ? 'disabled' : '') +
      action('trash-2', '删除', 'deleteChat(' + id + ')', running(s) ? 'disabled' : '') +
      (running(s) ? '<small>执行结束后可归档或删除</small>' : '')
  )
}
function flip(id, key) {
  const s = session(id)
  s[key] = !s[key]
  render()
}
function renameChat(id) {
  const s = session(id)
  modal(
    '重命名会话',
    '<form id="rename"><input style="width:100%" id="newname" value="' +
      esc(s.name) +
      '" maxlength="80"><div class="row end"><button class="main">保存</button></div></form>'
  )
  $('newname').select()
  $('rename').onsubmit = (e) => {
    e.preventDefault()
    if ($('newname').value.trim()) {
      s.name = $('newname').value.trim()
      dismiss()
      render()
    }
  }
}
function deleteChat(id) {
  modal(
    '删除模拟会话',
    '<p>将「' +
      esc(session(id).name) +
      '」移到最近删除。可在本次体验中恢复。</p><div class="row end"><button class="outline" onclick="dismiss()">取消</button><button class="main" onclick="hideChat(' +
      id +
      ',true)">移到最近删除</button></div>'
  )
}
function hideChat(id, deleting) {
  const s = session(id)
  if (running(s)) return
  dismiss()
  const next = sessions.find((x) => x !== s && !x.archived && !x.deleted)
  if (!next) {
    note('请先新建一个会话')
    return
  }
  s.deleted = deleting
  s.archived = !deleting
  for (const w of spaces) for (const t of w.areas) if (t.kind === 'chat' && t.sid === id) t.sid = next.id
  render()
  note('已移至' + (deleting ? '最近删除' : '归档') + '，可从会话列表恢复')
}
function library() {
  const hidden = sessions.filter((s) => s.archived || s.deleted)
  modal(
    '归档与最近删除',
    hidden
      .map(
        (s) =>
          '<div class="row device"><div class="fill cut">' +
          esc(s.name) +
          '<small> · ' +
          (s.deleted ? '最近删除' : '归档') +
          '</small></div><button class="outline" onclick="restore(' +
          s.id +
          ')">恢复</button></div>'
      )
      .join('') || '<p class="muted">右击会话可以归档或删除。</p>'
  )
}
function restore(id) {
  let s = session(id)
  s.archived = s.deleted = false
  activate(id)
}
function instanceInfo(id) {
  const s = session(id)
  modal(
    '会话信息',
    '<strong>' +
      esc(s.name) +
      '</strong><pre>' +
      esc(
        [
          envs[s.e] + ' / ' + users[s.e],
          s.project || '未关联项目',
          s.path,
          'OpenCode v2.5.1 · ' + s.inst,
          s.model + ' / ' + s.effort + ' / ' + s.mode,
          labels[s.status],
          s.messages.filter((m) => m.user).length + ' 条用户消息'
        ].join('\n')
      ) +
      '</pre>' +
      (s.readonly || s.problem || inactive.has(s.e)
        ? ''
        : '<button class="outline" onclick="fork(' + id + ')">' + icon('git-fork') + '分叉为新会话</button>')
  )
}
