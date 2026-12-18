#!/usr/bin/env node
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/continuous-series', uiDir, scene = 'pr', binArg, listing = 'listed'] =
  process.argv.slice(2);
if ((scene !== 'pr' && scene !== 'main') || (listing !== 'listed' && listing !== 'unlisted')) {
  console.error('usage: continuous-series.ts [evidence dir] [ui dir] [pr|main] [runtime bin] [listed|unlisted]');
  process.exit(2);
}
const unlisted = listing === 'unlisted';
const shot = `${scene}-${listing}`;
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const ui = uiDir || join(repo, 'apps/desktop/dist');
const bin = binArg || resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const data = mkdtempSync(join(tmpdir(), 'tessera-continuous-'));

const NOW = '2026-09-24T14:42:00-04:00';
const RANGE = { instrument: 'NQ', from: '2026-09-08', to: '2026-09-11', scope: 'rth' } as const;
const EXPIRED = ['2026-09-08', '2026-09-09'];
const LISTED = ['2026-09-10', '2026-09-11'];
const DONE_WITHIN_MS = 120_000;

const failures: string[] = [];
const expectThat = (ok: boolean, line: string) => {
  console.info(`${ok ? 'ok' : 'FAIL'}: ${line}`);
  if (!ok) failures.push(line);
};
const save = (name: string, value: unknown) =>
  writeFileSync(join(dir, `${shot}-${name}.json`), JSON.stringify(value, null, 2));

interface Day {
  date: string;
  contract: string;
  continuous?: string | null;
  status: { kind: string; reason?: string };
}
interface Pull {
  id: string;
  state: string;
  progress: Record<string, number>;
  days: Day[];
}
interface CoverageDay {
  date: string;
  contract: string;
  continuous?: boolean;
  prints: string;
}

async function launch() {
  const child: ChildProcess = spawn(
    bin,
    ['serve', '--port', '0', '--ui-dir', ui, '--data-dir', data, '--launch-tickets'],
    {
      stdio: ['pipe', 'pipe', 'inherit'],
      env: { ...process.env, TESSERA_TEST_NOW: NOW, ...(unlisted ? { TESSERA_TEST_EXPIRED: 'unlisted' } : {}) },
    },
  );
  const ready = await new Promise<{ port: number; token: string; ticket: string }>((done, fail) => {
    child.once('exit', (code) => fail(new Error(`the sim runtime exited (${String(code)})`)));
    const seen: { port?: number; token?: string; ticket?: string } = {};
    createInterface({ input: child.stdout! }).on('line', (line) => {
      try {
        Object.assign(seen, JSON.parse(line) as object);
      } catch {
        return;
      }
      if (seen.port && seen.token && seen.ticket) done({ port: seen.port, token: seen.token, ticket: seen.ticket });
    });
  });
  const ws = new WebSocket(`ws://127.0.0.1:${String(ready.port)}/ws`);
  await new Promise((done, fail) => {
    ws.onopen = done;
    ws.onerror = fail;
  });
  const waiting = new Map<number, (m: { result?: unknown; error?: { message: string } }) => void>();
  ws.onmessage = (e) => {
    const m = JSON.parse(String(e.data)) as { id?: number; result?: unknown; error?: { message: string } };
    if (m.id !== undefined) waiting.get(m.id)?.(m);
  };
  let id = 0;
  const call = (method: string, params: unknown) =>
    new Promise<{ result?: unknown; error?: { message: string } }>((done) => {
      waiting.set(++id, done);
      ws.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
    });
  await call('session.hello', {
    client: { name: 'continuous-series', version: '0', platform: 'node' },
    protocolVersion: 1,
    token: ready.token,
  });
  const tool = async <T>(name: string, input: unknown): Promise<T> => {
    const answer = await call('tools.invoke', { name, input });
    if (answer.error) throw new Error(`${name}: ${answer.error.message}`);
    const result = answer.result as { ok: boolean; output: T; error: { message: string } | null };
    if (!result.ok) throw new Error(`${name}: ${result.error?.message ?? 'refused'}`);
    return result.output;
  };
  const stop = async () => {
    ws.close();
    const exited = new Promise((done) => child.once('exit', done));
    child.kill('SIGTERM');
    await exited;
  };
  return { ...ready, tool, stop };
}

const runtime = await launch();
const browser = await chromium.launch({ headless: true, args: ['--force-device-scale-factor=2'] });
const page = await (await browser.newContext({ viewport: { width: 1600, height: 1000 } })).newPage();
try {
  await page.goto(`http://127.0.0.1:${String(runtime.port)}/#ticket=${runtime.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 120_000 });
  const sources = await runtime.tool<{ connections: { id: string; kind: string }[] }>('connections.list', {});
  expectThat(
    sources.connections.filter((c) => c.kind === 'market_data').every((c) => c.id === 'mock'),
    'the only data connection is the mock market',
  );
  await runtime.tool('settings.set', { key: 'market.autoDownload', value: false }).catch(() => undefined);

  await page.getByRole('button', { name: /^Settings/ }).first().click();
  await page.getByRole('button', { name: 'Data', exact: true }).click();
  const form = page.getByRole('region', { name: 'Download a date range' });
  await form.getByRole('textbox', { name: 'Contract or root' }).fill(RANGE.instrument);
  await form.getByLabel('First day').fill(RANGE.from);
  await form.getByLabel('Last day').fill(RANGE.to);
  await form.getByRole('button', { name: 'RTH' }).click();
  await form.getByRole('button', { name: 'Pull', exact: true }).click();

  const id = `${RANGE.instrument}-${RANGE.from}-${RANGE.to}-${RANGE.scope}`;
  const since = Date.now();
  let pull: Pull | undefined;
  while (Date.now() - since < DONE_WITHIN_MS) {
    const listed = await runtime.tool<{ pulls: Pull[] }>('market.list_pulls', { id, days: 'all' });
    pull = listed.pulls[0];
    if (pull && pull.state !== 'running') break;
    await page.waitForTimeout(500);
  }
  save('list_pulls', pull);
  expectThat(pull?.state === 'done', `the pull ends done (${String(pull?.state)})`);
  const day = (d: string) => pull?.days.find((x) => x.date === d);
  for (const d of EXPIRED) {
    const got = day(d);
    console.info(`${d}: ${JSON.stringify(got)}`);
    if (unlisted) {
      expectThat(got?.contract === 'NQ.CME', `${d} names no later contract: its front NQU6 is no longer listed`);
    } else {
      expectThat(got?.contract === 'NQU6.CME', `${d} is the expired NQU6 by the roll`);
    }
    expectThat(got?.continuous === 'NQ.CME', `${d} came from the continuous series NQ.CME`);
    expectThat(got?.status.kind === 'saved', `${d} is saved`);
  }
  for (const d of LISTED) {
    const got = day(d);
    console.info(`${d}: ${JSON.stringify(got)}`);
    expectThat(got?.contract === 'NQZ6.CME' && !got.continuous, `${d} stays on the listed NQZ6`);
    expectThat(got?.status.kind === 'saved', `${d} is saved`);
  }

  const coverage = await runtime.tool<{ barsMissing: string[]; card: { body: { days: CoverageDay[] } } }>(
    'market.data_coverage',
    RANGE,
  );
  save('data_coverage', coverage);
  expectThat(
    coverage.barsMissing.length === 0,
    `coverage has no bars missing (barsMissing: ${JSON.stringify(coverage.barsMissing)})`,
  );
  for (const c of coverage.card.body.days) {
    const fromContinuous = EXPIRED.includes(c.date);
    expectThat(
      c.prints === 'saved' && Boolean(c.continuous) === fromContinuous,
      `coverage ${c.date}: prints ${c.prints}, contract ${c.contract}${c.continuous ? ', continuous' : ''}`,
    );
  }
  save('saved_trades', await runtime.tool('market.saved_trades', {}));

  const row = page.locator(`[data-setting="data.pull.${id}"]`);
  await row.waitFor({ timeout: 10_000 });
  await page.waitForTimeout(6_000);
  const said = (await row.textContent()) ?? '';
  console.info(`row: ${said}`);
  save('row', { text: said });
  if (scene === 'pr') expectThat(said.includes('2 from the continuous series'), 'the pull row says 2 from the continuous series');
  await row.scrollIntoViewIfNeeded();
  await page.screenshot({ path: join(dir, `${shot}-pull-row.png`), clip: await clipAround(row) });
  await page.screenshot({ path: join(dir, `${shot}-settings-data.png`) });
} finally {
  await browser.close();
  await runtime.stop();
  rmSync(data, { recursive: true, force: true });
}

async function clipAround(row: ReturnType<typeof page.locator>) {
  const box = await row.boundingBox();
  if (!box) return undefined;
  const pad = 24;
  return { x: Math.max(0, box.x - pad), y: Math.max(0, box.y - pad), width: box.width + 2 * pad, height: box.height + 2 * pad };
}

if (scene === 'main') {
  console.info(`main recorded in ${dir}`);
} else if (failures.length) {
  console.error(`${String(failures.length)} failed`);
  process.exit(1);
} else {
  console.info(`all ok; evidence in ${dir}`);
}
