import react from '@vitejs/plugin-react'
import { defineConfig } from 'vitest/config'

export default defineConfig({
  plugins: [react()],
  test: {
    environment: 'jsdom',
    // The formal Web entry only runs on trusted HTTPS; tests explicitly simulate it.
    environmentOptions: { jsdom: { url: 'https://localhost/' } },
  },
})
