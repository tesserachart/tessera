import { readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { describe, expect, it } from 'vitest';

const root = join(import.meta.dirname, '../../..');
const SCANNED = ['apps/desktop/src', 'packages/ui/src', 'packages/chart/src'];

function files(dir: string): string[] {
  return readdirSync(join(root, dir), { withFileTypes: true, recursive: true })
    .filter((e) => e.isFile() && /\.(css|tsx?)$/.test(e.name))
    .map((e) => relative(root, join(e.parentPath, e.name)));
}

function shoutingRules(): string[] {
  const found: string[] = [];
  for (const file of SCANNED.flatMap(files)) {
    const text = readFileSync(join(root, file), 'utf8');
    if (file.endsWith('.css')) {
      for (const [, selector, body] of text.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
        if (!/text-transform:\s*uppercase/.test(body!)) continue;
        const capsWholeLabel = selector!.split(',').some((s) => !s.trim().endsWith('::first-letter'));
        if (capsWholeLabel) found.push(`${file}: ${selector!.trim()}`);
      }
    } else if (/textTransform:\s*['"]uppercase['"]/.test(text)) {
      found.push(`${file}: textTransform uppercase`);
    }
  }
  return found;
}

function capitalisedCounts(): string[] {
  const found: string[] = [];
  for (const file of SCANNED.flatMap(files).filter((f) => !f.endsWith('.css'))) {
    const text = readFileSync(join(root, file), 'utf8');
    for (const [call] of text.matchAll(/\bplural\([^,()]+(?:\([^()]*\))?[^,()]*,\s*['"`][A-Z][^'"`]*['"`]/g)) {
      found.push(`${file}: ${call}`);
    }
  }
  return found;
}

describe('labels read in sentence case across the desk', () => {
  it('no stylesheet or inline style turns a label into capitals', () => {
    expect(shoutingRules()).toEqual([]);
  });

  it('a counted noun stays lower case, as in "2 trades"', () => {
    expect(capitalisedCounts()).toEqual([]);
  });
});
