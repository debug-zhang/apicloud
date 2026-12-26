import type { ComponentType } from 'react';
import { describe, expect, it } from 'vitest';
import { render } from '@testing-library/react';
import * as LucideIcons from 'lucide-react';

const sourceModules = import.meta.glob<string>(
  ['../../**/*.{ts,tsx}', '!../../__tests__/**', '!../../test/**'],
  { query: '?raw', import: 'default', eager: true }
);

function stripComments(block: string): string {
  return block.replace(/\/\*[\s\S]*?\*\//g, ' ').replace(/\/\/[^\n]*/g, ' ');
}

function extractImportedLucideIcons(sources: Record<string, string>): string[] {
  const names = new Set<string>();
  const importRe = /import\s*\{([^}]+)\}\s*from\s*['"]lucide-react['"]/gs;
  for (const content of Object.values(sources)) {
    for (const match of content.matchAll(importRe)) {
      const cleanedBlock = stripComments(match[1]);
      for (const raw of cleanedBlock.split(',')) {
        const cleaned = raw.trim();
        if (!cleaned || /^type\s+/.test(cleaned)) continue;
        const orig = cleaned.split(/\s+as\s+/)[0].trim();
        if (orig) names.add(orig);
      }
    }
  }
  return Array.from(names).sort();
}

describe('lucide-react icon exports and SVG rendering regression', () => {
  it('exports and renders every lucide-react icon imported across frontend/src', () => {
    const iconNames = extractImportedLucideIcons(sourceModules);
    expect(iconNames.length).toBeGreaterThanOrEqual(50);

    const iconMap = LucideIcons as unknown as Record<
      string,
      ComponentType<{ className?: string }> | undefined
    >;

    for (const name of iconNames) {
      const Icon = iconMap[name];
      expect(Icon, `lucide-react missing expected export "${name}"`).toBeDefined();
      if (!Icon) continue;
      const { container, unmount } = render(<Icon className="w-4 h-4" />);
      const svg = container.querySelector('svg');
      expect(svg, `lucide-react icon "${name}" did not render an <svg>`).not.toBeNull();
      expect(svg?.getAttribute('class')).toContain('w-4');
      unmount();
    }
  });
});
