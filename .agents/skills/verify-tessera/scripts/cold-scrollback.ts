#!/usr/bin/env node
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Page, type WebSocketRoute } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/cold-scrollback', uiDir, scene = 'pr'] = process.argv.slice(2);
if (scene !== 'pr' && scene !== 'main') {
  console.error('usage: cold-scrollback.ts [evidence dir] [ui dir] [pr|main]');
  process.exit(2);
}
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const ui = uiDir || join(repo, 'apps/desktop/dist');
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME, release: true }).path;

const LIVE_FEED = { requestMs: 1_200, printsPerSecond: 9_000 };
const LOGIN = { system: 'Tessera Test', gateway: 'Chicago Area', user: 'trader', password: 'demo' };
const TILE = { layoutId: 'default', tileId: 'chart-1' };
const LAYERS = ['vwap', 'volume_profile', 'delta', 'footprint'];
const SNAPSHOT_BARS = 1_500;
const STILL_AT_MS = 3_000;
const LAND_WITHIN_MS = 90_000;
const FORMING_MINUTES = 2;

const failures: string[] = [];
const expectThat = (ok: boolean, line: string) => {
  console.info(`${ok ? 'ok' : 'FAIL'}: ${line}`);
  if (!ok) failures.push(line);
};

const data = mkdtempSync(join(tmpdir(), 'tessera-cold-scrollback-'));
const log = join(dir, `${scene}-runtime.log`);
const child: ChildProcess = spawn(
  bin,
  ['serve', '--port', '0', '--ui-dir', ui, '--data-dir', data, '--launch-tickets'],
  {
    stdio: ['pipe', 'pipe', openSync(log, 'w')],
    env: {
      ...process.env,
      RUST_LOG: 'info,tessera_testkit=debug',
      NO_COLOR: '1',
      TESSERA_TEST_MARKET: 'rithmic',
      TESSERA_TEST_HISTORY_MS: String(LIVE_FEED.requestMs),
      TESSERA_TEST_PRINTS_PER_SECOND: String(LIVE_FEED.printsPerSecond),
    },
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
  try {
    await call('session.hello', {
      client: { name: 'cold-scrollback', version: '0', platform: 'node' },
      protocolVersion: 1,
      token: ready.token,
    });
    const answer = await call('tools.invoke', { name, input });
    if (answer.error) throw new Error(`${name}: ${answer.error.message}`);
    const result = answer.result as { ok: boolean; output: T; error: { message: string } | null };
    if (!result.ok) throw new Error(`${name}: ${result.error?.message ?? 'refused'}`);
    return result.output;
  } finally {
    ws.close();
  }
}

interface Ask {
  at: number;
  answeredAt?: number;
  answered?: number;
  instrument?: string;
  tf?: string;
  to?: number;
  limit?: number;
  cachedOnly?: boolean;
  scrollback?: boolean;
}

interface View {
  from: number;
  to: number;
  bars: number | null;
}

const asks: Ask[] = [];
const asked = new Map<number, Ask>();
let opened = 0;
const recording = (ws: WebSocketRoute) => {
  const server = ws.connectToServer();
  ws.onMessage((m) => {
    const sent = JSON.parse(String(m)) as {
      id?: number;
      method?: string;
      params?: { name?: string; input?: Omit<Ask, 'at'> };
    };
    if (sent.method === 'tools.invoke' && sent.params?.name === 'market.get_candles' && sent.params.input) {
      const ask = { at: Date.now() - opened, ...sent.params.input };
      asks.push(ask);
      if (sent.id !== undefined) asked.set(sent.id, ask);
    }
    server.send(m);
  });
  server.onMessage((m) => {
    const answer = JSON.parse(String(m)) as { id?: number; result?: { output?: { bars?: unknown[] } | null } };
    const ask = answer.id === undefined ? undefined : asked.get(answer.id);
    if (ask) {
      ask.answeredAt = Date.now() - opened;
      ask.answered = answer.result?.output?.bars?.length ?? 0;
    }
    ws.send(m);
  });
};

const chartAsks = () => asks.filter((a) => a.instrument?.startsWith('NQ') && a.tf === '5m' && !a.cachedOnly);
const held = () =>
  chartAsks()
    .filter((a) => !a.scrollback || chartAsks().every((b) => b.scrollback || b.to !== a.to || b.at < a.at))
    .reduce((n, a) => n + (a.answered ?? 0), 0);

async function view(other: View | null = null): Promise<View | null> {
  for (let i = 0; i < 50; i++) {
    const state = await tool<{ chart: { viewport: View | null } }>('chart.get_state', TILE);
    const v = state.chart.viewport;
    if (v && v.from !== other?.from) return { from: v.from, to: v.to, bars: v.bars };
    await new Promise((done) => setTimeout(done, 200));
  }
  return null;
}

async function until(ok: () => boolean, ms: number) {
  const end = Date.now() + ms;
  while (!ok() && Date.now() < end) await new Promise((done) => setTimeout(done, 100));
}

async function panBack(page: Page, drags: number) {
  const box = await page.locator('.chart-tile .chart-canvas').first().boundingBox();
  if (!box) throw new Error('no chart on screen');
  const y = box.y + box.height * 0.45;
  for (let i = 0; i < drags; i++) {
    await page.mouse.move(box.x + box.width * 0.3, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.6, y, { steps: 6 });
    await page.mouse.up();
    await page.waitForTimeout(150);
  }
  await page.mouse.move(box.x + box.width + 200, box.y + box.height + 40);
}

interface Served {
  instrument: string;
  tf: string;
  from: number;
  to: number;
  bars: number;
}

function served(): Served[] {
  const line = /fake gateway served bars instrument=(\S+) tf=(\S+) from=(?:Some\(Timestamp\((\d+)\)\)|None) to=(?:Some\(Timestamp\((\d+)\)\)|None) bars=(\d+)/;
  return readFileSync(log, 'utf8')
    .split('\n')
    .map((l) => line.exec(l))
    .filter((m): m is RegExpExecArray => m !== null)
    .map((m) => ({
      instrument: m[1]!,
      tf: m[2]!,
      from: m[3] ? Number(m[3]) : -Infinity,
      to: m[4] ? Number(m[4]) : Infinity,
      bars: Number(m[5]),
    }));
}

function twice(reads: Served[]): [Served, Served][] {
  const settled = reads.filter((r) => r.tf === '1m' && Number.isFinite(r.from) && r.bars > FORMING_MINUTES);
  const pairs: [Served, Served][] = [];
  for (const [i, a] of settled.entries())
    for (const b of settled.slice(i + 1))
      if (a.instrument === b.instrument && a.from < b.to && b.from < a.to) pairs.push([a, b]);
  return pairs;
}

const browser = await chromium.launch();
try {
  await tool('connections.add_rithmic', LOGIN);
  await tool('chart.set_symbol', { ...TILE, instrument: 'NQ' });
  await tool('chart.set_timeframe', { ...TILE, tf: '5m' });
  for (const kind of LAYERS) await tool('chart.add_layer', { ...TILE, kind });
  await tool('workspace.save', { layoutId: TILE.layoutId });

  const page = await (await browser.newContext({ viewport: { width: 1600, height: 1000 } })).newPage();
  await page.routeWebSocket(/\/ws/, recording);
  opened = Date.now();
  await page.goto(`${origin}/#ticket=${ready.ticket}`);
  const still = page
    .waitForFunction(() => document.querySelectorAll('.t-splash').length === 0, null, { timeout: 60_000 })
    .then(() => page.waitForTimeout(STILL_AT_MS))
    .then(() => page.screenshot({ path: join(dir, `${scene}-at-3s.png`) }));
  await until(() => (chartAsks()[0]?.answered ?? 0) > 0, 60_000);
  await page.waitForFunction(() => !document.querySelector('.chart-tile .chart-status.is-loading'), null, { timeout: 60_000 });
  const drawnAt = Date.now() - opened;
  const first = held();
  await still;
  const early = held() < SNAPSHOT_BARS;
  const before = await view();
  const dragAt = Date.now();
  await panBack(page, 3);
  const moved = await view(before);
  const movedAt = dragAt - opened;
  await page.screenshot({ path: join(dir, `${scene}-moved-left.png`) });
  await until(() => held() >= SNAPSHOT_BARS, LAND_WITHIN_MS);
  const landedAt = Math.max(...chartAsks().map((a) => a.answeredAt ?? 0));
  await page.waitForTimeout(1_500);
  const landed = await view();
  await page.screenshot({ path: join(dir, `${scene}-landed.png`) });

  const nq = chartAsks();
  const behind = nq.find((a) => a.scrollback);
  const lifted = behind && nq.find((a) => !a.scrollback && a.to === behind.to && a.limit === behind.limit && a.at >= behind.at);
  const blankMs = moved !== null && landed !== null && landed.from < moved.from ? landedAt - movedAt : 0;
  const gateway = served();
  const doubled = twice(gateway);
  const report = { drawnAt, first, early, movedAt, landedAt, blankMs, held: held(), moved, landed, asks: nq, gateway, doubled };
  writeFileSync(join(dir, `${scene}.json`), JSON.stringify(report, null, 2));
  console.info(
    `${scene}: bars drawn at ${(drawnAt / 1000).toFixed(1)} s holding ${String(first)}; moved left at ${(movedAt / 1000).toFixed(1)} s; ` +
      `${String(held())} bars held at ${(landedAt / 1000).toFixed(1)} s; an empty edge on screen for ${(blankMs / 1000).toFixed(1)} s; ` +
      `NQ 5m asks ${JSON.stringify(nq.map(({ at, answeredAt, to, limit, scrollback }) => ({ at, answeredAt, to, limit, scrollback })))}`,
  );
  if (scene === 'pr') {
    expectThat(first < SNAPSHOT_BARS, `the first read asks for the bars on screen, not the whole snapshot (${String(nq[0]?.limit)} bars)`);
    expectThat(behind !== undefined, 'the rest of the snapshot is read behind them as scrollback');
    expectThat(early, 'the chart was moved left while the older bars were still on their way');
    expectThat(lifted !== undefined, 'moving left asks the bars behind again in front, with the same span');
    expectThat(
      moved !== null && landed !== null && moved.to === landed.to && landed.from <= moved.from,
      `the view does not jump when the older bars land: its right edge stays and its left fills in (${JSON.stringify(moved)} then ${JSON.stringify(landed)})`,
    );
    expectThat(held() >= SNAPSHOT_BARS, `the chart holds the whole snapshot (${String(held())} bars)`);
    expectThat(doubled.length === 0, `the connection never served the same settled minutes twice (${JSON.stringify(doubled)})`);
  }
} finally {
  await browser.close();
  const exited = new Promise((done) => child.once('exit', done));
  child.kill('SIGTERM');
  await exited;
  rmSync(data, { recursive: true, force: true });
}

console.info(`evidence: ${dir}`);
if (failures.length > 0) {
  console.error(`${String(failures.length)} failed`);
  process.exit(1);
}
