#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Browser, type Page } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/held-ranges', uiDir] = process.argv.slice(2);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const ui = uiDir || join(repo, 'apps/desktop/dist');
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const data = mkdtempSync(join(tmpdir(), 'tessera-held-ranges-'));

const LOGIN = { system: 'Tessera Test', gateway: 'Chicago Area', user: 'trader', password: 'demo' };
const TILE = { layoutId: 'default', tileId: 'chart-1' };
const QUIET_MS = 6_000;
const STEP_WITHIN_MS = 180_000;

type Kind = 'ticks' | 'minutes' | 'bars';
interface Request {
  step: string;
  kind: Kind;
  instrument: string;
  tf: string | null;
  from: number;
  to: number;
}

const KINDS: [RegExp, Kind][] = [
  [/fake gateway served a tick replay/, 'ticks'],
  [/fake gateway served volume-profile minutes/, 'minutes'],
  [/fake gateway served bars/, 'bars'],
];
const field = (line: string, name: string) => new RegExp(`\\b${name}=(\\S+)`).exec(line)?.[1] ?? null;
const instant = (line: string, name: string) => {
  const ns = new RegExp(`\\b${name}=Some\\(Timestamp\\((-?\\d+)\\)\\)`).exec(line)?.[1];
  return ns === undefined ? null : Number(BigInt(ns) / 1_000_000n);
};

const requests: Request[] = [];
let step = 'connect';
let lastHeard = Date.now();

const runtime = spawn(bin, ['serve', '--port', '0', '--ui-dir', ui, '--data-dir', data, '--launch-tickets'], {
  stdio: ['pipe', 'pipe', 'pipe'],
  env: {
    ...process.env,
    TESSERA_TEST_MARKET: 'rithmic',
    TESSERA_TEST_HISTORY_MS: process.env.HISTORY_MS ?? '400',
    RUST_LOG: 'info,tessera_testkit=debug',
  },
});
createInterface({ input: runtime.stderr }).on('line', (line) => {
  const kind = KINDS.find(([served]) => served.test(line))?.[1];
  const instrument = field(line, 'instrument');
  const from = instant(line, 'from');
  const to = instant(line, 'to');
  if (!kind || !instrument?.startsWith('NQ') || from === null || to === null) return;
  requests.push({ step, kind, instrument, tf: field(line, 'tf'), from, to });
  lastHeard = Date.now();
});
const ready = await new Promise<{ port: number; token: string; ticket: string }>((done, fail) => {
  runtime.once('exit', (code) => fail(new Error(`the sim runtime exited (${String(code)})`)));
  const seen: { port?: number; token?: string; ticket?: string } = {};
  createInterface({ input: runtime.stdout }).on('line', (line) => {
    try {
      Object.assign(seen, JSON.parse(line) as object);
    } catch {
      return;
    }
    if (seen.port && seen.token && seen.ticket) done({ port: seen.port, token: seen.token, ticket: seen.ticket });
  });
});
const origin = `http://127.0.0.1:${String(ready.port)}`;

async function tool<T>(name: string, input: unknown): Promise<T> {
  const ws = new WebSocket(`${origin.replace(/^http/, 'ws')}/ws`);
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
    client: { name: 'held-ranges', version: '0', platform: 'node' },
    protocolVersion: 1,
    token: ready.token,
  });
  const answer = await call('tools.invoke', { name, input });
  ws.close();
  if (answer.error) throw new Error(`${name}: ${answer.error.message}`);
  const result = answer.result as { ok: boolean; output: T; error: { message: string } | null };
  if (!result.ok) throw new Error(`${name}: ${result.error?.message ?? 'refused'}`);
  return result.output;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function quiet(page: Page, name: string) {
  const began = Date.now();
  await sleep(QUIET_MS);
  while (Date.now() - lastHeard < QUIET_MS && Date.now() - began < STEP_WITHIN_MS) await sleep(500);
  await page.screenshot({ path: join(dir, `${name.replace(/\W+/g, '-')}.png`) });
}

async function openDesk(browser: Browser) {
  const page = await browser.newPage({ viewport: { width: 1600, height: 1000 } });
  await page.goto(`${origin}/#ticket=${ready.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.waitForFunction(() => document.querySelectorAll('.t-splash').length === 0, null, { timeout: 60_000 });
  return page;
}

async function openedChart() {
  const began = Date.now();
  while (Date.now() - began < 60_000) {
    const { tiles } = await tool<{ tiles: { tileId: string; kind: string; title: string }[] }>('workspace.list_tiles', {
      layoutId: TILE.layoutId,
    });
    const opened = tiles.find((t) => t.kind === 'chart' && t.title.startsWith('NQ '));
    if (opened) return opened.tileId;
    await sleep(250);
  }
  throw new Error('the reopened chart never showed');
}

const overlaps =(a: Request, b: Request) => a.kind === b.kind && a.from < b.to && b.from < a.to;

const failures: string[] = [];
const browser = await chromium.launch();
const steps: string[] = [];
try {
  await tool('settings.set', { key: 'market.recordWatchlists', value: false });
  await tool('connections.add_rithmic', LOGIN);
  const page = await openDesk(browser);

  step = 'open 5m';
  steps.push(step);
  await tool('chart.set_symbol', { ...TILE, instrument: 'NQ' });
  await tool('chart.set_timeframe', { ...TILE, tf: '5m' });
  await tool('chart.apply_template', { ...TILE, template: 'order-flow' });
  await page.getByRole('region', { name: /^NQ \S+ 5m$/ }).first().waitFor({ timeout: 60_000 });
  await quiet(page, step);

  step = 'close';
  steps.push(step);
  await tool('workspace.close_tile', { ...TILE });
  await page.getByRole('region', { name: /^NQ \S+ 5m$/ }).first().waitFor({ state: 'detached', timeout: 60_000 });
  await sleep(QUIET_MS);

  step = 'reopen 5m';
  steps.push(step);
  await tool('workspace.open_tile', { layoutId: TILE.layoutId, kind: 'chart', instrument: 'NQ' });
  const chart = { layoutId: TILE.layoutId, tileId: await openedChart() };
  await tool('chart.set_timeframe', { ...chart, tf: '5m' });
  await tool('chart.apply_template', { ...chart, template: 'order-flow' });
  await page.getByRole('region', { name: /^NQ \S+ 5m$/ }).first().waitFor({ timeout: 60_000 });
  await quiet(page, step);

  for (const tf of ['15m', '1m', '5m']) {
    step = `switch to ${tf}`;
    steps.push(step);
    await tool('chart.set_timeframe', { ...chart, tf });
    await page.getByRole('region', { name: new RegExp(`^NQ \\S+ ${tf}$`) }).first().waitFor({ timeout: 60_000 });
    await quiet(page, step);
  }
  await page.close();
} catch (e) {
  failures.push(String(e));
  for (const open of browser.contexts().flatMap((c) => c.pages())) {
    await open.screenshot({ path: join(dir, 'failed.png') });
    const tiles = await tool('workspace.list_tiles', { layoutId: TILE.layoutId });
    writeFileSync(join(dir, 'failed-tiles.json'), JSON.stringify(tiles, null, 2));
  }
} finally {
  await browser.close();
  const exited = new Promise((done) => runtime.once('exit', done));
  runtime.kill('SIGTERM');
  await exited;
  rmSync(data, { recursive: true, force: true });
}

const iso = (ms: number) => new Date(ms).toISOString().replace('.000Z', 'Z');
const lines = ['History requests to the fake Rithmic gateway, NQ order-flow chart:', ''];
lines.push(`${'step'.padEnd(14)} ${'ticks'.padStart(5)} ${'minutes'.padStart(7)} ${'bars'.padStart(4)}`);
for (const s of steps) {
  const count = (kind: Kind) => requests.filter((r) => r.step === s && r.kind === kind).length;
  lines.push(
    `${s.padEnd(14)} ${String(count('ticks')).padStart(5)} ${String(count('minutes')).padStart(7)} ${String(count('bars')).padStart(4)}`,
  );
}
lines.push('', 'Every request:', '');
for (const r of requests) {
  lines.push(`${r.step.padEnd(14)} ${r.kind.padEnd(8)} ${(r.tf ?? '').padEnd(4)} ${iso(r.from)} .. ${iso(r.to)}`);
}
for (const [i, r] of requests.entries()) {
  if (r.kind === 'bars') continue;
  const again = requests.slice(0, i).find((earlier) => earlier.step !== r.step && overlaps(earlier, r));
  if (again) {
    failures.push(
      `${r.step} asked ${r.kind} ${iso(r.from)}..${iso(r.to)} already asked in ${again.step} (${iso(again.from)}..${iso(again.to)})`,
    );
  }
}
lines.push('', ...(failures.length === 0 ? ['ok: no tick or minutes range was asked twice'] : failures.map((f) => `FAIL: ${f}`)));
const report = lines.join('\n');
writeFileSync(join(dir, 'requests.txt'), `${report}\n`);
writeFileSync(join(dir, 'requests.json'), JSON.stringify(requests, null, 2));
console.info(report);
process.exit(failures.length === 0 ? 0 : 1);
