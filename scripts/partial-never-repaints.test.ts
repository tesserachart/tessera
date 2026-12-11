import { join } from 'node:path';
import { ESLint } from 'eslint';
import { describe, expect, it } from 'vitest';

const repo = join(import.meta.dirname, '..');
const DRAWS_EACH_FILLING_ANSWER = `export function follow(refill: { ask(...a: unknown[]): void }, draw: (a: unknown) => void) {
  refill.ask('newest', () => Promise.resolve({ filling: true }), draw, draw);
}
`;
const DRAWS_THE_WHOLE_ANSWER = `export function follow(refill: { ask(...a: unknown[]): void }, draw: (a: unknown) => void) {
  refill.ask('newest', () => Promise.resolve({ filling: true }), draw);
}
`;

const syntaxLint = new ESLint({
  cwd: repo,
  ruleFilter: ({ ruleId }) => ruleId === 'no-restricted-syntax',
  overrideConfig: { languageOptions: { parserOptions: { projectService: false } } },
});

async function partialRepaints(code: string, filePath: string): Promise<number> {
  const [result] = await syntaxLint.lintText(code, { filePath: join(repo, filePath) });
  return (result?.messages ?? []).filter(
    (m) => m.ruleId === 'no-restricted-syntax' && m.message.startsWith('Partial is fine'),
  ).length;
}

describe('a result measured across sessions never repaints from part of its history', () => {
  it('fails lint where a desk feed draws an answer still filling, outside the feeds whose pieces stay true', async () => {
    expect(await partialRepaints(DRAWS_EACH_FILLING_ANSWER, 'apps/desktop/src/market/flow/profiles.ts')).toBe(1);
    expect(await partialRepaints(DRAWS_EACH_FILLING_ANSWER, 'apps/desktop/src/chart/layers/orderflow/delta.ts')).toBe(
      1,
    );
    expect(await partialRepaints(DRAWS_THE_WHOLE_ANSWER, 'apps/desktop/src/market/flow/profiles.ts')).toBe(0);
    expect(await partialRepaints(DRAWS_EACH_FILLING_ANSWER, 'apps/desktop/src/market/flow/footprints.ts')).toBe(0);
    expect(await partialRepaints(DRAWS_EACH_FILLING_ANSWER, 'apps/desktop/src/market/flow/bigTrades.ts')).toBe(0);
  }, 60_000);
});
