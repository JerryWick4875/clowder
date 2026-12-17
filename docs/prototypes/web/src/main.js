function checkedActivate(id, dest) {
  const s = session(id)
  if (s.deleted || s.archived) {
    library()
    return
  }
  s.unread = false
  selectSession(id, dest)
}
function onlineText() {
  return new Set(envs.filter((_, i) => !inactive.has(i))).size
}

function activate(id, dest) {
  checkedActivate(id, dest)
}
window.onkeydown = (e) => {
  if ($('pop').open) return
  if (e.key === 'Escape') {
    if (drag) endDrag(true)
    else if (!$('menu').hidden) closeMenu()
    else if (zoom) zoomArea(zoom)
    return
  }
  if (e.target.matches('input,textarea,select,[contenteditable]') || e.target.closest('.CodeMirror')) return
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'z') {
    e.preventDefault()
    undo()
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'n') {
    e.preventDefault()
    newChat()
  }
}
render()
{
  const u = new URL(location),
    demo = u.searchParams.get('demo'),
    tour = u.searchParams.get('tour')
  if (
    demo === 'new' ||
    demo === 'studio' ||
    demo === 'review' ||
    demo === 'editor' ||
    demo === 'context' ||
    demo === 'csv' ||
    demo === 'research' ||
    demo === 'changes' ||
    tour === '1'
  ) {
    u.searchParams.delete('demo')
    u.searchParams.delete('tour')
    history.replaceState(null, '', u)
    if (['studio', 'editor', 'context', 'review'].includes(demo))
      enterLab(['studio', 'editor', 'context', 'review'].indexOf(demo))
    else if (demo === 'new') newChat()
    else if (demo === 'csv') openExample()
    else if (demo === 'research') launch(2)
    else if (demo === 'changes') launch(3)
    else demoPicker()
  }
}
