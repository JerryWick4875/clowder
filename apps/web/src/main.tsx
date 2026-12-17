import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import '@clowder/ui/theme.css'
import { App } from './App'

const root = document.getElementById('root')
if (!root) throw new Error('Missing Web root')
createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
