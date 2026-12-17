const systemTheme = matchMedia('(prefers-color-scheme: dark)')
const themeKey = 'clowder.prototype.theme'
let theme = new URLSearchParams(location.search).get('theme')
if (!['dark', 'light'].includes(theme)) {
  try {
    theme = localStorage.getItem(themeKey)
  } catch {
    theme = 'system'
  }
}
function applyTheme() {
  document.documentElement.dataset.theme =
    theme === 'dark' || (theme !== 'light' && systemTheme.matches) ? 'dark' : 'light'
}
applyTheme()
systemTheme.addEventListener('change', applyTheme)
function saveTheme() {
  try {
    if (theme === 'system') localStorage.removeItem(themeKey)
    else localStorage.setItem(themeKey, theme)
  } catch {
    console.warn('浏览器无法保存主题，本次选择仅在当前页面生效')
  }
}
function toggleTheme() {
  theme = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark'
  applyTheme()
  saveTheme()
  const url = new URL(location)
  if (url.searchParams.has('theme')) {
    url.searchParams.set('theme', theme)
    history.replaceState(null, '', url)
  }
}
