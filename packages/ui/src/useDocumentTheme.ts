import { useLayoutEffect } from 'react'

// Set the theme once per document so portalled menus inherit the same colors.
export function useDocumentTheme(theme: 'light' | 'dark') {
  useLayoutEffect(() => {
    const root = document.documentElement
    const previous = root.dataset.theme
    root.dataset.theme = theme
    return () => {
      if (previous === undefined) delete root.dataset.theme
      else root.dataset.theme = previous
    }
  }, [theme])
}
