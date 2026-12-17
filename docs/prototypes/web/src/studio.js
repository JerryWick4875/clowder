// A temporary workspace for comparing host binding, editing, handoff and review.
// Files, terminals and changes are all in-memory examples; no remote execution.
const trialSteps = [
  ['跨设备', '切换右侧会话，观察文件树和编辑器。下方终端固定在 Windows。'],
  ['编辑冲突', '先改几行，再模拟 Agent 写入同一文件，比较两个版本。'],
  ['引用上下文', '选中代码或终端输出，点「添加到对话」。可以合并多条引用后再发送。'],
  ['审阅变更', '点行号旁的 ＋ 添加批注，收集多处反馈后一起发给 Agent。']
]
const resourceKinds = ['preview', 'files', 'review', 'terminal']
const isResource = (a) => resourceKinds.includes(a.kind)
const originOf = (s) => envs[s.e] + ' / ' + users[s.e]
const placeOf = (s) => JSON.stringify([envs[s.e], users[s.e], s.path])
const sameRoot = (s, t) => placeOf(s) === placeOf(t)
const codePair = [
  {
    name: 'src/list.ts',
    before: `import { capture, restorePosition } from "./scroll"

export function renderList(list: HTMLElement) {
  const anchor = items[0]
  const oldCount = list.childElementCount
  list.replaceChildren(...renderMessages())
  if (oldCount > 0) {
    restorePosition(list, anchor)
  }
}`
  },
  {
    name: 'src/scroll.ts',
    before: `// Keep the reader's place when history loads.
export type Anchor = {
  id: string
  offset: number
}

export function restorePosition(
  list: HTMLElement,
  anchor: Anchor | null
) {
  scrollToBottom()
}

function restore(anchor: Anchor) {
  const row = document.getElementById(anchor.id)
  if (!row) return
  row.scrollIntoView({ block: "start" })
  window.scrollBy(0, -anchor.offset)
}

function scrollToBottom() {
  window.scrollTo(0, document.body.scrollHeight)
}`
  }
]
codePair[0].after = codePair[0].before.replace('items[0]', 'firstVisible(items)')
codePair[1].after = codePair[1].before.replace(
  '  scrollToBottom()',
  '  if (anchor) restore(anchor)\n  else scrollToBottom()'
)
const spacesData = new Map(),
  draftsByPanel = new Map(),
  mountedEditors = new Map()
const extraSession = (id) => folderSamples[-id - 1]
function addRoot(e, path) {
  const dirs = [...sessions, ...folderSamples]
  const existing = dirs.find((s) => s.e === e && s.path === path)
  if (existing) return existing.id
  const s = { id: -folderSamples.length - 1, e, path, project: '', mode: 'Build' }
  folderSamples.push(s)
  return s.id
}
function sampleDirs(e) {
  const windows = oses[e] === 'Windows'
  const roots = windows ? ['D:\\dev', 'D:\\dev\\clowder', 'D:\\logs'] : ['~', '~/work/clowder', '~/logs']
  return [
    ...new Set([
      ...sessions.filter((s) => s.e === e).map((s) => s.path),
      ...Object.values(projects)
        .map((p) => p[e])
        .filter(Boolean),
      ...roots
    ])
  ]
}
function docsFor(s) {
  const key = placeOf(s)
  if (!spacesData.has(key)) {
    const files = seedFiles(s)
    if (s.project === 'Clowder' || /clowder$/.test(s.path)) {
      files.push(...codePair.map((row) => [row.name, row.after]))
    }
    const docs = files.map(([name, body], i) => {
      let baseline = body
      if (name === 'README.md' && s.project === 'Clowder') baseline = body.split('##')[0].trimEnd()
      const turn = codePair.find((x) => x.name === name)
      return {
        name,
        disk: body,
        draft: body,
        baseline: turn?.before ?? baseline,
        revision: 1,
        base: 1,
        turn,
        editing: !!turn,
        history: null
      }
    })
    spacesData.set(key, docs)
  }
  return spacesData.get(key)
}
function files(s) {
  return docsFor(s).map((d) => [d.name, d.disk])
}
function book(a) {
  const s = session(a.sid),
    key = a.id + '-' + placeOf(s)
  let b = draftsByPanel.get(key)
  if (!b) {
    const file = docsFor(s)[a.file] ? a.file : 0
    b = { tabs: [file], chosen: file, pins: [], temporary: file }
    draftsByPanel.set(key, b)
  }
  return b
}
function docAt(a) {
  return docsFor(session(a.sid))[book(a).chosen]
}
function openInBook(a, i, permanent = false) {
  const b = book(a),
    docs = docsFor(session(a.sid))
  if (!docs[i]) return
  if (!b.tabs.includes(i)) {
    const tmp = b.temporary,
      old = docs[tmp]
    if (!permanent && old && !dirty(old) && b.tabs.includes(tmp) && !b.pins.includes(tmp))
      b.tabs.splice(b.tabs.indexOf(tmp), 1, i)
    else b.tabs.push(i)
    if (!permanent) b.temporary = i
  }
  if (permanent && b.temporary === i) b.temporary = null
  b.chosen = i
  a.file = i
}
function dirty(d) {
  return d.draft !== d.disk
}
function outdated(d) {
  return d.base !== d.revision
}
function labGuide() {
  if (!ws().lab) return ''
  const step = ws().step
  return (
    '<div class="lab-guide">' +
    trialSteps
      .map(
        ([label], i) =>
          '<button class="' +
          (i === step ? 'on' : '') +
          '" onclick="enterLab(' +
          i +
          ')"><i>' +
          (i + 1) +
          '</i>' +
          label +
          '</button>'
      )
      .join('') +
    '<span class="guide-copy cut">' +
    trialSteps[step][1] +
    '</span><span class="fill"></span>' +
    (step === 0
      ? '<button class="outline" onclick="quickHost()">' + icon('arrow-left-right') + '切换会话</button>'
      : '') +
    '<small>模拟环境</small></div>'
  )
}
function quickHost() {
  activate(now().id === 4 ? 0 : 4)
}
function enterLab(step = 0) {
  dismiss()
  let i = spaces.findIndex((w) => w.lab)
  if (i < 0) {
    i = spaces.length
    spaces.push({ lab: true, name: '联动体验', ico: 'panels-top-left', areas: [], examples: {} })
  }
  const w = spaces[i]
  if (!w.examples[step]) {
    let list = [
      tile('files', 0, 0, 19, 100, 4),
      tile(step === 3 ? 'review' : 'preview', 19, 0, 64, step === 3 ? 100 : 69, 4),
      tile('chat', 64, 0, 100, 100, 4)
    ]
    if (step !== 3) {
      const t = tile('terminal', 19, 69, 64, 100, 2)
      t.pinned = true
      list.push(t)
      const i = docsFor(session(4)).findIndex((x) => x.name === 'src/scroll.ts')
      if (i >= 0) {
        const b = book(list[1])
        b.tabs = [0, i]
        b.chosen = i
        b.temporary = null
        b.pins = [0]
        docsFor(session(4))[i].editing = true
        list[0].file = i
        list[1].file = i
      }
    }
    w.examples[step] = list
  }
  w.areas = w.examples[step]
  w.initial = copy(w.areas)
  w.step = step
  w.target = w.areas.find((a) => a.kind === 'chat')?.id
  switchSpace(i)
}
function bindPanels() {
  for (const a of tiles().filter(isResource)) {
    if (a.pinned || !target()) continue
    const next = now()
    if (!sameRoot(session(a.sid), next)) a.file = 0
    a.sid = next.id
  }
}
function resourceHeading(a, s) {
  const text = originOf(s),
    fixed = a.pinned
  return (
    '<button class="titlepick res-place" title="切换文件目录" onclick="locationMenu(' +
    a.id +
    ')"><span class="cut" title="' +
    esc(text + ' · ' + s.path) +
    '">' +
    esc(text) +
    '</span>' +
    icon('chevron-down') +
    '</button><button class="bind ' +
    (fixed ? 'on' : '') +
    '" title="' +
    (fixed ? '已固定，点击跟随会话' : '跟随会话，点击固定目标') +
    '" aria-pressed="' +
    !!fixed +
    '" onclick="toggleBinding(' +
    a.id +
    ')">' +
    icon(fixed ? 'pin' : 'link-2') +
    '<span>' +
    (fixed ? '固定' : '跟随') +
    '</span></button>'
  )
}
function toggleBinding(id) {
  const a = area(id)
  if (a.pinned && !target()) {
    note('请先打开一个对话区域')
    return
  }
  a.pinned = !a.pinned
  render()
  note(a.pinned ? '已固定到 ' + originOf(session(a.sid)) : '跟随当前对话的运行环境与目录')
}
function locationMenu(id) {
  const a = area(id),
    s = session(a.sid)
  modal(
    '选择运行环境与目录',
    '<p class="muted">选择目录将固定这个区域。可以浏览没有会话的示例目录。</p><select id="rootsHost" aria-label="设备与账号" style="width:100%" onchange="listRoots(' +
      id +
      ')">' +
      envs
        .map(
          (host, e) =>
            '<option value="' +
            e +
            '" ' +
            (inactive.has(e) ? 'disabled ' : '') +
            (s.e === e ? 'selected' : '') +
            '>' +
            esc(host) +
            ' / ' +
            esc(users[e]) +
            '</option>'
        )
        .join('') +
      '</select><div id="rootsList"></div>'
  )
  listRoots(id)
}
function listRoots(id) {
  const e = +$('rootsHost').value
  $('rootsList').innerHTML = inactive.has(e)
    ? '<p>已撤销授权</p>'
    : sampleDirs(e)
        .map(
          (path) =>
            '<button class="item" onclick="setLocation(' +
            id +
            ',' +
            addRoot(e, path) +
            ')">' +
            icon('folder') +
            '<span class="fill cut">' +
            esc(path) +
            '</span>' +
            icon('pin') +
            '</button>'
        )
        .join('')
}
function setLocation(id, sid) {
  dismiss()
  let a = area(id)
  a.pinned = true
  a.sid = sid
  a.file = 0
  render()
}
function selectResource(from, kind, sid, file = 0, permanent = false) {
  const s = session(sid)
  if (inactive.has(s.e)) return note('环境已撤销授权')
  const compatible = (a) =>
    a.kind === kind && sameRoot(session(a.sid), s) && (kind !== 'review' || a.sid === sid)
  let t = tiles().find(compatible)
  if (!t) {
    const a = target() || area(from) || tiles()[0]
    const axis = a.r - a.x < 40 && a.b - a.y > 50 ? 'y' : 'x'
    const old = tiles().length
    split(a.id, axis, axis === 'x' ? a.x + (a.r - a.x) * 0.57 : undefined, kind, sid, file)
    if (tiles().length === old) return
    t = tiles().at(-1)
    t.pinned =
      !!area(from)?.pinned || !target() || !sameRoot(now(), s) || (kind === 'review' && now().id !== sid)
  }
  t.sid = sid
  t.file = file
  if (kind === 'preview') openInBook(t, file, permanent)
  zoom = 0
  render()
  $('pane' + t.id)?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
}
function openFile(i, id = active, permanent = false) {
  const a = area(id) || target()
  if (a.kind === 'files') a.file = i
  selectResource(a.id, 'preview', a.sid, i, permanent)
}
function studioTree(a, s) {
  if (inactive.has(s.e)) return '<div class="caption">环境已撤销授权</div>'
  const docs = docsFor(s)
  let list =
    '<div class="tree scroll"><div class="rootname cut" title="' +
    esc(s.path) +
    '">' +
    esc(s.path) +
    '</div><div class="row folder-head">' +
    icon('folder-open') +
    '<b class="cut">' +
    esc(s.path.split(/[\\/]/).pop()) +
    '</b></div>'
  const ed = tiles().find((t) => t.kind === 'preview' && sameRoot(session(t.sid), s))
  const selected = ed ? book(ed).chosen : a.file
  docs.forEach((d, i) => {
    const sub = d.name.startsWith('src/')
    if (sub && !docs[i - 1]?.name.startsWith('src/'))
      list += '<div class="folder-head row nested">' + icon('folder-open') + 'src</div>'
    const file = esc(d.name.split('/').pop()),
      mark = d.baseline !== d.disk ? 'M' : ''
    list +=
      '<button class="tree-line ' +
      (selected === i ? 'on' : '') +
      '" draggable="true" ondragstart="dragRef(event,' +
      a.id +
      ',' +
      i +
      ')" onclick="openFile(' +
      i +
      ',' +
      a.id +
      ')" title="' +
      esc(d.name) +
      '" style="padding-left:' +
      (sub ? 28 : 12) +
      'px">' +
      icon(sub ? 'file-code' : fileGlyph(d.name)) +
      '<span class="cut fill">' +
      file +
      '</span><small>' +
      mark +
      '</small><span class="tree-add" title="添加文件到对话" onclick="event.stopPropagation();citeDoc(' +
      a.id +
      ',' +
      i +
      ')">' +
      icon('message-square-plus') +
      '</span></button>'
  })
  return list + '</div>'
}
