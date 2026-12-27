// @vitest-environment node
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

describe('Cross-stack API & contract verification (C1–C5)', () => {
  it('passes scripts/verify-cross-stack-contracts.py with exit code 0', () => {
    const repoRoot = resolve(
      decodeURIComponent(new URL('../../../..', import.meta.url).pathname),
    );
    const scriptPath = resolve(repoRoot, 'scripts/verify-cross-stack-contracts.py');
    const output = execFileSync('python3', [scriptPath], {
      cwd: repoRoot,
      encoding: 'utf8',
      stdio: 'pipe',
    });
    expect(output).toContain('All cross-stack contract checks PASSED.');
  });
});
