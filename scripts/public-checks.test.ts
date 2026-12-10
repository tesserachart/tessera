import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import {
  BRANCH_PREFIX,
  type Entry,
  PRIVATE_PATHS_FILE,
  WORKFLOWS,
  entries,
  isPrivate,
  mirror,
  parsePrivatePaths,
  privatePathsAt,
  publicTree,
  pullRequestTree,
} from './public-checks.ts';

const repo = join(import.meta.dirname, '..');
const script = join(import.meta.dirname, 'public-checks.ts');
const env = {
  ...process.env,
  GIT_CONFIG_GLOBAL: '/dev/null',
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_AUTHOR_NAME: 'Fixture',
  GIT_AUTHOR_EMAIL: 'fixture@example.com',
  GIT_COMMITTER_NAME: 'Fixture',
  GIT_COMMITTER_EMAIL: 'fixture@example.com',
};

const PRIVATE = ['.agents/skills/product-marketing', PRIVATE_PATHS_FILE];
const entry = (path: string, object = '0'.repeat(40)): Entry => ({ mode: '100644', type: 'blob', object, path });
const paths = (list: readonly Entry[] | string) => {
  if (typeof list === 'string') throw new Error(list);
  return list.map((e) => e.path).sort();
};

const workflowsDir = join(repo, WORKFLOWS);
const workflowFiles = readdirSync(workflowsDir).filter((name) => name.endsWith('.yml'));
const workflow = (name: string) => readFileSync(join(workflowsDir, name), 'utf8');
const triggers = (text: string) =>
  text.slice(text.indexOf('\non:\n'), text.search(/\n(permissions|concurrency|env|jobs):/));
const steps = (text: string) => text.split(/\n(?=\s+- )/);

describe('the private paths', () => {
  it('are one list, which keeps itself and this mirror private', () => {
    const list = privatePathsAt(repo, 'HEAD');
    expect(list).toEqual(
      expect.arrayContaining([
        '.agents/skills/marketing',
        '.agents/skills/product-marketing',
        PRIVATE_PATHS_FILE,
        'scripts/public-checks.ts',
        'scripts/public-checks.test.ts',
      ]),
    );
    expect(() => parsePrivatePaths('[]')).toThrow();
    expect(() => parsePrivatePaths('{"a": 1}')).toThrow();
  });

  it('never reach this repository’s public tree, and nothing else is dropped', () => {
    const list = privatePathsAt(repo, 'HEAD');
    const all = entries(repo, 'HEAD').map((e) => e.path);
    const mirrored = new Set(entries(repo, publicTree(repo, 'HEAD')).map((e) => e.path));
    expect([...mirrored].filter((path) => isPrivate(path, list))).toEqual([]);
    expect(all.filter((path) => !mirrored.has(path))).toEqual(all.filter((path) => isPrivate(path, list)));
    expect(all.filter((path) => isPrivate(path, list))).toEqual(
      expect.arrayContaining(['.agents/skills/product-marketing/SKILL.md', 'scripts/public-checks.ts']),
    );
  });
});

describe('the public tree of a pull request', () => {
  const published = [
    entry('README.md'),
    entry('docs/dev.md'),
    entry('crates/core/lib.rs'),
    entry('.agents/skills/e2e/SKILL.md'),
    entry(`${WORKFLOWS}/ci.yml`),
  ];
  const base = [
    ...published,
    entry('.agents/skills/product-marketing/SKILL.md'),
    entry('.agents/skills/brag/SKILL.md'),
    entry('docs/internal-plan.md'),
  ];
  const tree = (head: Entry[], changed: string[]) =>
    pullRequestTree({ published, base, head, changed, privatePaths: PRIVATE });

  it('is the public main with only the pull request’s public changes', () => {
    const head = [
      ...base.filter((e) => e.path !== 'README.md'),
      entry('crates/core/lib.rs', '1'.repeat(40)),
      entry('crates/new/lib.rs'),
      entry('.agents/skills/product-marketing/plan.md'),
    ];
    const result = tree(head, [
      'README.md',
      'crates/core/lib.rs',
      'crates/new/lib.rs',
      '.agents/skills/product-marketing/plan.md',
    ]);
    expect(paths(result)).toEqual([
      '.agents/skills/e2e/SKILL.md',
      `${WORKFLOWS}/ci.yml`,
      'crates/core/lib.rs',
      'crates/new/lib.rs',
      'docs/dev.md',
    ]);
    expect((result as Entry[]).find((e) => e.path === 'crates/core/lib.rs')!.object).toBe('1'.repeat(40));
  });

  it('never carries a file the pull request did not change, so a file main dropped stays dropped', () => {
    const head = [...base, entry('docs/deleted-on-main-since.md')];
    expect(paths(tree(head, []))).toEqual(paths(published));
  });

  it('falls back on a change to the workflows', () => {
    expect(tree([...base, entry(`${WORKFLOWS}/ci.yml`, '1'.repeat(40))], [`${WORKFLOWS}/ci.yml`])).toBe(
      `it changes ${WORKFLOWS}, which the public runners take only from main`,
    );
  });

  it('falls back on a change to a path main has and the public main never got, file or directory', () => {
    const head = [...base, entry('docs/internal-plan.md', '1'.repeat(40)), entry('.agents/skills/brag/new.md')];
    expect(tree(head, ['docs/internal-plan.md', '.agents/skills/brag/new.md'])).toBe(
      'the public repository has never had .agents/skills/brag, docs/internal-plan.md',
    );
  });

  it('falls back when private files move to a new path', () => {
    const head = [
      ...base.filter((e) => !e.path.startsWith('.agents/skills/product-marketing')),
      entry('.agents/skills/mkt/SKILL.md'),
    ];
    expect(tree(head, ['.agents/skills/product-marketing/SKILL.md', '.agents/skills/mkt/SKILL.md'])).toBe(
      'it moves private files to a path the public repository does not have',
    );
  });
});

describe('mirroring a pull request', () => {
  let root: string;
  let work: string;
  const git = (...args: string[]) => execFileSync('git', args, { cwd: work, env, encoding: 'utf8' }).trim();
  const write = (path: string, text = path) => {
    mkdirSync(dirname(join(work, path)), { recursive: true });
    writeFileSync(join(work, path), text);
  };
  const commit = (message: string) => {
    git('add', '-A');
    git('commit', '-q', '-m', message);
    return git('rev-parse', 'HEAD');
  };

  let main: string;
  let published: string;

  beforeEach(() => {
    root = mkdtempSync(join(tmpdir(), 'public-checks-'));
    work = root;
    git('init', '-q', '-b', 'main', 'internal');
    work = join(root, 'internal');
    write('README.md');
    write('crates/core/lib.rs');
    write(`${WORKFLOWS}/ci.yml`, 'main ci');
    write('.agents/skills/product-marketing/SKILL.md', 'private plan');
    write(PRIVATE_PATHS_FILE, JSON.stringify(PRIVATE));
    main = commit('main');
    published = git('commit-tree', publicTree(work, main), '-m', 'public main');
    git('checkout', '-q', '-b', 'feature');
  });

  afterEach(() => rmSync(root, { recursive: true, force: true }));

  const run = (head: string, pr = 7) =>
    mirror({ repo: work, head, main, published, source: 'owner/internal', pr, run: '42.1' });

  it('puts the public change on the public main, with nothing private and a new commit on each run', () => {
    write('crates/core/lib.rs', 'changed');
    write('.agents/skills/product-marketing/new.md', 'more private plan');
    const head = commit('feature');
    const result = run(head);
    if (!('commit' in result)) throw new Error(result.fallback);
    expect(git('rev-parse', `${result.commit}^`)).toBe(published);
    expect(git('diff', '--name-only', published, result.commit)).toBe('crates/core/lib.rs');
    expect(git('log', '-1', '--format=%B', result.commit)).toContain(`Run: 42.1\nMirrors: owner/internal@${head}`);
    const again = mirror({ repo: work, head, main, published, source: 'owner/internal', pr: 7, run: '42.2' });
    expect(again).not.toEqual(result);
  });

  it('keeps private a path the pull request’s own list adds', () => {
    write('.agents/skills/sales/SKILL.md', 'new private skill');
    write(PRIVATE_PATHS_FILE, JSON.stringify([...PRIVATE, '.agents/skills/sales']));
    write('crates/core/lib.rs', 'changed');
    const result = run(commit('a new private skill'));
    if (!('commit' in result)) throw new Error(result.fallback);
    expect(git('ls-tree', '-r', '--name-only', result.commit)).not.toContain('.agents/skills/sales');
  });

  it('falls back when the pull request breaks the list', () => {
    write(PRIVATE_PATHS_FILE, 'not json');
    expect(run(commit('broken list'))).toEqual({
      fallback: `its ${PRIVATE_PATHS_FILE} is missing or not a list of paths`,
    });
  });

  it('prints the commit for the workflow to push', () => {
    write('crates/core/lib.rs', 'changed');
    const head = commit('feature');
    const out = spawnSync(
      process.execPath,
      [script, 'mirror', '--head', head, '--main', main, '--published', published, '--source', 'o/r', '--pr', '9'],
      { cwd: work, env, encoding: 'utf8' },
    );
    expect(out.stderr).toBe('');
    expect(out.stdout).toMatch(/^commit=[0-9a-f]{40}\n$/);
  });
});

describe('the public runners', () => {
  it('run only CI on a mirrored pull request branch, and CI reaches no secret', () => {
    const onBranch = workflowFiles.filter((name) => triggers(workflow(name)).includes(BRANCH_PREFIX));
    expect(onBranch).toEqual(['checks-report.yml', 'ci.yml']);
    expect(triggers(workflow('checks-report.yml'))).toMatch(/^ {2}workflow_run:$/m);
    expect(triggers(workflow('ci.yml'))).toContain(`branches: [main, '${BRANCH_PREFIX}*']`);
    for (const name of workflowFiles.filter((n) => n !== 'ci.yml')) {
      const push = /^ {2}push:\n((?: {4}.*\n)+)/m.exec(triggers(workflow(name)))?.[1];
      if (push === undefined) continue;
      expect(push, name).toMatch(/^ {4}(branches: \[main\]|tags: \[[^\]]*\])$/m);
      expect(push, name).not.toMatch(/branches-ignore|branches: \[(?!main\])/);
    }
    expect(workflow('ci.yml')).not.toMatch(/secrets[.:]/);
  });

  it('report back only a push the public repository made itself, with a token kept to main', () => {
    const report = workflow('checks-report.yml');
    expect(report).toContain("!github.event.repository.private && github.event.workflow_run.event == 'push'");
    expect(report).toContain('github.event.workflow_run.head_repository.full_name == github.repository');
    expect(report).toContain('environment: report-checks');
    expect(report).toContain('-f context="PR check"');
    expect(report).not.toContain('actions/checkout');
  });

  it('mirror only a pull request into main from this private repository, running nothing the pull request wrote', () => {
    const text = workflow('public-checks.yml');
    expect(triggers(text)).toBe('\non:\n  pull_request_target:\n    types: [opened, synchronize, reopened, closed]\n');
    const guards = [...text.matchAll(/^ {4}if: (.+)$/gm)].map((m) => m[1]!);
    expect(guards).toHaveLength(2);
    for (const guard of guards) {
      expect(guard).toContain('github.event.pull_request.head.repo.full_name == github.repository');
      expect(guard).toContain('github.event.repository.private');
      expect(guard).toContain('github.event.pull_request.base.ref == github.event.repository.default_branch');
    }
    expect([...text.matchAll(/^ {4}environment: (.+)$/gm)].map((m) => m[1])).toEqual([
      'public-checks',
      'public-checks',
    ]);
    const checkout = steps(text).find((s) => s.includes('actions/checkout@'))!;
    expect(checkout).toContain('ref: ${{ github.event.repository.default_branch }}');
    expect(text).not.toMatch(/bun (install|run)|\.\/\.github\/actions/);
    for (const step of steps(text).filter((s) => s.includes('secrets.'))) {
      expect(step).not.toMatch(/\bbun\b/);
      expect(step).toContain('secrets.PUBLIC_CHECKS_TOKEN');
    }
  });

  it('show PR check pending before anything else, so nothing passes before it ran', () => {
    const mirrorJob = steps(workflow('public-checks.yml')).filter((s) => s.trimStart().startsWith('- '));
    expect(mirrorJob[0]).toContain('-f state=pending -f context="PR check"');
  });

  it('give PR check from our own runners when the public runners cannot take the pull request', () => {
    const ci = workflow('ci.yml');
    expect(ci).toContain(
      "if: github.event_name != 'pull_request' || vars.PUBLIC_CHECKS_REPOSITORY == '' || github.event.pull_request.head.repo.full_name != github.repository || github.event.pull_request.base.ref != github.event.repository.default_branch || github.actor == 'dependabot[bot]'",
    );
    expect(ci).toContain("save-cache: ${{ github.ref == 'refs/heads/main' }}");
    const status = steps(ci).find((s) => s.includes('- name: PR check'))!;
    expect(status).toContain("github.event_name == 'workflow_dispatch' && github.ref != 'refs/heads/main'");
    expect(status).toContain('-f context="PR check"');
    const fallback = steps(workflow('public-checks.yml')).find((s) => s.includes('gh workflow run ci.yml'))!;
    expect(fallback).toContain("if: ${{ failure() || steps.tree.outputs.fallback != '' }}");
    expect(ci).toMatch(/^ {2}workflow_dispatch:$/m);
  });
});
