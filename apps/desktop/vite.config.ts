import react from '@vitejs/plugin-react'
import { defineConfig } from 'vitest/config'

export default defineConfig({
  plugins: [react()],
  server: { port: 5183, strictPort: true },
  build: { target: 'safari17', assetsInlineLimit: 0 },
  test: {
    setupFiles: 'src/test-setup.ts',
    testTimeout: 30_000,
    environment: 'jsdom',
    globals: false,
  },
})
