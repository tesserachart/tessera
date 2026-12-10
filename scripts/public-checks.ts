import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

export const PRIVATE_PATHS_FILE = 'scripts/private-paths.json';
export const WORKFLOWS = '.github/workflows';
export const BRANCH_PREFIX = 'ci/pr-';
const AUTHOR = { name: 'github-actions[bot]', email: '41898282+github-actions[bot]@users.noreply.github.com' };

export interface Entry {
  mode: string;
  type: string;
  object: string;
  path: string;
}

export type Mirror = { commit: string } | { fallback: string };

const within = (path: string, dir: string) => path === dir || path.startsWith(`${dir}/`);

export const isPrivate = (path: string, privatePaths: readonly string[]) =>
  privatePaths.some((dir) => within(path, dir));

export function parsePrivatePaths(text: string): string[] {
  const list: unknown = JSON.parse(text);
  if (!Array.isArray(list) || list.length === 0 || !list.every((p) => typeof p === 'string' && p !== '')) {
    throw new Error(`${PRIVATE_PATHS_FILE} must list at least one path`);
  }
  return list as string[];
}

function prefixes(path: string): string[] {
  const parts = path.split('/');
  return parts.map((_, i) => parts.slice(0, i + 1).join('/'));
}

const prefixSet = (paths: Iterable<string>) => new Set([...paths].flatMap(prefixes));

export interface PullRequestTrees {
  published: readonly Entry[];
  base: readonly Entry[];
  head: readonly Entry[];
  changed: readonly string[];
  privatePaths: readonly string[];
}

export function pullRequestTree({ published, base, head, changed, privatePaths }: PullRequestTrees): Entry[] | string {
  if (changed.some((path) => within(path, WORKFLOWS))) {
    return `it changes ${WORKFLOWS}, which the public runners take only from main`;
  }
  const tree = new Map(published.map((entry) => [entry.path, entry]));
  const headByPath = new Map(head.map((entry) => [entry.path, entry]));
  const publishedPrefixes = prefixSet(tree.keys());
  const basePrefixes = prefixSet(base.map((entry) => entry.path));
  const firstUnpublished = (path: string) => prefixes(path).find((prefix) => !publishedPrefixes.has(prefix));
  const hidden: string[] = [];
  let removesPrivate = false;
  let addsDirectory = false;
  for (const path of changed) {
    const unpublished = firstUnpublished(path);
    const keptPrivate = isPrivate(path, privatePaths) || (unpublished !== undefined && basePrefixes.has(unpublished));
    const entry = headByPath.get(path);
    if (keptPrivate) {
      if (entry === undefined) removesPrivate = true;
      else if (!isPrivate(path, privatePaths)) hidden.push(unpublished!);
      continue;
    }
    if (entry === undefined) {
      tree.delete(path);
      continue;
    }
    if (unpublished !== undefined && unpublished !== path) addsDirectory = true;
    tree.set(path, entry);
  }
  if (hidden.length > 0) return `the public repository has never had ${[...new Set(hidden)].sort().join(', ')}`;
  if (removesPrivate && addsDirectory) return 'it moves private files to a path the public repository does not have';
  return [...tree.values()];
}

function git(repo: string, args: string[], options: { input?: string; env?: NodeJS.ProcessEnv } = {}): string {
  return execFileSync('git', args, {
    cwd: repo,
    encoding: 'utf8',
    input: options.input,
    env: { ...process.env, ...options.env },
    maxBuffer: 256 * 1024 * 1024,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
}

export function entries(repo: string, treeish: string): Entry[] {
  return git(repo, ['ls-tree', '-r', '-z', '--full-tree', treeish])
    .split('\0')
    .filter(Boolean)
    .map((line) => {
      const tab = line.indexOf('\t');
      const [mode, type, object] = line.slice(0, tab).split(' ') as [string, string, string];
      return { mode, type, object, path: line.slice(tab + 1) };
    });
}

export function privatePathsAt(repo: string, commit: string): string[] {
  return parsePrivatePaths(git(repo, ['show', `${commit}:${PRIVATE_PATHS_FILE}`]));
}

function writeTree(repo: string, tree: readonly Entry[], privatePaths: readonly string[]): string {
  const dir = mkdtempSync(join(tmpdir(), 'public-checks-'));
  const env = { GIT_INDEX_FILE: join(dir, 'index') };
  try {
    git(repo, ['read-tree', '--empty'], { env });
    const records = tree.map(({ mode, type, object, path }) => `${mode} ${type} ${object}\t${path}\0`).join('');
    git(repo, ['update-index', '-z', '--index-info'], { env, input: records });
    const written = git(repo, ['write-tree'], { env }).trim();
    const left = entries(repo, written)
      .map((entry) => entry.path)
      .filter((path) => isPrivate(path, privatePaths));
    if (left.length > 0) throw new Error(`private paths left in the public tree: ${left.join(', ')}`);
    return written;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

export function publicTree(repo: string, commit: string): string {
  const privatePaths = privatePathsAt(repo, commit);
  return writeTree(
    repo,
    entries(repo, commit).filter((entry) => !isPrivate(entry.path, privatePaths)),
    privatePaths,
  );
}

export interface MirrorRequest {
  repo: string;
  head: string;
  main: string;
  published: string;
  source: string;
  pr: number;
  run: string;
}

export function mirror({ repo, head, main, published, source, pr, run }: MirrorRequest): Mirror {
  let privatePaths = privatePathsAt(repo, main);
  try {
    privatePaths = [...new Set([...privatePaths, ...privatePathsAt(repo, head)])];
  } catch {
    return { fallback: `its ${PRIVATE_PATHS_FILE} is missing or not a list of paths` };
  }
  const base = git(repo, ['merge-base', main, head]).trim();
  const changed = git(repo, ['diff', '--name-only', '--no-renames', '-z', base, head]).split('\0').filter(Boolean);
  const tree = pullRequestTree({
    published: entries(repo, published),
    base: entries(repo, base),
    head: entries(repo, head),
    changed,
    privatePaths,
  });
  if (typeof tree === 'string') return { fallback: tree };
  const headSha = git(repo, ['rev-parse', head]).trim();
  const commit = git(repo, ['commit-tree', writeTree(repo, tree, privatePaths), '-p', published], {
    input: `Checks ${source}#${String(pr)}\n\nRun: ${run}\nMirrors: ${source}@${headSha}\n`,
    env: {
      GIT_AUTHOR_NAME: AUTHOR.name,
      GIT_AUTHOR_EMAIL: AUTHOR.email,
      GIT_COMMITTER_NAME: AUTHOR.name,
      GIT_COMMITTER_EMAIL: AUTHOR.email,
    },
  }).trim();
  return { commit };
}

if (import.meta.main) {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      head: { type: 'string' },
      main: { type: 'string', default: 'HEAD' },
      published: { type: 'string' },
      source: { type: 'string' },
      pr: { type: 'string' },
      run: { type: 'string', default: 'local' },
    },
  });
  const repo = process.cwd();
  if (positionals[0] === 'tree' && positionals[1]) {
    console.info(publicTree(repo, positionals[1]));
  } else if (positionals[0] === 'mirror' && values.head && values.published && values.source && values.pr) {
    const result = mirror({
      repo,
      head: values.head,
      main: values.main,
      published: values.published,
      source: values.source,
      pr: Number(values.pr),
      run: values.run,
    });
    console.info('commit' in result ? `commit=${result.commit}` : `fallback=${result.fallback}`);
  } else {
    console.error(
      [
        'usage: bun scripts/public-checks.ts tree <commit>',
        '       bun scripts/public-checks.ts mirror --head <sha> --published <public main sha> --source <owner/repo> --pr <n> [--main <ref>] [--run <id>]',
      ].join('\n'),
    );
    process.exit(2);
  }
}
