import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'
import { dejaViewer } from './viewer/vite-plugin.ts'

// https://vite.dev/config/
export default defineConfig({
  plugins: [react(), dejaViewer()],
  // The README and docs point at this exact address.
  server: { host: '127.0.0.1', port: 4173, strictPort: true },
})
