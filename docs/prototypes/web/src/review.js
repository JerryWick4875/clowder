const annotations = new Map()
function commentsFor(s) {
  if (!annotations.has(s.id)) annotations.set(s.id, [])
  return annotations.get(s.id)
}
function turnPaths(s) {
  return new Set(
    s.messages?.flatMap((m) =>
      (m.steps || [])
        .filter((x) => x.tool === 'edit' && x.stats && !x.cancelled && !x.error)
        .map((x) => x.input.path)
    ) || []
  )
}
function changedRows(s, scope) {
  const touched = turnPaths(s)
  return docsFor(s)
    .map((d, i) => {
      if (scope === 'turn' && (!touched.has(d.name) || !d.turn)) return null
      const before = scope === 'turn' ? d.turn.before : d.baseline
      const after = scope === 'turn' ? d.turn.after : d.disk
      if (before === after) return null
      let left = 0,
        right = 0
      const rows = Diff.diffLines(before, after).flatMap((part) =>
        part.value
          .replace(/\n$/, '')
          .split('\n')
          .map((line) => ({
            text: line,
            old: part.added ? '' : ++left,
            num: part.removed ? '' : ++right,
            cls: part.added ? 'added' : part.removed ? 'removed' : ''
          }))
      )
      return {
        name: d.name,
        rows,
        i,
        plus: rows.filter((r) => r.cls === 'added').length,
        minus: rows.filter((r) => r.cls === 'removed').length
      }
    })
    .filter(Boolean)
}
function reviewPane(a, s) {
  if (inactive.has(s.e)) return '<div class="caption">环境已撤销授权</div>'
  const scope = a.scope || 'turn',
    id = a.id,
    list = changedRows(s, scope),
    notes = commentsFor(s)
  const scopeBar =
    '<div class="review-scope">' +
    [
      ['turn', '本轮变更'],
      ['work', '未提交']
    ]
      .map(
        ([k, label]) =>
          '<button class="' +
          (scope === k ? 'on' : '') +
          '" onclick="area(' +
          id +
          ").scope='" +
          k +
          '\';render()">' +
          label +
          '</button>'
      )
      .join('') +
    '<span class="fill"></span><small>' +
    list.length +
    ' 个文件</small></div>'
  const content = list
    .map((f) => {
      const stats =
        '<small class="changes"><span>+' + f.plus + '</span> <span>−' + f.minus + '</span></small>'
      const lines = f.rows
        .map((r, j) => {
          if (!a.full && !r.cls && !f.rows.slice(Math.max(0, j - 2), j + 3).some((row) => row.cls)) return ''
          const mark = notes.filter(
            (n) => n.file === f.name && n.j === j && n.scope === scope && n.line === r.text
          )
          const label = r.num || r.old
          return (
            '<div class="diff-line ' +
            r.cls +
            '">' +
            btn('plus', '批注第 ' + label + ' 行', 'annotate(' + id + ',' + f.i + ',' + j + ')', 'add-note') +
            '<i>' +
            r.old +
            '</i><i>' +
            r.num +
            '</i><b>' +
            (r.cls === 'added' ? '+' : r.cls === 'removed' ? '−' : '') +
            '</b><code>' +
            esc(r.text || ' ') +
            '</code></div>' +
            mark
              .map(
                (n) =>
                  '<button class="note-bubble" onclick="annotate(' +
                  id +
                  ',' +
                  f.i +
                  ',' +
                  j +
                  ',' +
                  notes.indexOf(n) +
                  ')">' +
                  icon('message-square-text') +
                  '<span>' +
                  esc(n.body) +
                  '</span>' +
                  icon('pencil') +
                  '</button>'
              )
              .join('')
          )
        })
        .join('')
      return (
        '<section class="review-file"><div class="rf-head">' +
        icon('file-code') +
        '<b class="fill cut">' +
        esc(f.name) +
        '</b>' +
        stats +
        btn('square-arrow-out-up-right', '打开文件', 'openFile(' + f.i + ',' + id + ',true)', 'tiny') +
        '</div>' +
        lines +
        '</section>'
      )
    })
    .join('')
  return (
    scopeBar +
    '<div class="review-label"><span class="cut">' +
    esc(scope === 'turn' ? s.name + ' · 修改快照' : s.path + ' · 工作目录') +
    '</span><button onclick="area(' +
    id +
    ').full=!area(' +
    id +
    ').full;render()">' +
    (a.full ? '只看改动' : '显示全文') +
    '</button></div><div class="review-list scroll">' +
    (content || '<div class="desk-empty">没有可展示的变更</div>') +
    '</div><div class="review-bottom"><button onclick="reviewDrafts(' +
    id +
    ')" ' +
    (!notes.length ? 'disabled' : '') +
    '>' +
    icon('messages-square') +
    notes.length +
    ' 条批注</button><span class="fill"></span><button class="send-notes main" onclick="batchComments(' +
    id +
    ')" ' +
    (!notes.length ? 'disabled' : '') +
    '>' +
    icon('message-square-plus') +
    '添加到对话</button></div>'
  )
}
function annotate(id, i, j, index) {
  const a = area(id),
    s = session(a.sid),
    notes = commentsFor(s),
    old = notes[index],
    scope = old?.scope || a.scope || 'turn'
  const f = changedRows(s, scope).find((row) => row.i === i),
    r = f?.rows[j]
  if (!old && !r) return
  const n = old || {
    scope,
    i,
    j,
    file: f.name,
    line: r.text,
    where: (r.num ? '新' : '原') + '第 ' + (r.num || r.old) + ' 行'
  }
  modal(
    index == null ? '添加行级批注' : '编辑批注',
    '<b>' +
      esc(n.file) +
      ' · ' +
      esc(n.where) +
      '</b><pre>' +
      esc(n.line) +
      '</pre><textarea id="commentText" style="width:100%;height:96px" placeholder="希望 Agent 怎么改？">' +
      esc(n.body || '') +
      '</textarea><div class="row end">' +
      (old ? '<button onclick="deleteNote(' + id + ',' + index + ')">删除</button>' : '') +
      '<button onclick="dismiss()">取消</button><button id="saveNote" class="main">保存批注</button></div>'
  )
  const input = $('commentText')
  input.focus()
  $('saveNote').onclick = () => {
    if (!input.value.trim()) return input.focus()
    n.body = input.value.trim()
    if (!old) notes.push(n)
    dismiss()
    render()
  }
  input.onkeydown = (e) => {
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) $('saveNote').click()
  }
}
function deleteNote(id, index) {
  commentsFor(session(area(id).sid)).splice(index, 1)
  dismiss()
  render()
}
function reviewDrafts(id) {
  const notes = commentsFor(session(area(id).sid))
  modal(
    '全部批注',
    notes
      .map(
        (n, k) =>
          '<button class="item" onclick="annotate(' +
          id +
          ',' +
          n.i +
          ',' +
          n.j +
          ',' +
          k +
          ')"><span class="fill cut">' +
          esc(n.file + ' · ' + n.where) +
          '<small>' +
          esc(n.body) +
          '</small></span>' +
          icon('pencil') +
          '</button>'
      )
      .join('')
  )
}
function batchComments(id) {
  const s = session(area(id).sid),
    notes = commentsFor(s)
  quote(
    s,
    notes.length + ' 条批注',
    notes
      .map(
        (n) =>
          (n.scope === 'turn' ? '本轮' : '未提交') +
          ' · ' +
          n.file +
          ' · ' +
          n.where +
          '\n' +
          n.line +
          '\n→ ' +
          n.body
      )
      .join('\n\n'),
    'messages-square',
    s.id,
    notes
  )
}
function openReview(id) {
  const s = session(id)
  const found = tiles().find((a) => a.kind === 'review' && a.sid === id)
  if (found) {
    zoom = 0
    render()
    $('pane' + found.id).scrollIntoView({ block: 'nearest' })
    return
  }
  if (ws().lab && s.id === 4 && ws().step !== 3) {
    enterLab(3)
    if (now().id !== 4) activate(4)
    return
  }
  selectResource(active, 'review', s.id)
}
function turnCard(s, m) {
  if (!m.steps?.some((x) => x.tool === 'edit' && x.stats)) return ''
  const rows = changedRows(s, 'turn')
  if (!rows.length) return ''
  return (
    '<button class="turn-card" onclick="openReview(' +
    s.id +
    ')"><span class="turn-icon">' +
    icon('file-diff') +
    '</span><span class="fill"><b>审阅本轮变更</b><small>' +
    rows.length +
    ' 个文件　' +
    rows.map((f) => esc(f.name.split('/').pop())).join(' · ') +
    '</small></span>' +
    editStats(m.steps) +
    icon('chevron-right') +
    '</button>'
  )
}
