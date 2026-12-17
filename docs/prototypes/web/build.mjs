import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { Script } from 'node:vm'

const file = (name) => new URL(name, import.meta.url)
const read = (name) => readFileSync(file(name), 'utf8').replaceAll('\r\n', '\n')
const source = (name) => read('src/' + name)
const vendor = (name) => read('node_modules/' + name)

// Keep one classic script so inline handlers share the same global bindings.
const scripts = [
  'data', 'viewer', 'new-chat', 'tools', 'chat', 'workspace', 'layout', 'studio',
  'editor', 'terminal', 'context', 'review', 'scenarios', 'messages', 'settings', 'main'
]
const app = scripts.map((name) => source(name + '.js')).join('\n;\n')
const theme = source('theme.js')
new Script(theme, { filename: 'theme.js' })
new Script(app, { filename: 'workbench.js' })

const styles = [
  ...['tokens', 'base', 'workspace', 'chat', 'scenarios', 'viewer'].map((name) => source(name + '.css')),
  vendor('codemirror/lib/codemirror.css').trimEnd().replace(/[ \t]+$/gm, ''),
  source('studio.css'),
  source('graphite.css'),
  source('select.css')
].join('\n')

function library(name, ...paths) {
  const license = vendor(name + '/LICENSE')
  const scripts = paths.map((path) => '<script>\n' + vendor(name + '/' + path) + '\n</script>')
  return '<!-- ' + license + ' -->\n' + scripts.join('\n')
}

const libraries = [
  library('papaparse', 'papaparse.min.js'),
  library('markdown-it', 'dist/markdown-it.min.js'),
  library('diff', 'dist/diff.min.js'),
  library('codemirror', 'lib/codemirror.js', 'mode/javascript/javascript.js', 'mode/markdown/markdown.js', 'mode/yaml/yaml.js')
].join('\n')

// Include icon names used in data tables as well as direct calls to icon().
const names = new Set(app.match(/[a-z][a-z0-9-]*/g))
const icons = readdirSync(file('node_modules/lucide-static/icons/'))
  .filter((name) => name.endsWith('.svg') && names.has(name.slice(0, -4)))
  .sort()
  .map((name) => {
    const svg = vendor('lucide-static/icons/' + name)
    const body = svg.slice(svg.indexOf('>', svg.indexOf('<svg')) + 1, svg.indexOf('</svg>'))
    return '<symbol id="i-' + name.slice(0, -4) + '" viewBox="0 0 24 24">' + body + '</symbol>'
  })
  .join('\n')

const parts = { theme, styles, libraries, icons, app, iconLicense: vendor('lucide-static/LICENSE') }
const html = source('page.html').replace(/{{(\w+)}}/g, (_, key) => {
  if (!Object.hasOwn(parts, key)) throw new Error('Unknown template field: ' + key)
  return parts[key]
})

if (process.argv.includes('--check')) {
  if (!existsSync(file('index.html')) || read('index.html') !== html) {
    console.error('index.html 缺失或与源码不一致，请运行 npm run build')
    process.exitCode = 1
  } else {
    console.log('index.html 与源码一致')
  }
} else {
  writeFileSync(file('index.html'), html)
  console.log('已生成 index.html')
}
