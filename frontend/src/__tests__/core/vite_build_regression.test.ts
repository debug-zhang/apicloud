// @vitest-environment node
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
});
