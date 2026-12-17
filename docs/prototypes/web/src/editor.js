function editorPane(a, s) {
  if (inactive.has(s.e)) return '<div class="caption">环境已撤销授权</div>'
  const b = book(a),
    docs = docsFor(s),
    id = a.id
  if (!b.tabs.length)
    return (
      '<div class="desk-empty">从文件树打开文件<button class="outline" onclick="selectResource(' +
      id +
      ",'files'," +
      a.sid +
      ')">打开文件树</button></div>'
    )
  const d = docs[b.chosen]
  let html =
    '<div class="editor-tabs scroll">' +
    b.tabs
      .map((i) => {
        const item = docs[i],
          pinned = b.pins.includes(i)
        return (
          '<div class="etab ' +
          (i === b.chosen ? 'chosen' : '') +
          (i === b.temporary ? ' temp' : '') +
          '"><button onclick="selectTab(' +
          id +
          ',' +
          i +
          ')" title="' +
          esc(item.name) +
          '">' +
          icon(pinned ? 'pin' : fileGlyph(item.name)) +
          '<span class="cut">' +
          esc(item.name.split('/').pop()) +
          '</span><i class="dirty" ' +
          (!dirty(item) ? 'hidden' : '') +
          '></i></button>' +
          btn('x', '关闭文件', 'closeDoc(' + id + ',' + i + ')', 'tiny') +
          '</div>'
        )
      })
      .join('') +
    '</div>'
  const pinned = b.pins.includes(b.chosen)
  html +=
    '<div class="ed-bar">' +
    btn('pin', pinned ? '取消固定标签' : '固定标签', 'pinDoc(' + id + ')', 'tiny ' + (pinned ? 'on' : '')) +
    '<span class="cut ed-path" title="' +
    esc(s.path + ' / ' + d.name) +
    '">' +
    esc(d.name) +
    '</span><span class="fill"></span>' +
    btn('message-square-plus', '添加到对话', 'citeEditor(' + id + ')', 'edit-cite') +
    (d.editing
      ? btn('book-open', '预览文件内容', 'modeDoc(' + id + ',false)') +
        '<button class="save-doc" onclick="saveDoc(' +
        id +
        ')">' +
        icon('save') +
        '保存</button>'
      : '<button onclick="modeDoc(' + id + ',true)">' + icon('pencil') + '编辑</button>') +
    '</div>'
  if (outdated(d))
    html +=
      '<div class="conflict"><div class="row">' +
      icon('triangle-alert') +
      '检测到外部修改，编辑内容已保留</div><div><button class="compare-action" onclick="compareDoc(' +
      id +
      ')">查看差异</button><button onclick="reloadDoc(' +
      id +
      ')">重新加载</button><button class="keep-mine" onclick="keepDoc(' +
      id +
      ')">保留我的修改</button></div></div>'
  if (d.editing) {
    html +=
      '<div class="code-host" data-editor="' +
      id +
      '"></div><div class="code-foot"><span class="pos">行 1，列 1</span><span class="fill"></span><span class="dstatus">' +
      docStatus(d) +
      '</span><button class="lab-conflict" title="模拟 Agent 写入同一文件" onclick="externalDoc(' +
      id +
      ')">' +
      icon('bot') +
      '模拟外部修改</button></div>'
  } else {
    const v = viewState('p' + id + '-' + a.sid + '-' + b.chosen, d.name, d.draft)
    v.owner = id
    html += viewer(v)
  }
  return html
}
function docStatus(d) {
  return outdated(d) ? '版本冲突' : d.force ? '待确认覆盖' : dirty(d) ? '未保存' : '已保存'
}
function selectTab(id, i) {
  openInBook(area(id), i)
  render()
}
function pinDoc(id) {
  const b = book(area(id)),
    i = b.chosen
  if (b.pins.includes(i)) b.pins = b.pins.filter((f) => f !== i)
  else {
    b.pins.push(i)
    if (i === b.temporary) b.temporary = null
  }
  b.tabs.sort((x, y) => Number(b.pins.includes(y)) - Number(b.pins.includes(x)))
  render()
}
function modeDoc(id, edit) {
  const a = area(id),
    d = docAt(a)
  d.editing = edit
  openInBook(a, book(a).chosen, true)
  render()
  if (edit) mountedEditors.get(id)?.cm.focus()
}
function closeDoc(id, i, confirmed = false) {
  const a = area(id),
    d = docsFor(session(a.sid))[i],
    b = book(a)
  if (!confirmed && (dirty(d) || b.pins.includes(i))) {
    modal(
      '关闭 ' + esc(d.name),
      '<p>' +
        (dirty(d) ? '此文件有未保存内容。放弃后，其他区域中的同一份草稿也会重置。' : '这个标签已固定。') +
        '</p><div class="row end"><button onclick="dismiss()">取消</button><button class="outline" onclick="closeDoc(' +
        id +
        ',' +
        i +
        ',true)">' +
        (dirty(d) ? '放弃修改并关闭' : '关闭固定标签') +
        '</button>' +
        (dirty(d)
          ? '<button class="main" onclick="dismiss();modeDocAfterClose(' +
            id +
            ',' +
            i +
            ')">返回编辑</button>'
          : '') +
        '</div>'
    )
    return
  }
  dismiss()
  if (dirty(d)) {
    d.draft = d.disk
    d.base = d.revision
    d.force = false
    d.history = null
  }
  b.tabs = b.tabs.filter((n) => n !== i)
  b.pins = b.pins.filter((n) => n !== i)
  if (b.chosen === i) b.chosen = b.tabs.at(-1) ?? 0
  if (b.temporary === i) b.temporary = null
  render()
}
function modeDocAfterClose(id, i) {
  openInBook(area(id), i, true)
  modeDoc(id, true)
}
const cmSize = new ResizeObserver((entries) => {
  for (const { target: t } of entries) mountedEditors.get(+t.dataset.editor)?.cm.refresh()
})
function unmountDocs() {
  for (const { d, cm } of mountedEditors.values()) {
    d.cursor = cm.getCursor()
    d.scroll = cm.getScrollInfo().top
  }
  cmSize.disconnect()
  mountedEditors.clear()
}
function mountDocs() {
  for (const btn of document.querySelectorAll('.edit-cite'))
    if (!btn.closest('.area')?.querySelector('.code-host')) btn.onmousedown = (e) => e.preventDefault()
  for (const host of document.querySelectorAll('.code-host')) {
    const id = +host.dataset.editor,
      a = area(id),
      d = docAt(a)
    const mode =
      { ts: 'text/typescript', js: 'javascript', json: 'application/json', md: 'markdown', yaml: 'yaml' }[
        fileKind(d.name)
      ] || 'text/plain'
    host.replaceChildren()
    const cm = CodeMirror(host, {
      value: d.draft,
      mode,
      lineNumbers: true,
      tabSize: 2,
      indentUnit: 2,
      lineWrapping: true,
      viewportMargin: 14,
      extraKeys: {
        'Ctrl-S': () => saveDoc(id),
        'Cmd-S': () => saveDoc(id),
        'Ctrl-Enter': () => citeEditor(id),
        'Cmd-Enter': () => citeEditor(id)
      }
    })
    mountedEditors.set(id, { d, cm })
    cmSize.observe(host)
    if (d.history) cm.setHistory(d.history)
    cm.on('cursorActivity', () => {
      const p = cm.getCursor(),
        n = cm.getSelection().length
      $('pane' + id).querySelector('.pos').textContent = n
        ? '选中 ' + n + ' 个字符'
        : '行 ' + (p.line + 1) + '，列 ' + (p.ch + 1)
    })
    if (d.cursor) cm.setCursor(d.cursor)
    cm.scrollTo(null, d.scroll || 0)
    cm.on('change', () => {
      if (d.draft === cm.getValue()) return
      d.draft = cm.getValue()
      d.history = cm.getHistory()
      const b = book(a)
      if (b.temporary === b.chosen) b.temporary = null
      for (const [other, { cm: peer, d: item }] of mountedEditors) {
        if (d !== item) continue
        if (peer !== cm) peer.setValue(d.draft)
        const pane = $('pane' + other)
        pane.querySelector('.dstatus').textContent = docStatus(d)
        pane.querySelector('.etab.chosen .dirty').hidden = !dirty(d)
        pane.querySelector('.etab.chosen').classList.remove('temp')
      }
    })
  }
  for (const el of document.querySelectorAll('.etab.chosen'))
    el.scrollIntoView({ block: 'nearest', inline: 'nearest' })
}
function saveDoc(id, confirmed = false) {
  const d = docAt(area(id))
  if (outdated(d) || (d.force && !confirmed)) {
    modal(
      '确认覆盖外部修改',
      '<p>保存会覆盖 ' +
        esc(d.name) +
        ' 的外部版本。你可以先查看差异。</p><div class="row end"><button onclick="dismiss()">取消</button><button class="outline" onclick="compareDoc(' +
        id +
        ')">查看差异</button><button class="main confirm-write" onclick="saveDoc(' +
        id +
        ',true)">确认覆盖</button></div>'
    )
    if (outdated(d))
      $('pop').querySelector('.confirm-write').onclick = () => {
        d.base = d.revision
        saveDoc(id, true)
      }
    return
  }
  dismiss()
  d.disk = d.draft
  d.base = ++d.revision
  d.force = false
  render()
  note('已保存到模拟目录 · ' + d.name)
  mountedEditors.get(id)?.cm.focus()
}
function externalDoc(id) {
  const d = docAt(area(id))
  const n = ++d.revision
  if (fileKind(d.name) === 'json') {
    try {
      d.disk = JSON.stringify({ ...JSON.parse(d.disk), agentRevision: n }, null, 2)
    } catch {
      d.disk += '\n'
    }
  } else if (d.name.endsWith('scroll.ts'))
    d.disk =
      d.disk.replace('  if (!row) return', '  if (!row) return scrollToBottom()') + '\n// Agent revision ' + n
  else
    d.disk +=
      '\n' +
      (d.name.endsWith('csv') ? '备用节点 ' + n + ',70,0%,TCP,10:00:00,Agent' : '# Agent 修改 · 版本 ' + n)
  render()
}
function reloadDoc(id, confirmed = false) {
  const d = docAt(area(id))
  if (!confirmed && dirty(d))
    return modal(
      '重新加载',
      '<p>使用外部版本替换当前草稿？未保存的修改将丢失。</p><div class="row end"><button onclick="dismiss()">取消</button><button class="main" onclick="reloadDoc(' +
        id +
        ',true)">重新加载</button></div>'
    )
  dismiss()
  d.draft = d.disk
  d.base = d.revision
  d.history = null
  d.force = false
  render()
}
function keepDoc(id) {
  const d = docAt(area(id))
  dismiss()
  d.base = d.revision
  d.force = true
  render()
  note('已保留草稿，再次保存时确认覆盖')
}
function compareDoc(id) {
  const d = docAt(area(id))
  modal(
    '比较版本 · ' + esc(d.name),
    '<div class="compare-grid">' +
      [
        ['我的草稿', d.draft],
        ['外部版本', d.disk]
      ]
        .map(
          ([label, text], i) =>
            '<div><b>' +
            label +
            '</b><pre class="scroll">' +
            Diff.diffLines(d.draft, d.disk)
              .filter((part) => (i ? !part.removed : !part.added))
              .map(
                (part) =>
                  '<span class="' +
                  (part.added ? 'added' : part.removed ? 'removed' : '') +
                  '">' +
                  esc(part.value) +
                  '</span>'
              )
              .join('') +
            '</pre></div>'
        )
        .join('') +
      '</div><div class="row end"><button onclick="dismiss()">返回编辑</button><button class="outline" onclick="reloadDoc(' +
      id +
      ')">重新加载</button><button class="main" onclick="keepDoc(' +
      id +
      ')">保留我的修改</button></div>'
  )
  $('pop').className = 'compare-box'
}
