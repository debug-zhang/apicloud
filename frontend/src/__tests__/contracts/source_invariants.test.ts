import { describe, expect, it } from 'vitest';
import indexHtml from '../../../index.html?raw';
import clientSrc from '../../api/client.ts?raw';
import codexConfigModalSrc from '../../components/CodexConfigModal.tsx?raw';
import i18nSrc from '../../i18n/index.ts?raw';
import appShellSrc from '../../layouts/AppShell.tsx?raw';
import adminAccountsSrc from '../../pages/AdminAccountsPage.tsx?raw';
import teamPortalSrc from '../../pages/TeamPortalPage.tsx?raw';

const uiFiles = import.meta.glob<string>(
  [
    '../../pages/**/*.tsx',
    '../../components/**/*.tsx',
    '../../layouts/**/*.tsx',
  ],
  { query: '?raw', import: 'default', eager: true },
);

const pageFiles = import.meta.glob<string>(
  '../../pages/**/*.tsx',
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

const REGEX_PREFIX_KEYWORDS = new Set([
  'return',
  'case',
  'throw',
  'in',
  'instanceof',
  'of',
  'typeof',
  'void',
  'delete',
  'new',
  'else',
  'do',
  'yield',
  'await',
]);

const REGEX_PREFIX_PUNCT = new Set([
  '(',
  '[',
  '{',
  ',',
  ';',
  ':',
  '=',
  '?',
  '!',
  '&',
  '|',
  '^',
  '~',
  '+',
  '-',
  '*',
  '%',
]);

function isIdentStart(ch: string): boolean {
  return /[A-Za-z_$]/.test(ch);
}

function isIdentPart(ch: string): boolean {
  return /[A-Za-z0-9_$]/.test(ch);
}

function tryReadRegexLiteral(src: string, start: number): number {
  const next = src[start + 1];
  if (!next || next === '/' || next === '*' || next === '>' || next === '\n' || next === '\r') {
    return -1;
  }
  let i = start + 1;
  let inCharClass = false;
  while (i < src.length) {
    const ch = src[i];
    if (ch === '\\') {
      if (i + 1 >= src.length || src[i + 1] === '\n' || src[i + 1] === '\r') return -1;
      i += 2;
      continue;
    }
    if (ch === '\n' || ch === '\r') return -1;
    if (ch === '[') {
      inCharClass = true;
      i += 1;
      continue;
    }
    if (ch === ']') {
      inCharClass = false;
      i += 1;
      continue;
    }
    if (ch === '/' && !inCharClass) {
      i += 1;
      while (i < src.length && /[dgimsuvy]/.test(src[i])) i += 1;
      return i;
    }
    i += 1;
  }
  return -1;
}

interface ScanDiagnostics {
  clean: string;
  unterminatedQuote: boolean;
  unterminatedBlockComment: boolean;
  unterminatedTemplate: boolean;
}

/**
 * Lexer-aware comment stripper for JS/TS/TSX source files.
 * Properly handles single/double strings, nested template literals (`...${expr}...`),
 * and regex literals (e.g. `.replace(/'/g, ...)`), reporting any unterminated constructs.
 */
function stripCommentsWithDiagnostics(src: string): ScanDiagnostics {
  let out = '';
  let i = 0;
  let regexAllowed = true;
  let prevCharWasLt = false;
  let unterminatedQuote = false;
  let unterminatedBlockComment = false;
  let unterminatedTemplate = false;
  const templateBraceStack: number[] = [];

  const scanTemplateChunk = (): void => {
    while (i < src.length) {
      const ch = src[i];
      if (ch === '\\') {
        out += src.slice(i, i + 2);
        i += 2;
        continue;
      }
      if (ch === '$' && src[i + 1] === '{') {
        out += '${';
        i += 2;
        templateBraceStack.push(0);
        regexAllowed = true;
        prevCharWasLt = false;
        return;
      }
      out += ch;
      i += 1;
      if (ch === '`') {
        regexAllowed = false;
        prevCharWasLt = false;
        return;
      }
    }
    unterminatedTemplate = true;
  };

  while (i < src.length) {
    const ch = src[i];
    const next = src[i + 1];

    if (ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r') {
      out += ch;
      i += 1;
      continue;
    }

    // Single-line comment
    if (ch === '/' && next === '/') {
      i += 2;
      while (i < src.length && src[i] !== '\n') i += 1;
      continue;
    }

    // Block comment (preserve newlines for line stability)
    if (ch === '/' && next === '*') {
      i += 2;
      let closed = false;
      while (i < src.length) {
        if (src[i] === '*' && src[i + 1] === '/') {
          i += 2;
          closed = true;
          break;
        }
        if (src[i] === '\n') out += '\n';
        i += 1;
      }
      if (!closed) unterminatedBlockComment = true;
      continue;
    }

    // Single or double quoted string
    if (ch === "'" || ch === '"') {
      const quote = ch;
      out += ch;
      i += 1;
      let closed = false;
      while (i < src.length) {
        const c = src[i];
        if (c === '\\') {
          out += src.slice(i, i + 2);
          i += 2;
          continue;
        }
        if (c === '\n' || c === '\r') {
          break;
        }
        out += c;
        i += 1;
        if (c === quote) {
          closed = true;
          break;
        }
      }
      if (!closed) unterminatedQuote = true;
      regexAllowed = false;
      prevCharWasLt = false;
      continue;
    }

    // Template literal
    if (ch === '`') {
      out += '`';
      i += 1;
      scanTemplateChunk();
      continue;
    }

    // Regex literal
    if (ch === '/' && regexAllowed && !prevCharWasLt) {
      const endIdx = tryReadRegexLiteral(src, i);
      if (endIdx > 0) {
        out += src.slice(i, endIdx);
        i = endIdx;
        regexAllowed = false;
        prevCharWasLt = false;
        continue;
      }
    }

    // Template expression braces tracking
    if (ch === '{') {
      if (templateBraceStack.length > 0) {
        templateBraceStack[templateBraceStack.length - 1] += 1;
      }
      out += ch;
      i += 1;
      regexAllowed = true;
      prevCharWasLt = false;
      continue;
    }

    if (ch === '}') {
      out += ch;
      i += 1;
      if (templateBraceStack.length > 0) {
        const top = templateBraceStack[templateBraceStack.length - 1];
        if (top === 0) {
          templateBraceStack.pop();
          scanTemplateChunk();
          continue;
        }
        templateBraceStack[templateBraceStack.length - 1] = top - 1;
      }
      regexAllowed = false;
      prevCharWasLt = false;
      continue;
    }

    // Identifier / keyword
    if (isIdentStart(ch)) {
      const start = i;
      i += 1;
      while (i < src.length && isIdentPart(src[i])) i += 1;
      const word = src.slice(start, i);
      out += word;
      regexAllowed = REGEX_PREFIX_KEYWORDS.has(word);
      prevCharWasLt = false;
      continue;
    }

    // Numeric literal
    if (/[0-9]/.test(ch)) {
      const start = i;
      i += 1;
      while (i < src.length && /[0-9a-zA-Z._]/.test(src[i])) i += 1;
      out += src.slice(start, i);
      regexAllowed = false;
      prevCharWasLt = false;
      continue;
    }

    out += ch;
    i += 1;
    prevCharWasLt = ch === '<';
    regexAllowed = REGEX_PREFIX_PUNCT.has(ch);
  }

  if (templateBraceStack.length > 0) {
    unterminatedTemplate = true;
  }

  return {
    clean: out,
    unterminatedQuote,
    unterminatedBlockComment,
    unterminatedTemplate,
  };
}

function stripComments(src: string): string {
  return stripCommentsWithDiagnostics(src).clean;
}

/**
 * Walks JS/TS/TSX code (already stripped of comments) starting from `startIdx`,
 * invoking `onCodeChar(index, ch)` ONLY on code characters outside strings, template
 * text chunks, and regex literals. Return `true` from `onCodeChar` to stop walking.
 */
function walkCodeChars(
  clean: string,
  startIdx: number,
  onCodeChar: (index: number, ch: string) => boolean | void,
): void {
  let i = startIdx;
  let regexAllowed = true;
  let prevCharWasLt = false;
  const templateBraceStack: number[] = [];

  const skipTemplateChunk = (): void => {
    while (i < clean.length) {
      const ch = clean[i];
      if (ch === '\\') {
        i += 2;
        continue;
      }
      if (ch === '$' && clean[i + 1] === '{') {
        i += 2;
        templateBraceStack.push(0);
        regexAllowed = true;
        prevCharWasLt = false;
        return;
      }
      i += 1;
      if (ch === '`') {
        regexAllowed = false;
        prevCharWasLt = false;
        return;
      }
    }
  };

  while (i < clean.length) {
    const ch = clean[i];

    if (ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r') {
      i += 1;
      continue;
    }

    if (ch === "'" || ch === '"') {
      const quote = ch;
      i += 1;
      while (i < clean.length) {
        if (clean[i] === '\\') {
          i += 2;
          continue;
        }
        if (clean[i] === '\n' || clean[i] === '\r') break;
        const c = clean[i];
        i += 1;
        if (c === quote) break;
      }
      regexAllowed = false;
      prevCharWasLt = false;
      continue;
    }

    if (ch === '`') {
      i += 1;
      skipTemplateChunk();
      continue;
    }

    if (ch === '/' && regexAllowed && !prevCharWasLt) {
      const endIdx = tryReadRegexLiteral(clean, i);
      if (endIdx > 0) {
        i = endIdx;
        regexAllowed = false;
        prevCharWasLt = false;
        continue;
      }
    }

    if (ch === '{' && templateBraceStack.length > 0) {
      templateBraceStack[templateBraceStack.length - 1] += 1;
      if (onCodeChar(i, ch) === true) return;
      i += 1;
      regexAllowed = true;
      prevCharWasLt = false;
      continue;
    }

    if (ch === '}' && templateBraceStack.length > 0) {
      const top = templateBraceStack[templateBraceStack.length - 1];
      if (top === 0) {
        templateBraceStack.pop();
        i += 1;
        skipTemplateChunk();
        continue;
      }
      templateBraceStack[templateBraceStack.length - 1] = top - 1;
      if (onCodeChar(i, ch) === true) return;
      i += 1;
      regexAllowed = false;
      prevCharWasLt = false;
      continue;
    }

    if (isIdentStart(ch)) {
      const start = i;
      if (onCodeChar(i, ch) === true) return;
      i += 1;
      while (i < clean.length && isIdentPart(clean[i])) {
        if (onCodeChar(i, clean[i]) === true) return;
        i += 1;
      }
      regexAllowed = REGEX_PREFIX_KEYWORDS.has(clean.slice(start, i));
      prevCharWasLt = false;
      continue;
    }

    if (onCodeChar(i, ch) === true) return;
    i += 1;
    prevCharWasLt = ch === '<';
    regexAllowed = REGEX_PREFIX_PUNCT.has(ch);
  }
}

function extractBalancedDelims(
  clean: string,
  openIdx: number,
  openChar: '(' | '{',
  closeChar: ')' | '}',
): { text: string; end: number; closed: boolean } {
  let depth = 0;
  let end = -1;
  walkCodeChars(clean, openIdx, (idx, ch) => {
    if (ch === openChar) depth += 1;
    else if (ch === closeChar) {
      depth -= 1;
      if (depth === 0) {
        end = idx + 1;
        return true;
      }
    }
  });
  if (end === -1) {
    return { text: clean.slice(openIdx), end: clean.length, closed: false };
  }
  return { text: clean.slice(openIdx, end), end, closed: true };
}

interface JsxOpeningTag {
  tagName: string;
  start: number;
  end: number;
  tag: string;
  selfClosing: boolean;
}

function extractAllJsxOpeningTags(clean: string, filterTagName?: string): JsxOpeningTag[] {
  const results: JsxOpeningTag[] = [];
  const tagStartRe = filterTagName
    ? new RegExp(`^<(${filterTagName})(?=[\\s/>])`)
    : /^<([A-Za-z][A-Za-z0-9._-]*)(?=[\s/>])/;

  let skipUntil = -1;
  walkCodeChars(clean, 0, (idx, ch) => {
    if (idx < skipUntil || ch !== '<') return;
    const match = tagStartRe.exec(clean.slice(idx, idx + 80));
    if (!match) return;
    const tagName = match[1];
    let braceDepth = 0;
    let endIdx = -1;
    walkCodeChars(clean, idx + match[0].length, (j, c) => {
      if (c === '{') {
        braceDepth += 1;
      } else if (c === '}') {
        if (braceDepth > 0) braceDepth -= 1;
      } else if (c === '>' && braceDepth === 0) {
        // Ignore arrow `=>` inside TS type contexts or expressions
        if (clean[j - 1] === '=') return;
        endIdx = j + 1;
        return true;
      }
    });
    if (endIdx > idx) {
      const tag = clean.slice(idx, endIdx);
      const selfClosing = /\/\s*>$/.test(tag);
      results.push({ tagName, start: idx, end: endIdx, tag, selfClosing });
      skipUntil = endIdx;
    }
  });

  return results;
}

function extractJsxElementBlock(
  clean: string,
  openTag: JsxOpeningTag,
): { block: string; closed: boolean } {
  if (openTag.selfClosing) {
    return { block: openTag.tag, closed: true };
  }
  const escaped = openTag.tagName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const openTagRe = new RegExp(`^<${escaped}(?=[\\s/>])`);
  const closeTagRe = new RegExp(`^</${escaped}\\s*>`);

  let depth = 1;
  let endIdx = -1;
  let skipUntil = openTag.end;

  walkCodeChars(clean, openTag.end, (idx, ch) => {
    if (idx < skipUntil || ch !== '<') return;
    const head = clean.slice(idx, idx + openTag.tagName.length + 12);
    const closeMatch = closeTagRe.exec(head);
    if (closeMatch) {
      depth -= 1;
      skipUntil = idx + closeMatch[0].length;
      if (depth === 0) {
        endIdx = skipUntil;
        return true;
      }
      return;
    }
    const openMatch = openTagRe.exec(head);
    if (openMatch) {
      let braceDepth = 0;
      let innerEnd = -1;
      walkCodeChars(clean, idx + openMatch[0].length, (j, c) => {
        if (c === '{') braceDepth += 1;
        else if (c === '}' && braceDepth > 0) braceDepth -= 1;
        else if (c === '>' && braceDepth === 0 && clean[j - 1] !== '=') {
          innerEnd = j + 1;
          return true;
        }
      });
      if (innerEnd > idx) {
        const innerTag = clean.slice(idx, innerEnd);
        if (!/\/\s*>$/.test(innerTag)) {
          depth += 1;
        }
        skipUntil = innerEnd;
      }
    }
  });

  if (endIdx === -1) {
    return { block: clean.slice(openTag.start), closed: false };
  }
  return { block: clean.slice(openTag.start, endIdx), closed: true };
}

function extractJsxPropExpr(tag: string, propName: string): string | null {
  const re = new RegExp(`\\b${propName}\\s*=\\s*`);
  const match = re.exec(tag);
  if (!match) return null;
  const valStart = match.index + match[0].length;
  const ch = tag[valStart];
  if (ch === '{') {
    const { text } = extractBalancedDelims(tag, valStart, '{', '}');
    return text.slice(1, -1).trim();
  }
  if (ch === '"' || ch === "'") {
    const close = tag.indexOf(ch, valStart + 1);
    return close > valStart ? tag.slice(valStart + 1, close).trim() : null;
  }
  return null;
}

function findReplaceStateHelpers(clean: string): Set<string> {
  const fnBodies = new Map<string, string>();

  // 1. function foo(...) { ... }
  const fnDeclRe = /\bfunction\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\(/g;
  let m: RegExpExecArray | null;
  while ((m = fnDeclRe.exec(clean)) !== null) {
    const name = m[1];
    const parenIdx = clean.indexOf('(', m.index);
    const params = extractBalancedDelims(clean, parenIdx, '(', ')');
    let braceIdx = -1;
    walkCodeChars(clean, params.end, (idx, ch) => {
      if (ch === '{') {
        braceIdx = idx;
        return true;
      }
      if (ch === ';') return true;
    });
    if (braceIdx !== -1) {
      const body = extractBalancedDelims(clean, braceIdx, '{', '}');
      fnBodies.set(name, body.text);
    }
  }

  // 2. const/let/var foo = (...) => { ... } | (...) => expr; | function(...) { ... }
  const varFnRe = /\b(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s+)?(?:\(|[A-Za-z_$][A-Za-z0-9_$]*\s*=>|function\b)/g;
  while ((m = varFnRe.exec(clean)) !== null) {
    const name = m[1];
    let arrowOrFnEnd = m.index + m[0].length;
    if (m[0].endsWith('(')) {
      const params = extractBalancedDelims(clean, arrowOrFnEnd - 1, '(', ')');
      arrowOrFnEnd = params.end;
    } else if (m[0].endsWith('function')) {
      const pIdx = clean.indexOf('(', arrowOrFnEnd);
      if (pIdx === -1) continue;
      const params = extractBalancedDelims(clean, pIdx, '(', ')');
      arrowOrFnEnd = params.end;
    }
    let braceIdx = -1;
    let stmtEnd = -1;
    let sawArrow = m[0].includes('=>');
    walkCodeChars(clean, arrowOrFnEnd, (idx, ch) => {
      if (!sawArrow && ch === '=' && clean[idx + 1] === '>') {
        sawArrow = true;
        return;
      }
      if (ch === '{') {
        braceIdx = idx;
        return true;
      }
      if (ch === ';') {
        stmtEnd = idx + 1;
        return true;
      }
    });
    if (braceIdx !== -1) {
      const body = extractBalancedDelims(clean, braceIdx, '{', '}');
      fnBodies.set(name, body.text);
    } else if (sawArrow && stmtEnd !== -1) {
      fnBodies.set(name, clean.slice(arrowOrFnEnd, stmtEnd));
    }
  }

  const helpers = new Set<string>();
  const directRe = /(?:window\.)?history\.replaceState\s*\(/;
  let changed = true;
  while (changed) {
    changed = false;
    for (const [name, body] of fnBodies) {
      if (helpers.has(name)) continue;
      if (directRe.test(body)) {
        helpers.add(name);
        changed = true;
        continue;
      }
      for (const h of helpers) {
        if (new RegExp(`\\b${h}\\s*\\(`).test(body)) {
          helpers.add(name);
          changed = true;
          break;
        }
      }
    }
  }
  return helpers;
}

function checkS7InSource(src: string): {
  effectViolations: string[];
  hasReplaceState: boolean;
  hasPopstate: boolean;
} {
  const clean = stripComments(src);
  const helpers = findReplaceStateHelpers(clean);
  const effectViolations: string[] = [];
  const effectRe = /\buse(?:Layout)?Effect\s*\(/g;
  let m: RegExpExecArray | null;
  while ((m = effectRe.exec(clean)) !== null) {
    const parenIdx = clean.indexOf('(', m.index);
    const { text: body } = extractBalancedDelims(clean, parenIdx, '(', ')');
    if (/(?:window\.)?history\.replaceState\s*\(/.test(body)) {
      effectViolations.push(`${m[0]} direct history.replaceState`);
    }
    for (const helper of helpers) {
      if (new RegExp(`\\b${helper}\\s*\\(`).test(body)) {
        effectViolations.push(`${m[0]} indirect helper ${helper}()`);
      }
    }
  }
  return {
    effectViolations,
    hasReplaceState: /(?:window\.)?history\.replaceState\s*\(/.test(clean),
    hasPopstate: /addEventListener\s*\(\s*['"]popstate['"]/.test(clean),
  };
}

function checkS8InSource(src: string, path: string): {
  checkedFutureUsages: number;
  violations: string[];
} {
  const futureFieldRe = /(?:reset_at|until|expires_at)/i;
  const pastOnlyFieldRe =
    /\b(?:created_at|last_used_at|last_active_at|last_checked_at|joined_at|updated_at)\b/i;
  const clean = stripComments(src);
  const tags = extractAllJsxOpeningTags(clean, 'RelativeTime');
  const violations: string[] = [];
  let checkedFutureUsages = 0;

  for (const { start, tag } of tags) {
    const isoExpr = extractJsxPropExpr(tag, 'iso');
    if (!isoExpr) continue;
    if (!futureFieldRe.test(isoExpr) || pastOnlyFieldRe.test(isoExpr)) continue;

    checkedFutureUsages += 1;
    const hasFutureOnly = /\bfutureOnly\b(?!\s*=\s*\{\s*false\s*\})/.test(tag);
    if (!hasFutureOnly) {
      violations.push(`${path}: missing futureOnly on ${tag}`);
    }

    const normalizedIso = isoExpr.replace(/\s+/g, '');
    const surrounding = clean.slice(Math.max(0, start - 260), start);
    const guardRe = /\bisFutureIso\s*\(/g;
    let matchedGuard = false;
    let gm: RegExpExecArray | null;
    while ((gm = guardRe.exec(surrounding)) !== null) {
      const parenIdx = surrounding.indexOf('(', gm.index);
      const { text } = extractBalancedDelims(surrounding, parenIdx, '(', ')');
      const arg = text.slice(1, -1).replace(/\s+/g, '');
      if (arg === normalizedIso) {
        matchedGuard = true;
        break;
      }
    }
    if (!matchedGuard) {
      violations.push(`${path}: missing matching isFutureIso(${isoExpr}) guard before ${tag}`);
    }
  }

  return { checkedFutureUsages, violations };
}

function checkS9TablistsInSource(src: string, path: string): {
  checkedTablists: number;
  checkedTabs: number;
  violations: string[];
} {
  const clean = stripComments(src);
  const allTags = extractAllJsxOpeningTags(clean);
  const violations: string[] = [];
  let checkedTablists = 0;
  let checkedTabs = 0;

  for (const tag of allTags) {
    if (!/\brole\s*=\s*["']tablist["']/.test(tag.tag)) continue;
    checkedTablists += 1;
    if (!/\boverflow-x-auto\b/.test(tag.tag)) {
      violations.push(`${path}: <${tag.tagName} role="tablist"> missing overflow-x-auto`);
    }
    const { block, closed } = extractJsxElementBlock(clean, tag);
    if (!closed) {
      violations.push(`${path}: <${tag.tagName} role="tablist"> block failed to close cleanly`);
      continue;
    }
    const innerTags = extractAllJsxOpeningTags(block);
    const tabTags = innerTags.filter((t) => /\brole\s*=\s*["']tab["']/.test(t.tag));
    if (tabTags.length === 0) {
      violations.push(`${path}: <${tag.tagName} role="tablist"> contains no role="tab" elements`);
      continue;
    }
    for (const tabTag of tabTags) {
      checkedTabs += 1;
      const requiredTokens: Array<[string, RegExp]> = [
        ['whitespace-nowrap', /\bwhitespace-nowrap\b/],
        ['aria-selected', /\baria-selected\s*=/],
        ['tabIndex', /\btabIndex\s*=/],
        ['onKeyDown', /\bonKeyDown\s*=/],
      ];
      if (path.includes('/pages/')) {
        requiredTokens.push(['aria-controls', /\baria-controls\s*=/]);
      }
      for (const [label, re] of requiredTokens) {
        if (!re.test(tabTag.tag)) {
          violations.push(
            `${path}: <${tabTag.tagName} role="tab"> missing ${label} -> ${tabTag.tag.slice(0, 120)}`,
          );
        }
      }
    }
  }

  return { checkedTablists, checkedTabs, violations };
}

const S12_BINARY_FOLD_RE =
  /(?:===\s*['"]active['"]\s*\?\s*['"]active['"]\s*:\s*['"]disabled['"]|!==\s*['"]active['"]\s*\?\s*['"]disabled['"]\s*:\s*['"]active['"]|===\s*['"]disabled['"]\s*\?\s*['"]disabled['"]\s*:\s*['"]active['"]|!==\s*['"]disabled['"]\s*\?\s*['"]active['"]\s*:\s*['"]disabled['"])/;

describe('Frontend source static invariants', () => {
  it('lexer self-check: scans all app source files without quote/template/comment desync (including regex literals with quotes)', () => {
    const desyncs: string[] = [];
    for (const [path, src] of Object.entries(appSrcFiles)) {
      const diag = stripCommentsWithDiagnostics(src);
      if (diag.unterminatedQuote || diag.unterminatedBlockComment || diag.unterminatedTemplate) {
        desyncs.push(
          `${path}: quote=${diag.unterminatedQuote}, comment=${diag.unterminatedBlockComment}, template=${diag.unterminatedTemplate}`,
        );
      }
    }
    expect(desyncs, `lexer desync detected: ${desyncs.join('\n')}`).toEqual([]);

    // Explicit regression check on CodexConfigModal.tsx:91 `.replace(/'/g, ...)`
    const modalDiag = stripCommentsWithDiagnostics(codexConfigModalSrc);
    expect(modalDiag.unterminatedQuote).toBe(false);
    expect(modalDiag.unterminatedTemplate).toBe(false);
    expect(modalDiag.unterminatedBlockComment).toBe(false);
    expect(modalDiag.clean).toContain(".replace(/'/g,");
    expect(modalDiag.clean).not.toContain('Never inline plaintext API key');
    expect(modalDiag.clean).toContain('<ModalDialog');
  });

  it('forbids autoFocus across pages, components, and layouts', () => {
    const violations: string[] = [];
    for (const [path, src] of Object.entries(uiFiles)) {
      if (/\bautoFocus\b/.test(stripComments(src))) {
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
      if (/role\s*=\s*["']dialog["']/.test(stripComments(src))) {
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
      if (pattern.test(stripComments(src))) {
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
      const clean = stripComments(src);
      if (sleepPattern.test(clean) || /\btimers\/promises\b/.test(clean)) {
        violations.push(path);
      }
    }
    expect(violations, `fixed sleep found in tests: ${violations.join(', ')}`).toEqual([]);
  });

  it('[S7] forbids history.replaceState (direct or via local helper) inside page useEffect/useLayoutEffect and requires popstate listeners', () => {
    const effectViolations: string[] = [];
    const missingPopstate: string[] = [];
    let urlSyncPagesCount = 0;

    for (const [path, src] of Object.entries(pageFiles)) {
      const res = checkS7InSource(src);
      for (const v of res.effectViolations) {
        effectViolations.push(`${path}: ${v}`);
      }
      if (/use(?:Layout)?Effect\s*\([\s\S]{0,600}?history\.pushState\s*\(/.test(stripComments(src))) {
        effectViolations.push(`${path}: history.pushState inside effect`);
      }
      if (res.hasReplaceState) {
        urlSyncPagesCount += 1;
        if (!res.hasPopstate) {
          missingPopstate.push(path);
        }
      }
    }

    expect(urlSyncPagesCount).toBeGreaterThanOrEqual(5);
    expect(
      effectViolations,
      `history.replaceState inside effect found:\n${effectViolations.join('\n')}`,
    ).toEqual([]);
    expect(
      missingPopstate,
      `replaceState without popstate listener in: ${missingPopstate.join(', ')}`,
    ).toEqual([]);

    // Negative self-check: catches both useLayoutEffect and local helper indirection
    const badHelperSample = `
      function syncLocationQuery(u: string) { window.history.replaceState(null, '', u); }
      useLayoutEffect(() => { syncLocationQuery('/usage?tab=errors'); }, []);
    `;
    expect(checkS7InSource(badHelperSample).effectViolations.length).toBeGreaterThanOrEqual(1);
  });

  it('[S8] requires futureOnly and matching isFutureIso(expr) guards on RelativeTime with future-oriented timestamp fields', () => {
    const violations: string[] = [];
    let checkedFutureUsages = 0;

    for (const [path, src] of Object.entries(appSrcFiles)) {
      if (!path.endsWith('.tsx')) continue;
      const res = checkS8InSource(src, path);
      checkedFutureUsages += res.checkedFutureUsages;
      violations.push(...res.violations);
    }

    expect(checkedFutureUsages).toBeGreaterThanOrEqual(3);
    expect(violations, violations.join('\n')).toEqual([]);

    // Negative self-check: catches cross-field guard mismatch and commented-out guards
    const crossFieldBad = `
      {a.rate_limit_reset_at && isFutureIso(a.rate_limit_reset_at) && <RelativeTime iso={a.rate_limit_reset_at} futureOnly />}
      {/* isFutureIso(a.overload_until) */}
      <RelativeTime iso={a.overload_until} futureOnly />
    `;
    expect(checkS8InSource(crossFieldBad, 'sample.tsx').violations).toHaveLength(1);
  });

  it('[S9] enforces WAI-ARIA tablist accessibility per tab element (any container tag) and forbids non-standard Tailwind v4 fractional spacing classes', () => {
    const tablistViolations: string[] = [];
    let checkedTablists = 0;
    let checkedTabs = 0;

    for (const [path, src] of Object.entries(appSrcFiles)) {
      if (!path.endsWith('.tsx')) continue;
      const res = checkS9TablistsInSource(src, path);
      checkedTablists += res.checkedTablists;
      checkedTabs += res.checkedTabs;
      tablistViolations.push(...res.violations);
    }

    expect(checkedTablists).toBeGreaterThanOrEqual(5);
    expect(checkedTabs).toBeGreaterThanOrEqual(9);
    expect(tablistViolations, tablistViolations.join('\n')).toEqual([]);

    // Negative self-check: catches non-div tablist, self-closing sibling, and second tab missing onKeyDown
    const badTablistSample = `
      <nav role="tablist" className="overflow-x-auto">
        <div className="divider" />
        <button role="tab" aria-selected={true} tabIndex={0} aria-controls="p1" onKeyDown={fn} className="whitespace-nowrap">A</button>
        <button role="tab" aria-selected={false} tabIndex={-1} aria-controls="p2" className="whitespace-nowrap">B</button>
      </nav>
    `;
    expect(checkS9TablistsInSource(badTablistSample, '../../pages/Sample.tsx').violations).toEqual([
      expect.stringContaining('missing onKeyDown'),
    ]);

    const badDecimalRe =
      /(?:^|[\s"'`:])(-?(?:p|px|py|pt|pr|pb|pl|m|mx|my|mt|mr|mb|ml|gap|gap-x|gap-y|space-x|space-y|inset|inset-x|inset-y|top|right|bottom|left|w|h|size)-\d+\.(?!5\b)\d+)(?=[\s"'`]|$)/g;
    const decimalViolations: string[] = [];
    for (const [path, src] of Object.entries(appSrcFiles)) {
      const clean = stripComments(src);
      let m: RegExpExecArray | null;
      while ((m = badDecimalRe.exec(clean)) !== null) {
        decimalViolations.push(`${path}: ${m[1]}`);
      }
    }
    expect(
      decimalViolations,
      `non-standard Tailwind v4 fractional spacing classes: ${decimalViolations.join(', ')}`,
    ).toEqual([]);
  });

  it('[S10] forbids "只读" wording in TeamPortalPage, AppShell team navigation, and team* i18n entries', () => {
    const cleanTeamPortal = stripComments(teamPortalSrc);
    expect(cleanTeamPortal).not.toContain('只读');
    expect(cleanTeamPortal).not.toMatch(/\bread-?only\b/i);

    const cleanAppShell = stripComments(appShellSrc);
    const teamNavStart = cleanAppShell.indexOf('if (isTeamLead)');
    const adminNavStart = cleanAppShell.indexOf('if (isAdmin)', teamNavStart);
    expect(teamNavStart).toBeGreaterThan(-1);
    expect(adminNavStart).toBeGreaterThan(teamNavStart);
    const teamNavSegment = cleanAppShell.slice(teamNavStart, adminNavStart);
    expect(teamNavSegment).not.toContain('只读');
    expect(teamNavSegment).not.toMatch(/\bread-?only\b/i);

    const teamEntryRe = /\b((?:navTeam|team)\w*)\s*:\s*['"]([^'"]*)['"]/g;
    const matchedEntries: Array<[string, string]> = [];
    let m: RegExpExecArray | null;
    while ((m = teamEntryRe.exec(stripComments(i18nSrc))) !== null) {
      matchedEntries.push([m[1], m[2]]);
    }
    expect(matchedEntries.length).toBeGreaterThanOrEqual(8);
    for (const [key, val] of matchedEntries) {
      expect(val, `i18n ${key} must not mention 只读`).not.toContain('只读');
      expect(val, `i18n ${key} must not mention read-only`).not.toMatch(/\bread-?only\b/i);
    }
  });

  it('[S11] requires explicit React key prop on state-toggling action buttons', () => {
    const toggleActionRe =
      /\b(?:toggleKeyStatus|toggleUserStatus|toggleSystemAdmin|toggleTl|batchRefreshing|refreshAllBusy|refreshAllQuotas|probeAllBusy|probeAllProxies)\b|(?:refreshAbortRef|probeAbortRef)\.current\?\.abort\s*\(/;
    const violations: string[] = [];
    let checkedButtons = 0;

    for (const [path, src] of Object.entries(appSrcFiles)) {
      if (!path.endsWith('.tsx')) continue;
      const clean = stripComments(src);
      const buttons = extractAllJsxOpeningTags(clean, 'button');
      for (const { tag } of buttons) {
        if (!toggleActionRe.test(tag)) continue;
        checkedButtons += 1;
        if (!/\bkey\s*=/.test(tag)) {
          violations.push(`${path}: state-toggling button missing key= -> ${tag.slice(0, 140)}`);
        }
      }
    }

    expect(checkedButtons).toBeGreaterThanOrEqual(8);
    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('[S12] forbids binary active/disabled status folding in all 4 directions across entity editors', () => {
    const violations: string[] = [];

    for (const [path, src] of Object.entries(pageFiles)) {
      const clean = stripComments(src);
      if (S12_BINARY_FOLD_RE.test(clean)) {
        violations.push(path);
      }
    }

    expect(
      violations,
      `binary active/disabled status fold found in: ${violations.join(', ')}`,
    ).toEqual([]);
    expect(adminAccountsSrc).toMatch(/a\.status\s*===\s*['"]error['"]/);

    // Negative self-check: catches all 4 folding directions
    expect(S12_BINARY_FOLD_RE.test(`s === 'active' ? 'active' : 'disabled'`)).toBe(true);
    expect(S12_BINARY_FOLD_RE.test(`s !== 'active' ? 'disabled' : 'active'`)).toBe(true);
    expect(S12_BINARY_FOLD_RE.test(`s === 'disabled' ? 'disabled' : 'active'`)).toBe(true);
    expect(S12_BINARY_FOLD_RE.test(`s !== 'disabled' ? 'active' : 'disabled'`)).toBe(true);
    // Must not falsely flag status inversion toggle (active -> disabled, non-active -> active)
    expect(S12_BINARY_FOLD_RE.test(`k.status === 'active' ? 'disabled' : 'active'`)).toBe(false);
  });

  it('[S13] enforces same-snapshot quota synchronization on every [member-keys] consumer and forbids stale user.quota reads in pages', () => {
    const countMemberKeysFetchers = (clean: string): number => {
      // Count every ['member-keys'] query/prefetch fetcher definition in the file
      // (allowing arbitrary properties such as `enabled:` / `staleTime:` between `queryKey` and `queryFn`,
      // while excluding invalidateQueries({ queryKey: ['member-keys'] }) calls).
      let total = 0;
      const prefetchMatches = clean.match(
        /prefetchPrivate(?:<[^>]+>)?\s*\([\s\S]{0,120}?\[\s*['"]member-keys['"]\s*\]/g,
      );
      if (prefetchMatches) total += prefetchMatches.length;

      const qKeyRe = /queryKey\s*:\s*\[\s*['"]member-keys['"]\s*\]/g;
      let m: RegExpExecArray | null;
      while ((m = qKeyRe.exec(clean)) !== null) {
        // Walk backwards to enclosing `{` and scan forward for matching `}`
        let openIdx = -1;
        let depth = 0;
        for (let i = m.index - 1; i >= 0; i -= 1) {
          const ch = clean[i];
          if (ch === '}') depth += 1;
          else if (ch === '{') {
            if (depth === 0) {
              openIdx = i;
              break;
            }
            depth -= 1;
          }
        }
        if (openIdx === -1) continue;
        depth = 0;
        let closeIdx = -1;
        for (let i = openIdx; i < clean.length; i += 1) {
          if (clean[i] === '{') depth += 1;
          else if (clean[i] === '}') {
            depth -= 1;
            if (depth === 0) {
              closeIdx = i;
              break;
            }
          }
        }
        if (closeIdx > openIdx && /\bqueryFn\s*:/.test(clean.slice(openIdx, closeIdx + 1))) {
          total += 1;
        }
      }
      return total;
    };
    const countSyncCalls = (clean: string): number => {
      // Exclude `function syncAuthMeQuotaFromKeysResponse(` declarations so the defining file
      // (prefetch.ts) cannot pass vacuously without calling it inside each fetcher.
      const withoutDecl = clean.replace(
        /\bfunction\s+syncAuthMeQuotaFromKeysResponse\s*\(/g,
        'function __DECL__(',
      );
      const matches = withoutDecl.match(/\bsyncAuthMeQuotaFromKeysResponse\s*\(/g);
      return matches ? matches.length : 0;
    };

    // Self-check non-vacuity: declaration alone or partial coverage across multi-fetch files must fail
    const syntheticDeclOnly = `
      export function syncAuthMeQuotaFromKeysResponse(qc: any) {}
      prefetchPrivate(qc, ['member-keys'], '/api/v1/me/keys', 15_000);
    `;
    expect(countMemberKeysFetchers(syntheticDeclOnly)).toBe(1);
    expect(countSyncCalls(syntheticDeclOnly)).toBe(0);

    const syntheticPartial = `
      prefetchPrivate(qc, ['member-keys'], '/api/v1/me/keys', 15_000, (raw) => { syncAuthMeQuotaFromKeysResponse(qc, t, raw); return []; });
      prefetchPrivate(qc, ['member-keys'], '/api/v1/me/keys', 15_000, (raw) => []);
    `;
    expect(countMemberKeysFetchers(syntheticPartial)).toBe(2);
    expect(countSyncCalls(syntheticPartial)).toBe(1);

    const syntheticInterleaved = `
      useQuery({
        queryKey: ['member-keys'],
        enabled: hasToken,
        staleTime: 15_000,
        queryFn: () => apiFetch('/api/v1/me/keys'),
      });
    `;
    expect(countMemberKeysFetchers(syntheticInterleaved)).toBe(1);

    const memberKeysConsumers: string[] = [];
    let totalFetchers = 0;
    const missingSyncViolations: string[] = [];

    for (const [path, src] of Object.entries(appSrcFiles)) {
      const clean = stripComments(src);
      const fetchCount = countMemberKeysFetchers(clean);
      if (fetchCount > 0 && /\/api\/v1\/me\/keys/.test(clean)) {
        memberKeysConsumers.push(path);
        totalFetchers += fetchCount;
        const callCount = countSyncCalls(clean);
        if (callCount < fetchCount) {
          missingSyncViolations.push(
            `${path}: has ${fetchCount} ['member-keys'] fetcher(s) but only ${callCount} syncAuthMeQuotaFromKeysResponse() call(s)`,
          );
        }
      }
    }

    expect(
      memberKeysConsumers.length,
      `S13 non-vacuous guard: expected >= 4 ['member-keys'] consumer files, found: ${memberKeysConsumers.join(', ')}`,
    ).toBeGreaterThanOrEqual(4);
    expect(
      totalFetchers,
      `S13 non-vacuous guard: expected >= 5 ['member-keys'] fetchers total, found ${totalFetchers}`,
    ).toBeGreaterThanOrEqual(5);
    expect(missingSyncViolations, missingSyncViolations.join('\n')).toEqual([]);

    // MemberKeysPage must subscribe to ['member-keys-quota'] and render from effectiveQuota,
    // never reading raw user.quota.usage_* / limit_* directly into QuotaBar or exhaustion checks.
    const memberKeysPageEntry = Object.entries(pageFiles).find(([p]) =>
      p.endsWith('/MemberKeysPage.tsx'),
    );
    expect(memberKeysPageEntry).toBeDefined();
    const memberKeysClean = stripComments(memberKeysPageEntry![1]);
    expect(memberKeysClean).toContain("['member-keys-quota']");
    expect(memberKeysClean).not.toMatch(/\buser(?:\?)?\.quota(?:\?)?\.usage_/);
    expect(memberKeysClean).not.toMatch(/\buser(?:\?)?\.quota(?:\?)?\.limit_/);

    // No other page may directly render stale user.quota from top-level ['auth-me']
    // without an explicit same-snapshot contract.
    const staleUserQuotaPages: string[] = [];
    for (const [path, src] of Object.entries(pageFiles)) {
      if (path.endsWith('/MemberKeysPage.tsx')) continue;
      const clean = stripComments(src);
      if (/\buser(?:\?)?\.quota\b/.test(clean) || /const\s*\{[^}]*\bquota\b[^}]*\}\s*=\s*user\b/.test(clean)) {
        staleUserQuotaPages.push(path);
      }
    }
    expect(
      staleUserQuotaPages,
      `pages reading top-level user.quota directly (risk of stale auth-me skew): ${staleUserQuotaPages.join(', ')}`,
    ).toEqual([]);
  });

  it('[S14] protects [' + "'auth-me'" + '] cache writes: partial quota sync must preserve dataUpdatedAt and never extend unvalidated snapshots', () => {
    const ALLOWED_AUTH_ME_WRITERS = [
      '/App.tsx',
      '/MemberDashboardPage.tsx',
      '/ProfilePage.tsx',
      '/prefetch.ts',
    ];
    const authMeWriteRe = /setQuer(?:y|ies)Data(?:<[^>]+>)?\s*\(\s*(?:\{\s*queryKey\s*:\s*)?\[\s*['"]auth-me['"]\s*\]/;
    // Negative self-check for setQueriesData bypass
    expect(authMeWriteRe.test("qc.setQueriesData({ queryKey: ['auth-me'] }, fn)")).toBe(true);
    expect(authMeWriteRe.test("qc.setQueryData(['auth-me'], fn)")).toBe(true);
    expect(authMeWriteRe.test("qc.setQueryData(['other'], fn)")).toBe(false);
    const matchedWriters: string[] = [];
    const unauthorizedWriters: string[] = [];
    for (const [path, src] of Object.entries(appSrcFiles)) {
      const clean = stripComments(src);
      if (authMeWriteRe.test(clean)) {
        matchedWriters.push(path);
        if (!ALLOWED_AUTH_ME_WRITERS.some((suffix) => path.endsWith(suffix))) {
          unauthorizedWriters.push(path);
        }
      }
    }
    expect(
      matchedWriters.length,
      `S14 non-vacuous guard: expected all ${ALLOWED_AUTH_ME_WRITERS.length} whitelisted ['auth-me'] writers to match, got: ${matchedWriters.join(', ')}`,
    ).toBe(ALLOWED_AUTH_ME_WRITERS.length);
    expect(
      unauthorizedWriters,
      `unauthorized ['auth-me'] cache writers: ${unauthorizedWriters.join(', ')}`,
    ).toEqual([]);

    const prefetchEntry = Object.entries(appSrcFiles).find(([p]) => p.endsWith('/prefetch.ts'));
    expect(prefetchEntry).toBeDefined();
    const prefetchClean = stripComments(prefetchEntry![1]);
    const fnStart = prefetchClean.indexOf('export function syncAuthMeQuotaFromKeysResponse');
    expect(fnStart).toBeGreaterThan(-1);
    const fnEnd = prefetchClean.indexOf('\nexport ', fnStart + 1);
    const syncFn = fnEnd > -1 ? prefetchClean.slice(fnStart, fnEnd) : prefetchClean.slice(fnStart);

    // 1. FE-01 cross-tab token guard
    expect(syncFn).toContain('getStoredToken() !== reqToken');
    // 2. Writes ['member-keys-quota'] BEFORE early-returning on missing ['auth-me']
    const quotaWriteIdx = syncFn.indexOf("['member-keys-quota']");
    const authReadIdx = syncFn.indexOf("getQueryData<UserProfile | null>(['auth-me'])");
    expect(quotaWriteIdx).toBeGreaterThan(-1);
    expect(authReadIdx).toBeGreaterThan(quotaWriteIdx);
    // 3. Preserves dataUpdatedAt and restricts saveMatchingAuthSnapshot strictly to the prevUpdatedAt > 0 branch
    expect(syncFn).toContain("getQueryState(['auth-me'])?.dataUpdatedAt");
    const ifMatch = syncFn.match(/if\s*\([^)]*prevUpdatedAt\s*>\s*0[^)]*\)/);
    expect(ifMatch?.index).toBeGreaterThan(-1);
    const ifIdx = ifMatch!.index!;
    const elseIdx = syncFn.indexOf('} else {', ifIdx);
    expect(elseIdx).toBeGreaterThan(ifIdx);

    const beforeIf = syncFn.slice(0, ifIdx);
    const validatedBranch = syncFn.slice(ifIdx, elseIdx);
    const unvalidatedBranch = syncFn.slice(elseIdx);

    expect(beforeIf).not.toContain('saveMatchingAuthSnapshot(');
    expect(validatedBranch).toContain('saveMatchingAuthSnapshot(');
    expect(validatedBranch).toMatch(
      /setQueryData\(\s*\[\s*['"]auth-me['"]\s*\],\s*next,\s*\{\s*updatedAt:\s*prevUpdatedAt\s*\}\s*\)/,
    );
    expect(unvalidatedBranch).not.toContain('saveMatchingAuthSnapshot(');
    expect(unvalidatedBranch).toMatch(
      /setQueryData\(\s*\[\s*['"]auth-me['"]\s*\],\s*next,\s*\{\s*updatedAt:\s*0\s*\}\s*\)/,
    );
  });

  it('[S15] keeps Codex official client allowlist copy aligned with client_gate.rs (no stale CLI-only wording)', () => {
    const targetSuffixes = [
      '/AdminSettingsLogsPage.tsx',
      '/AdminAccountsPage.tsx',
      '/AdminOverviewPage.tsx',
    ];
    const stalePatterns = [
      /仅\s*Codex\s*CLI\s*请求/,
      /只放行\s*Codex\s*CLI\s*与\s*OpenAI\s*官方\s*SDK/,
      /仅放行\s*Codex\s*CLI\s*与\s*OpenAI\s*SDK/,
      /仅允许\s*Codex\s*CLI\s*\/\s*OpenAI\s*SDK\s*访问/,
    ];
    const checkCopy = (clean: string): string[] =>
      stalePatterns.filter((re) => re.test(clean)).map((re) => re.source);

    // Negative self-check
    expect(checkCopy('<div>开启后仅 Codex CLI 请求可调度到此账号</div>')).toHaveLength(1);
    expect(checkCopy('<div>只放行 Codex CLI 与 OpenAI 官方 SDK</div>')).toHaveLength(1);
    expect(checkCopy('<div>开启后仅 Codex 官方客户端（CLI / Desktop / Computer Use 等）请求可调度</div>')).toEqual([]);

    let checked = 0;
    const violations: string[] = [];
    for (const [path, src] of Object.entries(pageFiles)) {
      if (!targetSuffixes.some((s) => path.endsWith(s))) continue;
      checked += 1;
      const clean = stripComments(src);
      const hits = checkCopy(clean);
      if (hits.length > 0) {
        violations.push(`${path}: stale CLI-only copy matched ${hits.join(', ')}`);
      }
    }
    expect(checked).toBe(targetSuffixes.length);
    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('[S16] forbids regex HTML script/style tag filters across all frontend source and test files (CodeQL js/bad-tag-filter guard)', () => {
    // Build matchers dynamically without literal `<script...></script>` regexes so this guard
    // never trips CodeQL js/bad-tag-filter itself.
    const openTagToken = '<(?:' + 'scr' + 'ipt|' + 'sty' + 'le)(?:\\\\b|(?=[\\[\\s>.]))';
    const wildcardBody = '(?:\\[\\^>\\][*+]|\\[\\\\s\\\\S\\][*+]|\\.[*+])';
    const closeTagToken = '<\\\\\\/(?:' + 'scr' + 'ipt|' + 'sty' + 'le)';
    const regexLiteralTagFilter = new RegExp(
      `(?:^|[(=,:\\s])\\/[^\\n]*${openTagToken}[^\\n]*${wildcardBody}[^\\n]*${closeTagToken}[^\\n]*\\/`,
      'i',
    );
    const ctorTagFilter = new RegExp(
      `new\\s+RegExp\\s*\\([^\\n)]*${openTagToken}[^\\n)]*${wildcardBody}[^\\n)]*<\\\\?\\/(?:scr` +
        `ipt|sty` +
        `le)`,
      'i',
    );
    const scanForBadTagRegex = (clean: string): boolean =>
      regexLiteralTagFilter.test(clean) || ctorTagFilter.test(clean);

    // Negative & positive self-checks (including original CodeQL Alert #12 / #74 / #77 patterns)
    const sampleBadLiteral = 'const m = html.match(/' + '<scr' + 'ipt\\b[^>]*>[\\s\\S]*?<\\/' + 'scr' + 'ipt>/gi);';
    const sampleBadStyle = 'const s = raw.replace(/' + '<sty' + 'le\\b[^>]*>.*?<\\/' + 'sty' + 'le>/gi, "");';
    const sampleBadAlert12Style = 'const s = raw.replace(/' + '<sty' + 'le[\\s\\S]*?<\\/' + 'sty' + 'le>/gi, " ");';
    const sampleBadAlert12Script = 'const s = raw.replace(/' + '<scr' + 'ipt[\\s\\S]*?<\\/' + 'scr' + 'ipt>/gi, " ");';
    const sampleBadPlusQuantifier = 'const s = raw.replace(/' + '<scr' + 'ipt[^>]+>[\\s\\S]+?<\\/' + 'scr' + 'ipt>/gi, "");';
    const sampleBadCtor = 'const r = new RegExp("<scr' + 'ipt[^>]*>.*?</scr' + 'ipt>", "gi");';
    const sampleHtmlFixture = 'const html = "<sty' + 'le>.x{}</sty' + 'le><scr' + 'ipt>alert(1)</scr' + 'ipt>";';
    expect(scanForBadTagRegex(sampleBadLiteral)).toBe(true);
    expect(scanForBadTagRegex(sampleBadStyle)).toBe(true);
    expect(scanForBadTagRegex(sampleBadAlert12Style)).toBe(true);
    expect(scanForBadTagRegex(sampleBadAlert12Script)).toBe(true);
    expect(scanForBadTagRegex(sampleBadPlusQuantifier)).toBe(true);
    expect(scanForBadTagRegex(sampleBadCtor)).toBe(true);
    expect(scanForBadTagRegex(sampleHtmlFixture)).toBe(false);
    expect(scanForBadTagRegex('const doc = new DOMParser().parseFromString(raw, "text/html");')).toBe(false);

    const allFiles: Array<[string, string]> = [
      ...Object.entries(appSrcFiles),
      ...Object.entries(testFiles),
    ];
    let checked = 0;
    const violations: string[] = [];
    for (const [path, src] of allFiles) {
      if (path.endsWith('/source_invariants.test.ts')) continue;
      checked += 1;
      const clean = stripComments(src);
      if (scanForBadTagRegex(clean)) {
        violations.push(`${path}: contains regex HTML <script>/<style> tag filter; use DOMParser or a boundary-checked scanner`);
      }
    }
    expect(checked).toBeGreaterThanOrEqual(35);
    expect(violations, violations.join('\n')).toEqual([]);
  });
});
