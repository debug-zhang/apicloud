// @vitest-environment node
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { gzipSync } from 'node:zlib';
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

function gzipLength(item: BundleItem): number {
  if (item.type === 'chunk') {
    return gzipSync(new TextEncoder().encode(item.code ?? '')).byteLength;
  }
  if (typeof item.source === 'string') {
    return gzipSync(new TextEncoder().encode(item.source)).byteLength;
  }
  return item.source ? gzipSync(item.source).byteLength : 0;
}

function decodeAssetText(item: BundleItem | undefined): string {
  if (!item?.source) return '';
  if (typeof item.source === 'string') return item.source;
  return new TextDecoder().decode(item.source);
}

const HASHED_ASSET_RE = /^\/assets\/.+-[0-9a-zA-Z_-]{8,}\.(?:js|css)$/;

const ALL_LAZY_CHUNKS = [
  'StatusPage',
  'LoginPage',
  'RegisterPage',
  'OnboardingTeamPage',
  'MemberDashboardPage',
  'MemberKeysPage',
  'MemberUsageErrorsPage',
  'ProfilePage',
  'TeamPortalPage',
  'AdminOverviewPage',
  'AdminTeamsUsersPage',
  'AdminKeysGroupsProxiesPage',
  'AdminAccountsPage',
  'AdminSettingsLogsPage',
  'CodexConfigModal',
] as const;

describe('Vite production build and bundle chunk regression', () => {
  it(
    'builds dist with strict CSP, hashed assets, all 14 lazy routes + CodexConfigModal split, no modulepreload leaks, and shell budget',
    async () => {
      const frontendRoot = decodeURIComponent(new URL('../../..', import.meta.url).pathname);
      const configFile = decodeURIComponent(
        new URL('../../../vite.config.ts', import.meta.url).pathname
      );

      const prevNodeEnv = process.env.NODE_ENV;
      process.env.NODE_ENV = 'production';
      let result: Awaited<ReturnType<typeof build>>;
      try {
        result = await build({
          root: frontendRoot,
          configFile,
          mode: 'production',
          logLevel: 'silent',
          build: {
            write: false,
          },
        });
      } finally {
        if (prevNodeEnv === undefined) {
          delete process.env.NODE_ENV;
        } else {
          process.env.NODE_ENV = prevNodeEnv;
        }
      }

      const outputs = (Array.isArray(result) ? result : [result]).flatMap((r) =>
        'output' in r ? (r.output as BundleItem[]) : []
      );
      expect(outputs.length).toBeGreaterThan(15);

      const indexHtml = outputs.find((o) => o.fileName === 'index.html');
      expect(indexHtml, 'missing index.html output').toBeDefined();
      const htmlText = decodeAssetText(indexHtml);

      // Strict CSP: zero inline event handlers and zero external http(s) script/link
      expect(htmlText).not.toMatch(/\son[a-z]+\s*=/i);
      expect(htmlText).not.toMatch(/<(?:script|link)\b[^>]*(?:src|href)\s*=\s*["']https?:\/\//i);

      // FE-03: theme-init.js must be content-hashed under /assets/ with zero inline <script>
      const themeMatch = htmlText.match(/<script src="\/(assets\/theme-init-[0-9a-f]{8}\.js)"><\/script>/);
      expect(themeMatch, 'missing content-hashed /assets/theme-init-<8hex>.js script tag').not.toBeNull();
      expect(htmlText).not.toContain('src="/theme-init.js"');

      // Every <script ...> in dist/index.html must carry a hashed /assets/ src attribute
      const lowerHtml = htmlText.toLowerCase();
      const scriptOpenTags: string[] = [];
      let searchPos = 0;
      while (true) {
        const start = lowerHtml.indexOf('<script', searchPos);
        if (start === -1) break;
        const nextCh = lowerHtml[start + 7] ?? '';
        if (nextCh !== '' && !/[\s>/]/.test(nextCh)) {
          searchPos = start + 7;
          continue;
        }
        const openEnd = htmlText.indexOf('>', start);
        expect(openEnd, 'unclosed <script> opening tag').toBeGreaterThan(start);
        const closeStart = lowerHtml.indexOf('</script', openEnd + 1);
        expect(closeStart, 'unclosed <script> element').toBeGreaterThan(openEnd);
        const closeEnd = htmlText.indexOf('>', closeStart);
        expect(closeEnd, 'unclosed </script> closing tag').toBeGreaterThan(closeStart);
        expect(
          htmlText.slice(closeStart + 8, closeEnd).trim(),
          `malformed </script> closing tag: ${htmlText.slice(closeStart, closeEnd + 1)}`,
        ).toBe('');
        const openTag = htmlText.slice(start, openEnd + 1);
        const body = htmlText.slice(openEnd + 1, closeStart).trim();
        expect(body, `inline script body disallowed: ${openTag}`).toBe('');
        scriptOpenTags.push(openTag);
        searchPos = closeEnd + 1;
      }
      expect(scriptOpenTags.length).toBeGreaterThanOrEqual(2);
      const shellAssetPaths = new Set<string>();
      for (const openTag of scriptOpenTags) {
        const srcMatch = openTag.match(/\bsrc="([^"]+)"/i);
        expect(srcMatch, `inline or invalid script tag: ${openTag}`).not.toBeNull();
        expect(srcMatch![1], `unhashed script src: ${srcMatch![1]}`).toMatch(HASHED_ASSET_RE);
        shellAssetPaths.add(srcMatch![1].slice(1));
      }

      // Every <link rel="stylesheet|modulepreload"> must match hashed /assets/ pattern
      const linkTags = htmlText.match(/<link\b[^>]*>/gi) ?? [];
      const modulePreloads: string[] = [];
      for (const tag of linkTags) {
        const relMatch = tag.match(/\brel="([^"]+)"/i);
        const rel = relMatch?.[1]?.toLowerCase() ?? '';
        if (rel === 'stylesheet' || rel === 'modulepreload') {
          const hrefMatch = tag.match(/\bhref="([^"]+)"/i);
          expect(hrefMatch, `missing href on link tag: ${tag}`).not.toBeNull();
          expect(hrefMatch![1], `unhashed link href: ${hrefMatch![1]}`).toMatch(HASHED_ASSET_RE);
          shellAssetPaths.add(hrefMatch![1].slice(1));
          if (rel === 'modulepreload') {
            modulePreloads.push(hrefMatch![1]);
          }
        }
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

      // ALL 14 lazy routes + CodexConfigModal must have independent chunks and NOT be in initial modulepreload
      for (const chunkPrefix of ALL_LAZY_CHUNKS) {
        const matched = jsNames.find((n) => n.startsWith(`${chunkPrefix}-`) && n.endsWith('.js'));
        expect(matched, `missing lazy chunk for ${chunkPrefix}`).toBeDefined();
        expect(
          modulePreloads.some((p) => p.includes(`/assets/${chunkPrefix}-`)),
          `lazy chunk ${chunkPrefix} leaked into initial modulepreload`,
        ).toBe(false);
      }

      // Initial shell size budget (raw <= 450 KB, gzip <= 140 KB)
      let shellRawBytes = 0;
      let shellGzipBytes = 0;
      for (const fileName of shellAssetPaths) {
        const item = outputs.find((o) => o.fileName === fileName);
        expect(item, `shell asset missing from bundle output: ${fileName}`).toBeDefined();
        shellRawBytes += byteLength(item!);
        shellGzipBytes += gzipLength(item!);
      }
      expect(shellRawBytes, `initial shell raw bytes ${shellRawBytes} exceeded 450 KB`).toBeLessThanOrEqual(450 * 1024);
      expect(shellGzipBytes, `initial shell gzip bytes ${shellGzipBytes} exceeded 140 KB`).toBeLessThanOrEqual(140 * 1024);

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
    'writes hashed assets/theme-init-<8hex>.js on disk build and leaves zero unhashed js/css in dist root',
    async () => {
      const frontendRoot = decodeURIComponent(new URL('../../..', import.meta.url).pathname);
      const configFile = decodeURIComponent(
        new URL('../../../vite.config.ts', import.meta.url).pathname,
      );
      const tmpOutDir = mkdtempSync(join(tmpdir(), 'apicloud-vite-dist-'));
      const prevNodeEnv = process.env.NODE_ENV;
      process.env.NODE_ENV = 'production';
      try {
        await build({
          root: frontendRoot,
          configFile,
          mode: 'production',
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

        const rootEntries = readdirSync(tmpOutDir);
        const unhashedRootCode = rootEntries.filter((name) => /\.(?:js|css)$/i.test(name));
        expect(unhashedRootCode, `unhashed js/css in dist root: ${unhashedRootCode.join(', ')}`).toEqual([]);
      } finally {
        if (prevNodeEnv === undefined) {
          delete process.env.NODE_ENV;
        } else {
          process.env.NODE_ENV = prevNodeEnv;
        }
        rmSync(tmpOutDir, { recursive: true, force: true });
      }
    },
    30_000,
  );
});
