import { defineConfig } from 'vite';

export default defineConfig({
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: 'http://localhost:3000',
        changeOrigin: true
      },
      // allow fetching the DB via /api/db in dev
      '/db': {
        target: 'http://localhost:3000',
        changeOrigin: true
      }
    }
  },
}); 


