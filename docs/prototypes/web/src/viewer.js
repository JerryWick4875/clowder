// Read-only file viewer. Ephemeral state stays separate from the saved layout.
const csvExample = `节点,延迟 (ms),丢包率,连接方式,采样时间,备注
东京 01,238,6%,TCP,09:41:09,当前节点
香港 02,83,1%,TCP,09:41:12,备用
新加坡 01,42,0%,TCP,09:41:15,备用
大阪 01,127,2%,TCP,09:42:01,第二组
台北 02,68,0%,TCP,09:42:04,第二组
伦敦 01,196,1%,TCP,09:42:07,第二组
首尔 01,91,0%,TCP,09:42:10,第二组
洛杉矶 02,167,3%,TCP,09:42:13,第二组
香港 03,78,0%,TCP,09:42:16,第二组
法兰克福 01,212,1%,TCP,09:42:19,第二组
西雅图 01,158,0%,TCP,09:42:22,第二组
新加坡 03,54,0%,TCP,09:42:25,第二组`
const examplesMd = `# 家庭网络

这份目录存放家庭代理的示例配置和测速记录。第一组测试对比了**当前节点**和两个备用节点。

## 测速记录

| 节点 | 延迟 | 丢包率 |
| --- | ---: | ---: |
| 东京 01 | 238 ms | 6% |
| 香港 02 | 83 ms | 1% |
| 新加坡 01 | 42 ms | 0% |

## 目录说明

- \`config.yaml\` 保存代理组和自动测速间隔。
- \`latency.csv\` 包含两组采样，可以按延迟排序。
- \`session.json\` 记录运行环境。

> 所有数据均为演示样本，预览不会修改设备上的文件。`
function seedFiles(s) {
  const env = JSON.stringify(
    {
      agent: 'OpenCode',
      environment: envs[s.e],
      account: users[s.e],
      mode: s.mode,
      workspace: { path: s.path, project: s.project || null },
      readOnly: true
    },
    null,
    2
  )
  if (s.e === 0 && s.project === '家庭网络')
    return [
      [
        'config.yaml',
        '# 示例配置\nmode: rule\nproxy-groups:\n  - name: 自动选择\n    type: url-test\n    interval: 300\n    proxies:\n      - 东京 01\n      - 香港 02\n      - 新加坡 01'
      ],
      ['latency.csv', csvExample],
      ['README.md', examplesMd],
      ['session.json', env]
    ]
  return [
    [
      'README.md',
      '# ' +
        (s.project || 'Workspace') +
        '\n\n来自 **' +
        envs[s.e] +
        '** 的示例文件。\n\n## 工作目录\n\n`' +
        s.path +
        '`\n\n- `session.json` 查看会话配置\n- `report.txt` 查看最近一次运行记录\n- `latency.csv` 浏览测速样本'
    ],
    ['session.json', env],
    ['report.txt', '测试结果\n' + (s.a || '没有运行记录')],
    ['latency.csv', csvExample]
  ]
}
const viewerState = new Map()
const safeMarkdown = window.markdownit({ html: false, linkify: false, breaks: true })
safeMarkdown.renderer.rules.image = (tokens, n) => esc('[图片] ' + tokens[n].content)
safeMarkdown.renderer.rules.link_open = () => '<span class="md-ref">'
safeMarkdown.renderer.rules.link_close = () => '</span>'
function fileKind(n) {
  return n.split('.').pop().toLowerCase()
}
function fileGlyph(n) {
  return (
    {
      csv: 'file-spreadsheet',
      tsv: 'file-spreadsheet',
      json: 'braces',
      yaml: 'file-cog',
      yml: 'file-cog',
      md: 'book-open'
    }[fileKind(n)] || 'file-text'
  )
}
function viewState(key, name, body) {
  let v = viewerState.get(key)
  if (!v || name !== v.name || body !== v.body) {
    v = {
      key,
      name,
      body,
      kind: fileKind(name),
      raw: false,
      header: true,
      sort: -1,
      dir: 0,
      page: 0,
      q: '',
      selected: null
    }
    viewerState.set(key, v)
  }
  return v
}
function preview(s, file, id) {
  if (inactive.has(s.e)) return '<div class="caption">环境已撤销授权</div>'
  const [name, body] = files(s)[file] || files(s)[0]
  return viewer(viewState('p' + id + '-' + s.id + '-' + file, name, body))
}
function openExample(file = 1) {
  const options = files(session(0)),
    [name, body] = options[file]
  const v = viewState('example' + file, name, body)
  v.options = options.map((row) => row[0])
  showViewer(v)
}
async function openLocalPreview(el) {
  const f = el.files[0],
    root = el.closest('.viewer')
  if (!f) return
  const warning = root.querySelector('.load-error')
  el.value = ''
  if (f.size > 2 * 1024 * 1024 || !/[.](csv|tsv|txt|md|json|yaml|yml|log)$/i.test(f.name)) {
    warning.textContent = '请选择 2 MB 以内的 CSV、TSV、Markdown、JSON、YAML 或文本文件。'
    return
  }
  try {
    const body = await f.text()
    if (!root.isConnected || !$('pop').open) return
    const v = viewState('upload', f.name, body)
    v.local = true
    showViewer(v)
  } catch {
    warning.textContent = '读取失败，请重新选择文件。'
  }
}
function showViewer(v) {
  const d = $('pop')
  d.className = 'filebox'
  d.innerHTML = viewer(v, true)
  if (!d.open) d.showModal()
  d.onclose = () => {
    if (d.open) return
    viewerState.delete('upload')
    d.replaceChildren()
    d.className = ''
    d.onclose = null
  }
}
function viewOf(el) {
  return viewerState.get(el.closest('.viewer').dataset.viewkey)
}
function changeView(el, field, value) {
  const root = el.closest('.viewer'),
    v = viewOf(el)
  v[field] = value
  if (field === 'header') {
    v.page = 0
    v.dir = 0
    v.sort = -1
    v.selected = null
  }
  root.outerHTML = viewer(v, root.classList.contains('large'))
}
function viewer(v, large = false) {
  const type = v.kind === 'tsv' ? 'csv' : v.kind
  const toggle = { csv: '表格', md: '预览', json: '格式化', yaml: '高亮', yml: '高亮' }[type]
  const source = v.raw || !toggle
  const title = v.options
    ? '<select class="file-choice" aria-label="选择示例文件" onchange="openExample(+this.value)">' +
      v.options
        .map(
          (name, i) =>
            '<option value="' + i + '" ' + (v.name === name ? 'selected' : '') + '>' + esc(name) + '</option>'
        )
        .join('') +
      '</select>'
    : '<b class="cut" title="' + esc(v.name) + '">' + esc(v.name) + '</b>'
  const mode = toggle
    ? '<div class="file-modes">' +
      [toggle, '原文']
        .map(
          (label, i) =>
            '<button data-view="' +
            (i ? 'raw' : 'pretty') +
            '" aria-pressed="' +
            (v.raw === !!i) +
            '" onclick="changeView(this,\'raw\',' +
            !!i +
            ')">' +
            label +
            '</button>'
        )
        .join('') +
      '</div>'
    : ''
  const local =
    v.options || v.local
      ? '<button class="open-local" title="打开本地文件，仅在本页预览" onclick="this.nextElementSibling.click()">' +
        icon('folder-open') +
        '<span>打开本地文件</span></button><input hidden class="local-preview" type="file" accept=".csv,.tsv,.md,.yaml,.yml,.json,.txt,.log" onchange="openLocalPreview(this)">'
      : ''
  const bar =
    '<div class="file-title">' +
    icon(fileGlyph(v.name)) +
    title +
    '<span class="fill"></span>' +
    local +
    mode +
    (large ? btn('x', '关闭预览', 'dismiss()', 'tiny') : '') +
    '</div>'
  let body
  if (type === 'csv' && !source) body = csvPanel(v)
  else {
    let text = v.body,
      warning = '',
      extra = ''
    if (type === 'json' && !source) {
      try {
        const parsed = JSON.parse(text)
        const pretty = JSON.stringify(parsed, null, 2)
        if (pretty.replace(/\s/g, '') === text.replace(/\s/g, '')) text = pretty
        else warning = '为保留原始数值和字段，已保留原文排版。'
      } catch {
        warning = 'JSON 格式有误，已显示原文。'
      }
    }
    if (type === 'md' && !source && text.length <= 120000) {
      body = '<article class="md-doc scroll">' + safeMarkdown.render(text) + '</article>'
    } else {
      if (type === 'md' && !source) warning = '文件较大，已显示原文。'
      const highlight = !source && !warning && ['json', 'yaml', 'yml'].includes(type)
      const lines = text
        .slice(0, 150000)
        .split(/\r\n|\r|\n/)
        .slice(0, 3000)
      if (lines.join('\n').length < text.replace(/\r\n/g, '\n').length)
        warning = '仅展示开头 3,000 行或 15 万字符。'
      body =
        '<div class="file-text scroll"><pre>' +
        lines
          .map(
            (line, i) =>
              '<span class="code-row"><i>' +
              String(i + 1) +
              '</i><span>' +
              (highlight ? paintLine(line, type) : esc(line)) +
              '</span></span>'
          )
          .join('\n') +
        '</pre></div>'
      extra = lines.length + ' 行'
    }
    body =
      (warning ? '<div class="file-warn">' + warning + '</div>' : '') +
      body +
      '<div class="file-foot"><span>' +
      extra +
      '</span><span class="fill"></span>' +
      type.toUpperCase().replace(/[^A-Z0-9]/g, '') +
      '　UTF-8　只读</div>'
  }
  return (
    '<div class="preview viewer' +
    (large ? ' large' : '') +
    '" data-viewkey="' +
    v.key +
    '">' +
    bar +
    '<div class="load-error file-warn" role="alert"></div>' +
    body +
    '</div>'
  )
}
function paintLine(line, type) {
  const match =
    type === 'json'
      ? line.match(/^(\s*)("(?:[^"\\]|\\.)*")(\s*:\s*)(.*)$/)
      : line.match(/^(\s*(?:- )?)([^#:\s][^:]*)(:\s*)(.*)$/)
  if (line.trimStart().startsWith('#')) return '<span class="code-comment">' + esc(line) + '</span>'
  const prefix = match
    ? esc(match[1]) + '<span class="code-key">' + esc(match[2]) + '</span>' + esc(match[3])
    : ''
  const value = match ? match[4] : line
  return (
    prefix +
    '<span class="' +
    (/^\s*(?:true|false|null|[\d-]+)/.test(value) ? 'code-num' : match ? 'code-value' : '') +
    '">' +
    esc(value) +
    '</span>'
  )
}
const pageSize = 50
function parseGrid(v) {
  if (v.grid) return v.grid
  const parsed = Papa.parse(v.body, {
    delimiter: v.kind === 'tsv' ? '\t' : '',
    delimitersToGuess: [',', ';', '\t', '|'],
    skipEmptyLines: true,
    preview: 10002
  })
  const all = parsed.data
  const width = all.reduce((n, r) => Math.max(n, r.length), 0)
  const sep = parsed.meta.delimiter
  const warnings = []
  if (all.length > 10001) warnings.push('只预览前 10,001 条记录')
  if (width > 100) warnings.push('只显示前 100 列')
  if (parsed.errors.some((e) => e.type === 'Quotes')) warnings.push('部分引号未配对，请核对原文')
  if (all.some((row) => row.length !== width)) warnings.push('部分行列数不同')
  const rows = all.slice(0, 10001).map((r, i) => ({ id: i, cells: r.slice(0, 100) }))
  return (v.grid = { rows, cols: Math.min(100, width), sep, warnings })
}
function csvPanel(v) {
  const grid = parseGrid(v)
  const toolbar =
    '<div class="grid-tools"><div class="file-find">' +
    icon('search') +
    '<input type="search" class="file-search" aria-label="搜索所有列" placeholder="搜索所有列" oninput="searchGrid(this,this.value)" value="' +
    esc(v.q) +
    '"><button title="清空搜索" ' +
    (v.q ? '' : 'hidden') +
    ' onclick="searchGrid(this,\'\')">' +
    icon('x') +
    '</button></div><button title="首行作为表头" aria-label="首行作为表头" aria-pressed="' +
    v.header +
    '" onclick="changeView(this,\'header\',!viewOf(this).header)">' +
    icon('table-properties') +
    '<span>首行表头</span></button></div>'
  return (
    toolbar +
    (grid.warnings.length ? '<div class="file-warn">' + grid.warnings.join(' · ') + '</div>' : '') +
    '<div class="grid-results">' +
    csvGrid(v) +
    '</div>'
  )
}
function refreshGrid(el) {
  const root = el.closest('.viewer'),
    v = viewOf(el)
  const wrap = root.querySelector('.grid-results')
  const left = wrap.querySelector('.sheet-scroll').scrollLeft
  wrap.innerHTML = csvGrid(v)
  wrap.querySelector('.sheet-scroll').scrollLeft = left
}
function searchGrid(el, value) {
  const root = el.closest('.viewer'),
    v = viewOf(el)
  v.q = value
  v.page = 0
  v.selected = null
  const input = root.querySelector('.file-search')
  if (input !== el) {
    input.value = value
    input.focus()
  }
  root.querySelector('.file-find button').hidden = !value
  refreshGrid(el)
}
function orderGrid(el, i) {
  const v = viewOf(el),
    root = el.closest('.viewer')
  v.dir = v.sort === i ? (v.dir === 1 ? -1 : v.dir === -1 ? 0 : 1) : 1
  v.sort = v.dir ? i : -1
  v.page = 0
  v.selected = null
  refreshGrid(el)
  root.querySelectorAll('thead button')[i]?.focus({ preventScroll: true })
}
function moveGrid(el, d) {
  const v = viewOf(el)
  v.page += d
  v.selected = null
  refreshGrid(el)
}
function cellInfo(v) {
  if (!v.selected) return ''
  const { id, i } = v.selected,
    value = v.grid.rows[id].cells[i] ?? ''
  const field = (v.header && v.grid.rows[0].cells[i]) || '第 ' + (i + 1) + ' 列'
  return (
    '<div class="cell-info"><div class="row"><b class="fill cut">' +
    esc(field) +
    ' · 第 ' +
    (id + (v.header ? 0 : 1)) +
    ' 行</b>' +
    (v.owner ? '<button class="tiny" onclick="citeCells(viewOf(this))">添加到对话</button>' : '') +
    btn('x', '收起单元格', 'pickCell(this)', 'tiny') +
    '</div><div class="cell-value scroll">' +
    (value ? esc(value) : '空单元格') +
    '</div></div>'
  )
}
function pickCell(el, id, i) {
  const v = viewOf(el),
    root = el.closest('.viewer')
  v.selected = id === undefined ? null : { id, i }
  root.querySelector('.selected-cell')?.classList.remove('selected-cell')
  if (v.selected) el.classList.add('selected-cell')
  root.querySelector('.cell-slot').innerHTML = cellInfo(v)
}
const gridCollator = new Intl.Collator('zh-CN', { numeric: true, sensitivity: 'base' })
function csvGrid(v) {
  const { rows, cols, sep } = v.grid,
    base = v.header ? 1 : 0
  const headers = Array.from({ length: cols }, (_, i) => (v.header && rows[0]?.cells[i]) || '列 ' + (i + 1))
  const needle = v.q.trim().toLocaleLowerCase()
  const data = rows.slice(base)
  const matched = needle
    ? data.filter((r) => r.cells.some((t) => t.toLocaleLowerCase().includes(needle)))
    : data
  const numeric = headers.map((_, i) => {
    const values = data.map((row) => row.cells[i]?.trim()).filter(Boolean)
    return !!values.length && values.every((t) => /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?%?$/i.test(t))
  })
  const k = v.sort
  if (v.dir)
    matched.sort((a, b) => {
      const x = a.cells[k]?.trim() || '',
        y = b.cells[k]?.trim() || ''
      if (!x || !y) return Number(!x) - Number(!y)
      const number = (t) => (t.endsWith('%') ? Number(t.slice(0, -1)) / 100 : Number(t))
      return v.dir * (numeric[k] ? number(x) - number(y) : gridCollator.compare(x, y))
    })
  const page = matched.slice(v.page * pageSize, (v.page + 1) * pageSize)
  const head = headers
    .map((name, i) => {
      const active = k === i
      return (
        '<th scope="col" aria-sort="' +
        (active ? (v.dir === 1 ? 'ascending' : 'descending') : 'none') +
        '"><button onclick="orderGrid(this,' +
        i +
        ')" title="排序 · ' +
        esc(name) +
        '"><span class="cut">' +
        esc(name) +
        '</span>' +
        icon(active ? (v.dir === 1 ? 'arrow-up' : 'arrow-down') : 'arrow-up-down') +
        '</button></th>'
      )
    })
    .join('')
  const body = page
    .map(
      (r) =>
        '<tr><th scope="row">' +
        (r.id + 1 - base) +
        '</th>' +
        headers
          .map((_, i) => {
            const value = r.cells[i] ?? ''
            const selected = v.selected?.id === r.id && v.selected.i === i
            return (
              '<td class="' +
              (numeric[i] ? 'number' : '') +
              '"><button class="data-cell' +
              (selected ? ' selected-cell' : '') +
              '" onclick="pickCell(this,' +
              r.id +
              ',' +
              i +
              ')" title="' +
              esc(value.slice(0, 512)) +
              '">' +
              (value ? esc(value.slice(0, 512)) : '') +
              '</button></td>'
            )
          })
          .join('') +
        '</tr>'
    )
    .join('')
  const table =
    '<div class="sheet-scroll scroll"><table class="csv-grid"><thead><tr><th class="counter">#</th>' +
    head +
    '</tr></thead><tbody>' +
    body +
    '</tbody></table>' +
    (!page.length ? '<div class="file-empty">' + (needle ? '没有匹配的记录' : '暂无数据行') + '</div>' : '') +
    '</div>'
  const pages = Math.ceil(matched.length / pageSize)
  const pager =
    pages > 1
      ? '<div class="grid-pages"><button title="上一页" onclick="moveGrid(this,-1)" ' +
        (!v.page ? 'disabled' : '') +
        '>' +
        icon('chevron-left') +
        '</button>' +
        (v.page + 1) +
        ' / ' +
        pages +
        '<button title="下一页" onclick="moveGrid(this,1)" ' +
        (v.page + 1 >= pages ? 'disabled' : '') +
        '>' +
        icon('chevron-right') +
        '</button></div>'
      : ''
  const count = (needle ? matched.length + ' / ' : '') + data.length + ' 行 · ' + cols + ' 列'
  const foot =
    '<div class="file-foot"><span aria-live="polite">' +
    count +
    '</span><span class="fill"></span>' +
    pager +
    '<span class="encoding">' +
    ({ ',': '逗号', ';': '分号', '\t': '制表符', '|': '竖线' }[sep] || 'CSV') +
    '　UTF-8</span><span class="lock">只读</span></div>'
  return table + '<div class="cell-slot">' + cellInfo(v) + '</div>' + foot
}
