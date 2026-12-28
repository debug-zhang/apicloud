// @vitest-environment node
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

describe('Cross-stack API & contract verification (C1–C8)', () => {
  const repoRoot = resolve(
    decodeURIComponent(new URL('../../../..', import.meta.url).pathname),
  );

  it('passes scripts/verify-cross-stack-contracts.py with exit code 0', () => {
    const scriptPath = resolve(repoRoot, 'scripts/verify-cross-stack-contracts.py');
    const output = execFileSync('python3', [scriptPath], {
      cwd: repoRoot,
      encoding: 'utf8',
      stdio: 'pipe',
    });
    expect(output).toContain('All cross-stack contract checks PASSED.');
  });

  it('passes scripts/tests Python unit tests for the contract verifier itself', () => {
    const output = execFileSync(
      'python3',
      [
        '-c',
        [
          'import sys, unittest',
          'suite = unittest.defaultTestLoader.discover("scripts/tests", pattern="test_*.py")',
          'res = unittest.TextTestRunner(stream=sys.stdout, verbosity=2).run(suite)',
          'sys.exit(0 if res.wasSuccessful() and res.testsRun > 0 else 1)',
        ].join('; '),
      ],
      {
        cwd: repoRoot,
        encoding: 'utf8',
        stdio: 'pipe',
      },
    );
    const ranMatch = output.match(/Ran (\d+) tests?/);
    expect(ranMatch, `Expected unittest summary in output:\n${output}`).not.toBeNull();
    expect(Number(ranMatch![1])).toBeGreaterThan(0);
    expect(output).toMatch(/(?:^|\n)OK(?:\s|$)/);
  });
});
