import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      '@': new URL('./src', import.meta.url).pathname,
    },
  },
  server: {
    port: 5173,
    proxy: {
      '/api': 'http://127.0.0.1:8080',
      '/v1': {
        target: 'http://127.0.0.1:8080',
        ws: true,
      },
      '/health': 'http://127.0.0.1:8080',
      '/readyz': 'http://127.0.0.1:8080',
      '/codex-setup.sh': 'http://127.0.0.1:8080',
      '/codex-apicloud-setup.sh': 'http://127.0.0.1:8080',
    },
  },
  build: {
    outDir: 'dist',
    sourcemap: false,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (
            id.includes('/node_modules/react/') ||
            id.includes('/node_modules/react-dom/') ||
            id.includes('/node_modules/scheduler/') ||
            id.includes('/node_modules/@tanstack/')
          ) {
            return 'vendor';
          }
          // Consolidate lucide-react icons into one shared chunk to avoid dozens of <1 KiB micro-chunks (R2-168)
          if (id.includes('/node_modules/lucide-react/')) {
            return 'icons';
          }
          if (id.includes('/src/components/')) {
            return 'ui-components';
          }
          return undefined;
        },
      },
    },
  },
});
