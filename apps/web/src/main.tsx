import { configureInstallation } from './installation'
import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import '@clowder/ui/theme.css'
import { App } from './App'

configureInstallation(document, window.location.protocol)
const root = document.getElementById('root')
if (!root) throw new Error('Missing Web root')
createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
