function selectedInside(el) {
  const selection = getSelection()
  return selection && el?.contains(selection.anchorNode) && el.contains(selection.focusNode)
    ? selection.toString()
    : ''
}
function citeLog(id) {
  const s = session(area(id).sid)
  const body = selectedInside($('pane' + id).querySelector('.console pre')) || outputFor(s)
  quote(s, '终端 · ' + body.split('\n').length + ' 行', body, 'terminal')
}
function citeDoc(id, i, recipient) {
  const a = area(id),
    s = session(a.sid),
    d = docsFor(s)[i]
  quote(s, d.name, d.disk, 'file', recipient)
}
function citeEditor(id) {
  const a = area(id),
    s = session(a.sid),
    d = docAt(a),
    cm = mountedEditors.get(id)?.cm
  let text = cm?.getSelection() || selectedInside($('pane' + id).querySelector('.viewer')),
    suffix = ''
  if (cm && text) {
    const l = cm.getCursor('from').line + 1,
      h = cm.getCursor('to')
    const last = Math.max(l, h.line + Number(h.ch !== 0))
    suffix = ':' + l + (last === l ? '' : '–' + last)
  }
  if (!text && fileKind(d.name) === 'csv') {
    const v = viewerState.get($('pane' + id).querySelector('.viewer')?.dataset.viewkey)
    if (v?.selected) return citeCells(v)
  }
  quote(s, d.name + suffix + (dirty(d) ? ' · 草稿' : ''), text || d.draft, 'file')
}
function citeCells(v) {
  const { id, i } = v.selected,
    a = area(v.owner),
    r = v.grid.rows[id]
  const col = v.header ? v.grid.rows[0].cells[i] : '列 ' + (i + 1)
  quote(
    session(a.sid),
    v.name + ' · 第 ' + (id + Number(!v.header)) + ' 行',
    col + ' = ' + (r.cells[i] || '') + '\n' + r.cells.join(' | '),
    'table'
  )
}
function dragRef(e, id, i) {
  e.dataTransfer.setData('application/x-clowder-file', id + ',' + i)
}
function dropRef(e, sid) {
  const raw = e.dataTransfer.getData('application/x-clowder-file')
  if (!raw || !/^\d+,\d+$/.test(raw)) return
  e.preventDefault()
  const [id, i] = raw.split(',').map(Number)
  if (area(id)?.kind === 'files' && docsFor(session(area(id).sid))[i]) citeDoc(id, i, sid)
}
function quote(s, name, body, kind, recipient = now().id, items = []) {
  const choices = sessions.filter(
    (t) => !t.deleted && !t.archived && !t.readonly && !t.problem && !inactive.has(t.e)
  )
  if (!choices.length || inactive.has(s.e)) return note('没有可用的对话或运行环境')
  const origin = originOf(s) + ' · ' + s.path
  modal(
    '添加到对话',
    '<div class="ref-source">' +
      icon('monitor') +
      '<span>' +
      esc(origin) +
      '</span></div><div class="ref-preview"><b>' +
      icon(kind) +
      ' ' +
      esc(name) +
      '</b><pre class="scroll">' +
      esc(body) +
      '</pre></div><label>目标会话<select id="refTarget">' +
      choices
        .map(
          (t) =>
            '<option value="' +
            t.id +
            '" ' +
            (t.id === recipient ? 'selected' : '') +
            '>' +
            esc(t.name + ' · ' + originOf(t)) +
            '</option>'
        )
        .join('') +
      '</select></label><p class="ref-rule"></p><div class="row end"><button onclick="dismiss()">取消</button><button id="addContext" class="main">加入草稿</button></div>'
  )
  const choose = $('refTarget'),
    hint = $('pop').querySelector('.ref-rule')
  choose.onchange = () => {
    const other = session(+choose.value),
      cross = other.e !== s.e
    hint.className = 'ref-rule ' + (cross ? 'warn' : '')
    hint.textContent =
      (cross
        ? '跨设备或账号 · 仅传递以上内容快照，不授予文件访问权。'
        : '引用以上内容快照，原文件变动不会更新引用。') + '发送前可检查和移除。'
  }
  choose.onchange()
  $('addContext').onclick = () => {
    const t = session(+choose.value)
    t.attachments ??= []
    if (t.attachments.length >= 8) {
      hint.textContent = '当前草稿已满，请先移除部分附件。'
      return
    }
    t.attachments.push({ name, body, source: origin, ref: kind, items: copy(items) })
    dismiss()
    const dest = tiles().find((x) => x.kind === 'chat' && x.sid === t.id)
    if (dest || !target() || now().id !== t.id || zoom) activate(t.id, dest?.id)
    else refreshChat(t, true)
    $('pane' + target()?.id)
      ?.querySelector('.compose textarea')
      ?.focus()
    note('已加入「' + t.name + '」的草稿')
  }
}
function showRef(f) {
  modal(
    '引用快照',
    '<div class="ref-source">' +
      icon(f.ref) +
      esc(f.name) +
      '</div><small>' +
      esc(f.source) +
      '</small><pre class="scroll" style="max-height:48vh">' +
      esc(f.body) +
      '</pre>'
  )
}
