import { describe, expect, it } from 'vitest';
import indexHtml from '../../../index.html?raw';
import clientSrc from '../../api/client.ts?raw';

const uiFiles = import.meta.glob<string>(
  [
    '../../pages/**/*.tsx',
    '../../components/**/*.tsx',
    '../../layouts/**/*.tsx',
  ],
  { query: '?raw', import: 'default', eager: true },
);

const appSrcFiles = import.meta.glob<string>(
  [
    '../../**/*.{ts,tsx}',
    '!../../__tests__/**',
    '!../../test/**',
  ],
  { query: '?raw', import: 'default', eager: true },
);

const testFiles = import.meta.glob<string>(
  '../**/*.test.{ts,tsx}',
  { query: '?raw', import: 'default', eager: true },
);

const ALLOWED_DIALOG_FILES = [
  '/ModalDialog.tsx',
  '/ConfirmDialog.tsx',
  '/CommandPalette.tsx',
  '/AppShell.tsx',
];

describe('Frontend source static invariants', () => {
  it('forbids autoFocus across pages, components, and layouts', () => {
    const violations: string[] = [];
    for (const [path, src] of Object.entries(uiFiles)) {
      if (/\bautoFocus\b/.test(src)) {
        violations.push(path);
      }
    }
    expect(violations, `autoFocus found in: ${violations.join(', ')}`).toEqual([]);
  });

  it('forbids hand-written role="dialog" outside approved dialog primitives', () => {
    const violations: string[] = [];
    for (const [path, src] of Object.entries(appSrcFiles)) {
      if (!path.endsWith('.tsx')) continue;
      if (ALLOWED_DIALOG_FILES.some((allowed) => path.endsWith(allowed))) continue;
      if (/role\s*=\s*["']dialog["']/.test(src)) {
        violations.push(path);
      }
    }
    expect(violations, `hand-written role="dialog" found in: ${violations.join(', ')}`).toEqual([]);
  });

  it('forbids passing getStoredToken() directly to saveMatchingAuthSnapshot()', () => {
    const pattern =
      /saveMatchingAuthSnapshot\((?:[^)(]|\([^)(]*\))*getStoredToken\s*\(\s*\)(?:[^)(]|\([^)(]*\))*\)/;
    const violations: string[] = [];
    for (const [path, src] of Object.entries(appSrcFiles)) {
      if (pattern.test(src)) {
        violations.push(path);
      }
    }
    expect(violations, `unsafe saveMatchingAuthSnapshot call in: ${violations.join(', ')}`).toEqual([]);
  });

  it('keeps index.html free of inline scripts and inline event handlers (strict CSP)', () => {
    const doc = new DOMParser().parseFromString(indexHtml, 'text/html');
    const scripts = Array.from(doc.querySelectorAll('script'));
    expect(scripts.length).toBeGreaterThanOrEqual(1);
    for (const el of scripts) {
      const src = el.getAttribute('src') ?? '';
      expect(src, `inline script disallowed: ${el.outerHTML}`).toMatch(/\S+/);
      expect((el.textContent ?? '').trim(), `script body must be empty: ${el.outerHTML}`).toBe('');
    }
    expect(indexHtml).not.toMatch(/\son[a-z]+\s*=/i);
  });

  it('sanitizes non-JSON HTML errors with DOMParser rather than regex stripping', () => {
    expect(clientSrc).toContain('DOMParser');
    expect(clientSrc).not.toMatch(/\/<\[\^>\][+*]>/);
    expect(clientSrc).not.toMatch(/\.replace(?:All)?\(\s*\/<\[\^>\][+*]>/);
  });

  it('forbids fixed setTimeout sleep patterns in test files', () => {
    const sleepPattern = /new\s+Promise(?:\s*<[^>]*>)?\s*\([\s\S]{0,120}?setTimeout\s*\(/;
    const violations: string[] = [];
    for (const [path, src] of Object.entries(testFiles)) {
      if (sleepPattern.test(src)) {
        violations.push(path);
      }
    }
    expect(violations, `fixed sleep found in tests: ${violations.join(', ')}`).toEqual([]);
  });
});
