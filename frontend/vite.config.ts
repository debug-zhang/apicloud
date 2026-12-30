import { createHash } from 'node:crypto';
import { existsSync, readFileSync, unlinkSync } from 'node:fs';
import { resolve } from 'node:path';
import { defineConfig, type Plugin, type ResolvedConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

/**
 * Emits public/theme-init.js as an immutable content-hashed asset under assets/theme-init-<8hex>.js,
 * rewrites index.html to point to it (zero inline script, strictly CSP script-src 'self' compliant),
 * and removes the unhashed dist/theme-init.js copy on disk builds (FE-03).
 */
function hashedThemeInitPlugin(): Plugin {
  let resolvedConfig: ResolvedConfig | null = null;
  let hashedFileName = '';
  let source = '';

  const loadThemeInit = (config: ResolvedConfig) => {
    const publicDir = config.publicDir || resolve(config.root, 'public');
    const srcPath = resolve(publicDir, 'theme-init.js');
    source = readFileSync(srcPath, 'utf-8');
    const hash = createHash('sha256').update(source).digest('hex').slice(0, 8);
    hashedFileName = `assets/theme-init-${hash}.js`;
  };

  return {
    name: 'apicloud-hashed-theme-init',
    apply: 'build',
    configResolved(config) {
      resolvedConfig = config;
      loadThemeInit(config);
    },
    buildStart() {
      if (resolvedConfig) {
        loadThemeInit(resolvedConfig);
      }
    },
    generateBundle() {
      if (resolvedConfig && !hashedFileName) {
        loadThemeInit(resolvedConfig);
      }
      this.emitFile({
        type: 'asset',
        fileName: hashedFileName,
        source,
      });
    },
    transformIndexHtml(html) {
      if (resolvedConfig && !hashedFileName) {
        loadThemeInit(resolvedConfig);
      }
      const scriptTagRe = /<script\s+src="\/theme-init\.js"\s*><\/script>/;
      if (!scriptTagRe.test(html)) {
        throw new Error(
          '[apicloud-hashed-theme-init] Expected <script src="/theme-init.js"></script> in index.html',
        );
      }
      const basePrefix = (resolvedConfig?.base || '/').replace(/\/?$/, '/');
      return html.replace(
        scriptTagRe,
        `<script src="${basePrefix}${hashedFileName}"></script>`,
      );
    },
    closeBundle() {
      if (!resolvedConfig || resolvedConfig.build.write === false) return;
      const outDir = resolve(resolvedConfig.root, resolvedConfig.build.outDir);
      const duplicatePath = resolve(outDir, 'theme-init.js');
      if (existsSync(duplicatePath)) {
        unlinkSync(duplicatePath);
      }
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), hashedThemeInitPlugin()],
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
      '/healthz': 'http://127.0.0.1:8080',
      '/readyz': 'http://127.0.0.1:8080',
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
          // Keep lazy-loaded modals out of initial ui-components shell (FE-11)
          if (
            id.includes('/src/components/') &&
            !id.includes('/src/components/CodexConfigModal') &&
            !id.includes('/src/components/GroupQuotaPlannerModal')
          ) {
            return 'ui-components';
          }
          return undefined;
        },
      },
    },
  },
});
