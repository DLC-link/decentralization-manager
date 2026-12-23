// The fonts ship with the app, so the browser fetches none from a third party.
import '@fontsource/vend-sans/latin-600.css'
import '@fontsource/google-sans/latin-400.css'
import '@fontsource/google-sans/latin-500.css'
import '@fontsource/google-sans/latin-700.css'
import '@fontsource/google-sans/latin-ext-400.css'
import '@fontsource/google-sans-code/latin-400.css'
import '@fontsource/google-sans-code/latin-500.css'
import '@fontsource/google-sans-code/latin-700.css'

import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'

import { App } from './App'
import { loadChecks } from './checks'
import './style.css'
import { ErrorText } from './ui'

const root = createRoot(document.getElementById('root')!)

// The pages call the Rust checks while they render, so the WebAssembly module
// loads first.
loadChecks().then(
  () =>
    root.render(
      <StrictMode>
        <App />
      </StrictMode>,
    ),
  (error: unknown) => root.render(<ErrorText error={`Could not load the WebAssembly checks: ${String(error)}`} />),
)
