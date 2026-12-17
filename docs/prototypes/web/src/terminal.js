const consoles = new Map()
function outputFor(s) {
  const k = placeOf(s)
  if (!consoles.has(k))
    consoles.set(
      k,
      oses[s.e] === 'Windows'
        ? 'PS> pnpm test scroll\n  PASS  restore existing anchor\n  FAIL  handle missing anchor\n        Expected bottom, received top\n        at src/scroll.ts:16\n\nPS> adb devices\nList of devices attached\nemulator-5554    device'
        : '$ tail -n 4 mihomo.log\n09:41:09  东京 01      238 ms    loss 6%\n09:41:12  香港 02       83 ms    loss 1%\n09:41:15  新加坡 01     42 ms    loss 0%\n09:41:18  proxy check complete'
    )
  return consoles.get(k)
}
function terminalPane(a, s) {
  if (inactive.has(s.e)) return '<div class="caption">环境已撤销授权</div>'
  const text = outputFor(s)
  return (
    '<div class="log-head"><span class="cut">' +
    esc(s.path) +
    '</span><span class="fill"></span><small>模拟输出</small><button class="log-cite" onmousedown="event.preventDefault()" onclick="citeLog(' +
    a.id +
    ')">' +
    icon('message-square-plus') +
    '添加到对话</button></div><div class="console scroll"><pre>' +
    text
      .split('\n')
      .map(
        (line) =>
          '<span class="' +
          (/^ *FAIL/.test(line) ? 'err' : /^ *PASS/.test(line) ? 'pass' : '') +
          '">' +
          esc(line) +
          '</span>'
      )
      .join('\n') +
    '</pre><form onsubmit="mockCommand(event,' +
    a.id +
    ')"><span>' +
    (oses[s.e] === 'Windows' ? 'PS>' : '$') +
    '</span><input aria-label="模拟终端" autocomplete="off" placeholder="输入 help 查看示例命令"></form></div>'
  )
}
function mockCommand(e, id) {
  e.preventDefault()
  const s = session(area(id).sid),
    input = e.target.querySelector('input'),
    cmd = input.value.trim()
  if (!cmd) return
  const stdout = new Map([
    ['pwd', s.path],
    ['whoami', users[s.e]],
    [
      'ls',
      files(s)
        .map((r) => r[0])
        .join('  ')
    ],
    ['help', 'pwd   whoami   ls   clear   help   ·   仅模拟，不执行系统命令']
  ])
  consoles.set(
    placeOf(s),
    cmd === 'clear'
      ? ''
      : outputFor(s) +
          '\n' +
          (oses[s.e] === 'Windows' ? 'PS> ' : '$ ') +
          cmd +
          '\n' +
          (stdout.get(cmd) || '当前为演示终端，输入 help 查看示例命令。')
  )
  const c = e.target.closest('.console')
  c.querySelector('pre').textContent = outputFor(s)
  input.value = ''
  c.scrollTop = c.scrollHeight
}
