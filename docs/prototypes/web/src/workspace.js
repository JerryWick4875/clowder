const kinds = {
  sessions: ['messages-square', '会话列表'],
  chat: ['message-square', '对话'],
  files: ['folder-tree', '文件树'],
  preview: ['file-code', '编辑器'],
  terminal: ['terminal', '终端'],
  review: ['file-diff', '变更审阅'],
  devices: ['monitor', '设备']
}
let uid = 0
const tile = (kind, x, y, r, b, sid = 0) => ({ id: ++uid, kind, x, y, r, b, sid, file: 0 })
const presets = [
  {
    name: '日常',
    ico: 'messages-square',
    areas: [tile('sessions', 0, 0, 20, 100), tile('chat', 20, 0, 100, 100)]
  },
  {
    name: '开发',
    ico: 'code-xml',
    areas: [
      tile('files', 0, 0, 20, 100, 1),
      tile('preview', 20, 0, 56, 100, 1),
      tile('chat', 56, 0, 100, 100, 1)
    ]
  },
  {
    name: '运维',
    ico: 'activity',
    areas: [
      tile('sessions', 0, 0, 21, 59),
      tile('devices', 0, 59, 21, 100),
      tile('chat', 21, 0, 72, 100),
      tile('files', 72, 0, 100, 37),
      tile('preview', 72, 37, 100, 100)
    ]
  },
  {
    name: '调研',
    ico: 'notebook-text',
    areas: [tile('chat', 0, 0, 52, 100, 5), tile('preview', 52, 0, 100, 100, 5)]
  }
]
const copy = (o) => JSON.parse(JSON.stringify(o))
const storeKey = 'clowder.prototype.workspaces.v1'
const folderSamples = []
let spaces = copy(presets),
  index = 0,
  zoom = 0,
  active = 0,
  previous = [],
  timer,
  drag = null,
  stored = true
try {
  let saved = JSON.parse(localStorage.getItem(storeKey))
  if (saved?.spaces?.length) {
    spaces = saved.spaces
    index = saved.index
    if (Array.isArray(saved.folderSamples)) folderSamples.push(...saved.folderSamples)
    uid = Math.max(uid, ...spaces.flatMap((w) => w.areas.map((a) => a.id)))
    for (let w of spaces) for (let a of w.areas) if (!sessions[a.sid] && !folderSamples[-a.sid - 1]) a.sid = 0
  }
} catch {
  stored = false
}
const ws = () => spaces[index],
  tiles = () => ws().areas,
  area = (id) => tiles().find((a) => a.id === id)
const session = (id) => (id < 0 ? extraSession(id) || sessions[0] : sessions[id] || sessions[0]),
  target = () =>
    tiles().find((a) => a.kind === 'chat' && a.id === ws().target) || tiles().find((a) => a.kind === 'chat'),
  now = () => session(target()?.sid || 0),
  waiting = () => sessions.filter(pending)
let lastProject = '',
  lastEnv = 0
function save() {
  try {
    const normal = spaces.filter((w) => !w.lab)
    if (!ws()?.lab && normal.length)
      localStorage.setItem(
        storeKey,
        JSON.stringify({ spaces: normal, index: normal.indexOf(ws()), folderSamples })
      )
    stored = true
  } catch {
    stored = false
  }
}
function checkpoint() {
  previous.push(copy({ spaces, index }))
  if (previous.length > 40) previous.shift()
}
function undo() {
  if (!previous.length) return
  ;({ spaces, index } = previous.pop())
  zoom = 0
  render()
  note('已撤销上一次布局调整')
}
function note(t) {
  clearTimeout(timer)
  $('hint').textContent = t
  $('hint').hidden = false
  timer = setTimeout(() => ($('hint').hidden = true), 2300)
}
function closeMenu() {
  $('menu').hidden = true
  ghost()
}
function menu(anchor, html) {
  const m = $('menu')
  m.innerHTML = html
  m.hidden = false
  let rect = anchor.getBoundingClientRect ? anchor.getBoundingClientRect() : anchor
  m.style.left = Math.max(6, Math.min(rect.left, innerWidth - m.offsetWidth - 8)) + 'px'
  m.style.top = Math.max(6, Math.min(rect.bottom + 5, innerHeight - m.offsetHeight - 8)) + 'px'
}
const action = (ic, text, call, extra = '', suffix = '') =>
  '<button ' +
  extra +
  ' onclick="closeMenu();' +
  call +
  '">' +
  icon(ic) +
  esc(text) +
  '<span class="fill"></span>' +
  suffix +
  '</button>'
function typeMenu(el, id) {
  menu(
    el,
    '<div class="caption">区域内容</div>' +
      Object.entries(kinds)
        .map(([k, [ic, label]]) =>
          action(
            ic,
            label,
            'changeKind(' + id + ",'" + k + "')",
            '',
            area(id).kind === k ? icon('check') : ''
          )
        )
        .join('')
  )
}
function changeKind(id, k) {
  let a = area(id)
  if (k === a.kind) return
  checkpoint()
  if (a.kind === 'sessions' || a.kind === 'devices') a.sid = now().id
  if (a.sid < 0 && k === 'chat') a.sid = now().id
  a.kind = k
  if (k === 'chat') ws().target = id
  render()
}
function focusArea(id) {
  active = id
  if (area(id)?.kind === 'chat' && ws().target !== id) {
    ws().target = id
    document.querySelectorAll('.area').forEach((el) => el.classList.toggle('target', +el.dataset.id === id))
    for (let a of tiles()) if ($('items' + a.id)) $('items' + a.id).innerHTML = items(a)
    save()
    if (tiles().some((t) => isResource(t) && !t.pinned && t.sid !== now().id)) {
      unmountDocs()
      bindPanels()
      for (const t of tiles().filter((x) => isResource(x) && !x.pinned)) {
        const el = $('pane' + t.id)
        if (el) {
          el.outerHTML = pane(t)
          resizeObserver.observe($('pane' + t.id))
        }
      }
      mountDocs()
    }
  }
}
function zoomArea(id) {
  zoom = zoom ? 0 : id
  render()
  if (!zoom) $('pane' + id)?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
}
function switchSpace(i) {
  index = i
  zoom = 0
  active = 0
  render()
}
function workspaceMenu(el) {
  menu(
    el,
    '<div class="caption">当前工作空间</div>' +
      action('pencil', '重命名', "editSpace('rename')") +
      action('copy', '复制工作空间', "editSpace('copy')") +
      action('rotate-ccw', '恢复初始布局', 'resetSpace()') +
      action('trash-2', '移除工作空间', 'removeSpace()', spaces.length === 1 ? 'disabled' : '') +
      '<hr>' +
      action('undo-2', '撤销布局调整', 'undo()', !previous.length ? 'disabled' : '') +
      action('circle-help', '划区操作说明', 'help()')
  )
}
function editSpace(mode = 'new') {
  const name =
    mode === 'rename' ? ws().name : mode === 'copy' ? ws().name + ' 副本' : '工作空间 ' + (spaces.length + 1)
  modal(
    mode === 'rename' ? '重命名工作空间' : mode === 'copy' ? '复制工作空间' : '新建工作空间',
    '<form id="workspaceForm"><label>名称<input id="wname" maxlength="20" required value="' +
      esc(name) +
      '"></label>' +
      (mode === 'new'
        ? '<label>初始布局<select id="base"><option>单个对话区域</option><option>复制当前布局</option>' +
          presets.map((w) => '<option>' + w.name + '</option>').join('') +
          '</select></label>'
        : '') +
      '<div class="row end"><button class="main">' +
      (mode === 'rename' ? '保存' : '创建') +
      '</button></div></form>'
  )
  $('wname').select()
  $('workspaceForm').onsubmit = (e) => {
    e.preventDefault()
    let name = $('wname').value.trim()
    if (!name || spaces.some((w, i) => w.name === name && (mode !== 'rename' || i !== index))) {
      $('wname').setCustomValidity('请填写不同的名称')
      $('wname').reportValidity()
      $('wname').setCustomValidity('')
      return
    }
    checkpoint()
    if (mode === 'rename') ws().name = name
    else {
      let b = mode === 'copy' ? 1 : $('base').selectedIndex
      let areas =
        b === 0 ? [tile('chat', 0, 0, 100, 100, now().id)] : copy(b === 1 ? tiles() : presets[b - 2].areas)
      for (let a of areas) a.id = ++uid
      spaces.push({ name, areas, ico: 'layout-dashboard', initial: copy(areas) })
      index = spaces.length - 1
    }
    $('pop').close()
    switchSpace(index)
  }
}
function resetSpace() {
  checkpoint()
  ws().areas = copy(ws().initial || presets.find((p) => p.ico === ws().ico).areas)
  delete ws().target
  switchSpace(index)
  note('已恢复初始布局，可撤销')
}
function removeSpace() {
  if (spaces.length < 2) return
  checkpoint()
  spaces.splice(index, 1)
  switchSpace(Math.max(0, index - 1))
  note('工作空间已移除，会话仍保留，可撤销')
}
function help() {
  modal(
    '工作空间与区域',
    '<p>顶部切换工作空间，点 ＋ 新建。当前浏览器会保存区域和分隔线位置，模拟消息刷新后重置。</p><p>点区域左上角选择内容。点右上角的 ••• 或右击标题栏，可以左右拆分、上下拆分或合并相邻区域。</p><p>从区域右上角三角向内拖动可划区，拖到相邻区域可合并。拖动分隔线调整大小，双击分隔线平分。合并时保留起始区域的内容。</p><p>点对话标题可单独切换会话。左侧列表在上次选中的对话区域打开会话。</p><p>双击区域标题栏空白处可最大化，按 Esc 还原。使用顶部的撤销按钮恢复上次布局。</p>'
  )
}
function position(a) {
  return 'left:' + a.x + '%;top:' + a.y + '%;width:' + (a.r - a.x) + '%;height:' + (a.b - a.y) + '%'
}
function ghost(rect, text) {
  const g = $('ghost')
  if (!g) return
  g.hidden = !rect
  if (rect) {
    g.style.cssText = position(rect)
    g.innerHTML = '<span>' + esc(text) + '</span>'
  }
}
const overlap = (a, b, l, h) => Math.min(a[h], b[h]) - Math.max(a[l], b[l])
function neighbors(a) {
  return tiles()
    .filter((b) => b !== a)
    .flatMap((b) => {
      if ((a.r === b.x || a.x === b.r) && overlap(a, b, 'y', 'b') > 0)
        return [{ b, dir: a.r === b.x ? '右' : '左', axis: 'x' }]
      if ((a.b === b.y || a.y === b.b) && overlap(a, b, 'x', 'r') > 0)
        return [{ b, dir: a.b === b.y ? '下' : '上', axis: 'y' }]
      return []
    })
}
function geometry(a, b, axis) {
  let [l, h, u, v] = axis === 'x' ? ['x', 'r', 'y', 'b'] : ['y', 'b', 'x', 'r']
  let lo = Math.max(a[u], b[u]),
    hi = Math.min(a[v], b[v])
  const rest = []
  for (const p of [a, b]) {
    if (p[u] < lo) rest.push({ ...p, [v]: lo })
    if (p[v] > hi) rest.push({ ...p, [u]: hi })
  }
  return { merged: { ...a, [l]: Math.min(a[l], b[l]), [h]: Math.max(a[h], b[h]), [u]: lo, [v]: hi }, rest }
}
function canJoin(a, b, axis) {
  const { merged, rest } = geometry(a, b, axis)
  return rest.length <= 1 && [merged, ...rest].every((t) => t.r - t.x >= 3 && t.b - t.y >= 4)
}
function joinPreview(id, to) {
  const a = area(id),
    n = neighbors(a).find((n) => n.b.id === to)
  if (n && canJoin(a, n.b, n.axis)) ghost(geometry(a, n.b, n.axis).merged, '保留' + kinds[a.kind][1])
}
function join(id, to) {
  const a = area(id),
    n = neighbors(a).find((n) => n.b.id === to)
  if (!n || !canJoin(a, n.b, n.axis)) return
  const { merged, rest } = geometry(a, n.b, n.axis)
  checkpoint()
  ws().areas = tiles()
    .filter((t) => t !== a && t !== n.b)
    .concat(
      merged,
      rest.map((t) => ({ ...t, id: ++uid }))
    )
  if (a.kind === 'chat') ws().target = id
  zoom = 0
  render()
  note('已合并，可撤销')
}
function bounds(a, axis) {
  const end = axis === 'x' ? 'r' : 'b',
    len = axis === 'x' ? $('canvas').clientWidth : $('canvas').clientHeight
  const min = Math.min((a[end] - a[axis]) / 2, ((axis === 'x' ? 210 : 186) * 100) / len)
  return [a[axis] + min, a[end] - min]
}
function splitRect(a, axis, val) {
  const end = axis === 'x' ? 'r' : 'b'
  let cut = val ?? (a[axis] + a[end]) / 2,
    [lo, hi] = bounds(a, axis)
  cut = Math.round(Math.max(lo, Math.min(hi, cut)) * 1000) / 1000
  return [
    { ...a, [end]: cut },
    { ...a, [axis]: cut }
  ]
}
function split(id, axis, val, kind, sid, file = 0) {
  let a = area(id),
    [left, right] = splitRect(a, axis, val)
  if (right.r - right.x < 3 || right.b - right.y < 4) {
    note('这个区域已经很小，请先扩大区域')
    return
  }
  checkpoint()
  zoom = 0
  Object.assign(a, left)
  right.id = ++uid
  right.kind = kind || a.kind
  right.file = file
  if (sid !== undefined) {
    right.sid = sid
    right.pinned = !target() || !sameRoot(now(), session(sid))
  } else if (right.kind === 'chat')
    right.sid =
      sessions.find((s) => !tiles().some((t) => t.kind === 'chat' && t.sid === s.id))?.id ?? right.sid
  tiles().push(right)
  if (right.kind === 'chat') ws().target = right.id
  render()
  const pane = $('pane' + right.id)
  pane.scrollIntoView({ block: 'nearest', inline: 'nearest' })
  if (!kind) typeMenu(pane.querySelector('.type'), right.id)
}
function closePlan(a) {
  let near = neighbors(a)
  for (let dir of ['右', '左', '下', '上']) {
    let targets = near.filter((n) => n.dir === dir).map((n) => n.b)
    let [l, h, key, value] =
      dir === '右'
        ? ['y', 'b', 'x', a.x]
        : dir === '左'
          ? ['y', 'b', 'r', a.r]
          : dir === '下'
            ? ['x', 'r', 'y', a.y]
            : ['x', 'r', 'b', a.b]
    if (targets.length && targets.every((t) => t[l] >= a[l] && t[h] <= a[h])) return { targets, key, value }
  }
}
function closeArea(id) {
  const a = area(id),
    plan = closePlan(a)
  if (!plan) return
  checkpoint()
  for (let t of plan.targets) t[plan.key] = plan.value
  ws().areas = tiles().filter((t) => t !== a)
  active = 0
  render()
  note('区域已关闭，会话仍保留')
}
function areaMenu(el, id) {
  if (zoom) return menu(el, action('minimize', '还原区域', 'zoomArea(' + id + ')'))
  let a = area(id),
    near = neighbors(a).filter((n) => canJoin(a, n.b, n.axis))
  menu(
    el,
    '<div class="caption">调整区域</div>' +
      action('columns-2', '左右拆分', 'split(' + id + ",'x')") +
      action('rows-2', '上下拆分', 'split(' + id + ",'y')") +
      action('maximize', '最大化区域', 'zoomArea(' + id + ')') +
      (closePlan(a) ? action('x', '关闭区域', 'closeArea(' + id + ')') : '') +
      (near.length
        ? '<hr><div class="caption">向相邻区域合并 · 保留本区</div>' +
          near
            .map(({ b, dir }) =>
              action(
                'arrow-' + { 左: 'left', 右: 'right', 上: 'up', 下: 'down' }[dir],
                dir + '侧 · ' + kinds[b.kind][1],
                'join(' + id + ',' + b.id + ')',
                'onmouseenter="joinPreview(' + id + ',' + b.id + ')" onmouseleave="ghost()"'
              )
            )
            .join('')
        : '')
  )
}
function sashes() {
  let divs = []
  for (let axis of ['x', 'y']) {
    const [end, u, v] = axis === 'x' ? ['r', 'y', 'b'] : ['b', 'x', 'r']
    for (let pos of new Set(
      tiles()
        .map((t) => t[end])
        .filter((p) => p < 100)
    )) {
      let parts = tiles()
        .filter((t) => t[axis] === pos || t[end] === pos)
        .sort((a, b) => a[u] - b[u])
      let group
      for (let t of parts) {
        if (!group || t[u] >= group.hi) {
          group = { pos, axis, end, lo: t[u], hi: t[v], items: [] }
          divs.push(group)
        }
        group.hi = Math.max(group.hi, t[v])
        group.items.push(t)
      }
    }
  }
  return divs
}
let edges = []
function handles() {
  edges = sashes()
  return edges
    .map(
      ({ axis, pos, lo, hi }, i) =>
        '<div role="separator" tabindex="0" aria-label="拖动调整区域" aria-orientation="' +
        (axis === 'x' ? 'vertical' : 'horizontal') +
        '" class="sash ' +
        axis +
        '" data-edge="' +
        i +
        '" style="' +
        (axis === 'x'
          ? 'left:' + pos + '%;top:' + lo + '%;height:'
          : 'top:' + pos + '%;left:' + lo + '%;width:') +
        (hi - lo) +
        '%" onpointerdown="startResize(event,' +
        i +
        ')" ondblclick="equalize(' +
        i +
        ')" onkeydown="stepSize(event,' +
        i +
        ')"></div>'
    )
    .join('')
}
function setPosition(edge, val) {
  const { axis, end, items, pos } = edge
  let size = axis === 'x' ? $('canvas').clientWidth : $('canvas').clientHeight
  let min = ((axis === 'x' ? 195 : 170) * 100) / size
  let low = Math.max(...items.filter((t) => t[end] === pos).map((t) => t[axis]))
  let high = Math.min(...items.filter((t) => t[axis] === pos).map((t) => t[end]))
  let cut = Math.min(Math.max(high - min, pos), Math.max(Math.min(low + min, pos), val ?? (low + high) / 2))
  let snap = tiles()
    .flatMap((t) => [t[axis], t[end]])
    .find((p) => p !== pos && p >= low + min && p <= high - min && Math.abs(cut - p) * size < 500)
  cut = snap ?? parseFloat(cut.toFixed(3))
  for (let t of items) t[t[end] === pos ? end : axis] = cut
  edge.pos = cut
}
function equalize(i) {
  checkpoint()
  setPosition(edges[i])
  render()
}
function stepSize(e, i) {
  let edge = edges[i],
    delta = (edge.axis === 'x' ? { ArrowLeft: -2, ArrowRight: 2 } : { ArrowUp: -2, ArrowDown: 2 })[e.key]
  if (delta) {
    e.preventDefault()
    checkpoint()
    setPosition(edge, edge.pos + delta)
    render()
    document.querySelector('[data-edge="' + i + '"]')?.focus()
  }
}
function startDrag(e, data, cursor) {
  if (e.button !== 0) return
  closeMenu()
  e.preventDefault()
  drag = {
    ...data,
    x: e.clientX,
    y: e.clientY,
    pointer: e.pointerId,
    rect: $('canvas').getBoundingClientRect()
  }
  e.currentTarget.setPointerCapture(e.pointerId)
  document.body.classList.add('moving')
  document.body.style.cursor = cursor
}
function startResize(e, i) {
  startDrag(
    e,
    { edge: edges[i], el: e.currentTarget, base: copy(tiles()) },
    edges[i].axis === 'x' ? 'col-resize' : 'row-resize'
  )
}
function corner(e, id) {
  startDrag(e, { id }, 'crosshair')
}
function moving(e) {
  if (!drag || drag.pointer !== e.pointerId) return
  let x = ((e.clientX - drag.rect.left) * 100) / drag.rect.width,
    y = ((e.clientY - drag.rect.top) * 100) / drag.rect.height
  if (!drag.moved && Math.hypot(e.clientX - drag.x, e.clientY - drag.y) < 5) return
  drag.moved = true
  if (drag.edge) {
    let d = drag.edge
    setPosition(d, d.axis === 'x' ? x : y)
    for (let a of d.items) $('pane' + a.id).style.cssText = position(a)
    drag.el.style[d.axis === 'x' ? 'left' : 'top'] = d.pos + '%'
    drag.el.classList.add('drag')
    return
  }
  let a = area(drag.id),
    b = tiles().find((t) => x >= t.x && y >= t.y && x < t.r && y < t.b)
  drag.action = null
  ghost()
  if (b === a) {
    let axis = (a.r - x) / (a.r - a.x) > (y - a.y) / (a.b - a.y) ? 'x' : 'y'
    const val = axis === 'x' ? x : y
    ghost(splitRect(a, axis, val)[1], axis === 'x' ? '左右拆分' : '上下拆分')
    drag.action = () => split(a.id, axis, val)
  } else if (b) {
    let n = neighbors(a).find((n) => n.b === b)
    if (n && canJoin(a, b, n.axis)) {
      joinPreview(a.id, b.id)
      drag.action = () => join(a.id, b.id)
    }
  }
}
function endDrag(cancel = false) {
  const d = drag
  if (!d) return
  drag = null
  document.body.classList.remove('moving')
  document.body.style.cursor = ''
  ghost()
  if (d.edge && d.moved) {
    let next = tiles()
    ws().areas = d.base
    if (!cancel) {
      checkpoint()
      ws().areas = next
    }
    render()
  } else if (!cancel && d.id) {
    if (d.action) d.action()
    else if (!d.moved) areaMenu($('pane' + d.id).querySelector('.more'), d.id)
  }
}
window.addEventListener('pointermove', moving)
window.addEventListener('pointerup', () => endDrag())
window.addEventListener('pointercancel', () => endDrag(true))
window.addEventListener('blur', () => endDrag(true))
document.addEventListener(
  'pointerdown',
  (e) => {
    if (!e.target.closest('#menu')) closeMenu()
    let tile = e.target.closest('.area')
    if (tile) focusArea(+tile.dataset.id)
  },
  true
)
document.addEventListener('focusin', (e) => {
  let parent = e.target.closest('.area')
  if (parent) focusArea(+parent.dataset.id)
})
