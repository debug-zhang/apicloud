// @vitest-environment node
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { build } from 'vite';

interface BundleItem {
  type: 'chunk' | 'asset';
  fileName: string;
  code?: string;
  source?: string | Uint8Array;
}

function byteLength(item: BundleItem): number {
  if (item.type === 'chunk') {
    return new TextEncoder().encode(item.code ?? '').byteLength;
  }
  if (typeof item.source === 'string') {
    return new TextEncoder().encode(item.source).byteLength;
  }
  return item.source ? item.source.byteLength : 0;
}

function decodeAssetText(item: BundleItem | undefined): string {
  if (!item?.source) return '';
  if (typeof item.source === 'string') return item.source;
  return new TextDecoder().decode(item.source);
}

describe('Vite production build and bundle chunk regression', () => {
  it(
    'builds dist with index.html, Tailwind CSS, manual chunks, lazy routes, and no lucide micro-chunks (R2-168)',
    async () => {
      const frontendRoot = decodeURIComponent(new URL('../../..', import.meta.url).pathname);
      const configFile = decodeURIComponent(
        new URL('../../../vite.config.ts', import.meta.url).pathname
      );

      const result = await build({
        root: frontendRoot,
        configFile,
        logLevel: 'silent',
        build: {
          write: false,
        },
      });

      const outputs = (Array.isArray(result) ? result : [result]).flatMap((r) =>
        'output' in r ? (r.output as BundleItem[]) : []
      );
      expect(outputs.length).toBeGreaterThan(10);

      const indexHtml = outputs.find((o) => o.fileName === 'index.html');
      expect(indexHtml, 'missing index.html output').toBeDefined();
      const htmlText = decodeAssetText(indexHtml);
      expect(htmlText).toMatch(/\/assets\/index-[^"']+\.js/);
      expect(htmlText).toMatch(/\/assets\/index-[^"']+\.css/);

      // FE-03: theme-init.js must be content-hashed under /assets/ with zero inline <script>
      const themeMatch = htmlText.match(/<script src="\/(assets\/theme-init-[0-9a-f]{8}\.js)"><\/script>/);
      expect(themeMatch, 'missing content-hashed /assets/theme-init-<8hex>.js script tag').not.toBeNull();
      expect(htmlText).not.toContain('src="/theme-init.js"');
      // Every <script ...> in dist/index.html must carry a src attribute (strict CSP script-src 'self')
      const scriptTags = htmlText.match(/<script\b[^>]*>[\s\S]*?<\/script>/gi) ?? [];
      expect(scriptTags.length).toBeGreaterThanOrEqual(2);
      for (const tag of scriptTags) {
        expect(tag).toMatch(/<script\b[^>]*\bsrc="[^"]+"[^>]*><\/script>/i);
      }
      const themeAsset = outputs.find((o) => o.type === 'asset' && o.fileName === themeMatch![1]);
      expect(themeAsset, 'missing emitted assets/theme-init-<8hex>.js asset').toBeDefined();
      expect(decodeAssetText(themeAsset)).toContain('apicloud_theme_v1');

      // Tailwind v4 main CSS bundle must exist and be non-trivial
      const mainCss = outputs.find(
        (o) => o.type === 'asset' && /^assets\/index-.*\.css$/.test(o.fileName)
      );
      expect(mainCss, 'missing main index CSS asset').toBeDefined();
      expect(byteLength(mainCss!)).toBeGreaterThan(15_000);

      const jsChunks = outputs.filter(
        (o) => o.type === 'chunk' && o.fileName.startsWith('assets/') && o.fileName.endsWith('.js')
      );
      const jsNames = jsChunks.map((c) => c.fileName.slice('assets/'.length));

      // Core manual chunks must exist
      expect(jsNames.some((n) => /^vendor-.*\.js$/.test(n))).toBe(true);
      expect(jsNames.some((n) => /^icons-.*\.js$/.test(n))).toBe(true);
      expect(jsNames.some((n) => /^ui-components-.*\.js$/.test(n))).toBe(true);
      // FE-11: CodexConfigModal must be code-split into its own lazy chunk outside ui-components
      expect(jsNames.some((n) => /^CodexConfigModal-.*\.js$/.test(n))).toBe(true);

      // Key lazy-loaded route chunks must exist
      for (const page of [
        'LoginPage',
        'StatusPage',
        'MemberDashboardPage',
        'TeamPortalPage',
        'AdminOverviewPage',
        'AdminAccountsPage',
      ]) {
        expect(
          jsNames.some((n) => n.startsWith(`${page}-`) && n.endsWith('.js')),
          `missing lazy route chunk for ${page}`
        ).toBe(true);
      }

      // R2-168 guard: lucide-react icons must stay consolidated in `icons-*.js`,
      // not split into dozens of <1 KiB per-icon micro-chunks.
      const tinyJsChunks = jsChunks
        .filter((c) => {
          const base = c.fileName.slice('assets/'.length);
          if (base.startsWith('rolldown-runtime-')) return false;
          return byteLength(c) < 1024;
        })
        .map((c) => `${c.fileName} (${byteLength(c)}B)`);
      expect(tinyJsChunks).toEqual([]);
    },
    30_000
  );

  it(
    'writes hashed assets/theme-init-<8hex>.js on disk build and removes duplicate unhashed dist/theme-init.js (FE-03, CR Minor-1)',
    async () => {
      const frontendRoot = decodeURIComponent(new URL('../../..', import.meta.url).pathname);
      const configFile = decodeURIComponent(
        new URL('../../../vite.config.ts', import.meta.url).pathname,
      );
      const tmpOutDir = mkdtempSync(join(tmpdir(), 'apicloud-vite-dist-'));
      try {
        await build({
          root: frontendRoot,
          configFile,
          logLevel: 'silent',
          build: {
            outDir: tmpOutDir,
            emptyOutDir: true,
            write: true,
          },
        });

        const html = readFileSync(join(tmpOutDir, 'index.html'), 'utf-8');
        const match = html.match(/<script src="\/(assets\/theme-init-[0-9a-f]{8}\.js)"><\/script>/);
        expect(match, 'disk index.html must reference /assets/theme-init-<8hex>.js').not.toBeNull();
        expect(html).not.toContain('src="/theme-init.js"');
        expect(existsSync(join(tmpOutDir, 'theme-init.js'))).toBe(false);
        expect(existsSync(join(tmpOutDir, match![1]))).toBe(true);
        expect(readFileSync(join(tmpOutDir, match![1]), 'utf-8')).toContain('apicloud_theme_v1');
      } finally {
        rmSync(tmpOutDir, { recursive: true, force: true });
      }
    },
    30_000,
  );
});
