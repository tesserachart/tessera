#!/usr/bin/env node
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Locator, type Page } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/reconnect-gap', uiDir, build = 'pr'] = process.argv.slice(2);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;

const NS_PER_MINUTE = 60_000_000_000;
const BUSY_AT_MS = Date.parse('2026-10-02T09:30:30-04:00');
const CASH_OPEN_NS = Date.parse('2026-10-02T09:30:00-04:00') * 1e6;
const LIVE_BEFORE_DROP_MS = 160_000;
const DOWN_MS = 150_000;
const SETTLE_AFTER_BACK_MS = 45_000;
const tile = { layoutId: 'default', tileId: 'chart-1' };

type Answer = { ok: unknown } | { refused: string };

interface Sim {
  origin: string;
  ticket: string;
  startedAt: number;
  child: ChildProcess;
  tool(tool: string, input: unknown): Promise<Answer>;
  stop(): void;
}

async function startSim(): Promise<Sim> {
  const data = mkdtempSync(join(tmpdir(), 'tessera-reconnect-gap-'));
  const child = spawn(
    bin,
    ['serve', '--port', '0', '--ui-dir', uiDir || join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
    {
      stdio: ['pipe', 'pipe', 'ignore'],
      env: { ...process.env, TESSERA_NO_RITHMIC: '1', TESSERA_TEST_MARKET: 'busy', TESSERA_TEST_TRADES: 'replay' },
    },
  );
  const startedAt = Date.now();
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
  async function tool(name: string, input: unknown): Promise<Answer> {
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
      client: { name: 'reconnect-gap', version: '0', platform: 'node' },
      protocolVersion: 1,
      token: ready.token,
    });
    const answer = await call('tools.invoke', { name, input });
    ws.close();
    if (answer.error) return { refused: answer.error.message };
    const result = answer.result as { ok?: boolean; output?: unknown; error?: { message: string } };
    if (result.ok === false) return { refused: result.error?.message ?? 'refused' };
    return { ok: result.output ?? result };
  }
  return {
    origin,
    ticket: ready.ticket,
    startedAt,
    child,
    tool,
    stop: () => {
      child.kill('SIGTERM');
      rmSync(data, { recursive: true, force: true });
    },
  };
}

const failures: string[] = [];
const expectThat = (ok: boolean, line: string) => {
  console.info(`${ok ? 'ok' : 'FAIL'}: ${line}`);
  if (!ok) failures.push(line);
};
const save = (file: string, value: unknown) =>
  writeFileSync(join(dir, `${build}-${file}.json`), `${JSON.stringify(value, null, 2)}\n`);
const clock = (ns: number) =>
  new Date(ns / 1e6).toLocaleTimeString('en-US', { timeZone: 'America/New_York', hourCycle: 'h23' });

interface FootprintBar {
  t: number;
  volume: number | string;
  delta: number | string;
}

async function waitUntil(sim: Sim, page: Page, elapsedMs: number) {
  const left = sim.startedAt + elapsedMs - Date.now();
  if (left > 0) await page.waitForTimeout(left);
}

async function shoot(page: Page, chart: Locator, sim: Sim, tf: string, scene: string) {
  await sim.tool('chart.set_timeframe', { ...tile, tf });
  await page.waitForTimeout(3_000);
  await sim.tool('chart.set_viewport', { ...tile, from: CASH_OPEN_NS - 5 * NS_PER_MINUTE, to: simNow(sim) + 2 * NS_PER_MINUTE });
  await page.waitForTimeout(3_000);
  await chart.screenshot({ path: join(dir, `${build}-${scene}-${tf}.png`) });
}

function footprintsIn(frame: unknown, found: FootprintBar[] = []): FootprintBar[] {
  if (Array.isArray(frame)) for (const item of frame) footprintsIn(item, found);
  else if (frame && typeof frame === 'object') {
    const o = frame as Record<string, unknown>;
    if ('t' in o && 'cells' in o && 'volume' in o && 'delta' in o) found.push(o as unknown as FootprintBar);
    else for (const value of Object.values(o)) footprintsIn(value, found);
  }
  return found;
}

function parsed(frame: string): unknown {
  try {
    return JSON.parse(frame);
  } catch {
    return null;
  }
}

const minuteOf = (t: number) => Math.floor(t > 1e15 ? t / NS_PER_MINUTE : t / 60_000);

const simNow = (sim: Sim) => (BUSY_AT_MS + (Date.now() - sim.startedAt)) * 1e6;

const sim = await startSim();
const browser = await chromium.launch();
try {
  const page = await (await browser.newContext({ viewport: { width: 1600, height: 1000 }, deviceScaleFactor: 2 })).newPage();
  const reachedChart = { after: false, deltas: new Map<number, number>() };
  await page.routeWebSocket(/\/ws$/, (ws) => {
    const server = ws.connectToServer();
    ws.onMessage((m) => server.send(m));
    server.onMessage((m) => {
      if (reachedChart.after)
        for (const b of footprintsIn(parsed(String(m)))) reachedChart.deltas.set(minuteOf(Number(b.t)), Number(b.delta));
      ws.send(m);
    });
  });
  await page.goto(`${sim.origin}/#ticket=${sim.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.getByRole('toolbar', { name: 'Chart' }).first().getByRole('button', { name: 'Maximise' }).click();
  await sim.tool('chart.set_symbol', { ...tile, instrument: 'NQ' });
  await sim.tool('chart.set_timeframe', { ...tile, tf: '1m' });
  const chart = page.getByRole('region', { name: 'NQ Z6 1m' });
  await chart.waitFor({ timeout: 60_000 });
  for (const kind of ['footprint', 'delta']) await sim.tool('chart.add_layer', { ...tile, kind });

  await waitUntil(sim, page, LIVE_BEFORE_DROP_MS);
  const droppedAt = simNow(sim);
  await shoot(page, chart, sim, '1m', 'before');
  process.kill(sim.child.pid!, 'SIGUSR1');
  console.info(`down at ${clock(droppedAt)} (SIGUSR1)`);
  await page.waitForTimeout(DOWN_MS);
  const backAt = simNow(sim);
  reachedChart.after = true;
  process.kill(sim.child.pid!, 'SIGUSR2');
  console.info(`back at ${clock(backAt)} (SIGUSR2)`);
  await page.waitForTimeout(SETTLE_AFTER_BACK_MS);
  reachedChart.after = false;
  const settledAt = simNow(sim);

  await shoot(page, page.getByRole('region', { name: 'NQ Z6 1m' }), sim, '1m', 'after');
  await shoot(page, page.getByRole('region', { name: 'NQ Z6 5m' }), sim, '5m', 'after');

  for (const [tf, minutes] of [
    ['1m', 1],
    ['5m', 5],
  ] as const) {
    const span = minutes * NS_PER_MINUTE;
    const readAt = simNow(sim);
    const touched: number[] = [];
    for (let t = Math.floor(droppedAt / span) * span; t <= backAt && t + span <= readAt; t += span) touched.push(t);
    const answer = await sim.tool('market.get_footprint', {
      instrument: 'NQZ6.CME',
      tf,
      from: CASH_OPEN_NS,
      to: readAt,
      limit: 100,
    });
    save(`footprint-${tf}`, answer);
    if (!('ok' in answer)) {
      expectThat(false, `market.get_footprint ${tf} answers: ${answer.refused}`);
      continue;
    }
    const { bars, gaps, filling } = answer.ok as { bars: FootprintBar[]; gaps: unknown[]; filling: boolean };
    expectThat(gaps.length === 0 && !filling, `${tf}: the footprint answer has no gaps and is settled`);
    const footprintDelta = new Map(bars.filter((b) => Number(b.volume) > 0).map((b) => [Number(b.t), Number(b.delta)]));
    for (const t of touched) expectThat(footprintDelta.has(t), `${tf}: the footprint bar at ${clock(t)} holds prints`);
    if (tf === '1m')
      for (const t of touched.filter((t) => t + span <= settledAt)) {
        const drawn = reachedChart.deltas.get(minuteOf(t));
        expectThat(
          drawn === footprintDelta.get(t),
          `1m: after the reconnect the chart got the footprint at ${clock(t)} (delta ${String(drawn)} against ${String(footprintDelta.get(t))})`,
        );
      }

    const cvd = await sim.tool('indicators.compute', {
      indicator: 'delta',
      inputs: {},
      instrument: 'NQ',
      tf,
      from: CASH_OPEN_NS,
      to: readAt,
      limit: 60,
    });
    save(`cvd-${tf}`, cvd);
    if (!('ok' in cvd)) {
      expectThat(false, `indicators.compute delta ${tf} answers: ${cvd.refused}`);
      continue;
    }
    const { time, plots } = cvd.ok as { time: number[]; plots: { key: string; values: (number | null)[] }[] };
    const barDelta = plots.find((p) => p.key === 'delta')?.values ?? [];
    for (const t of touched) {
      const v = barDelta[time.indexOf(t)];
      expectThat(
        v === footprintDelta.get(t),
        `${tf}: the CVD's bar delta at ${clock(t)} is the footprint's (${String(v)} against ${String(footprintDelta.get(t))})`,
      );
    }
  }
} finally {
  await browser.close();
  sim.stop();
}
save('report', { build, failures });
console.info(failures.length ? `${String(failures.length)} failures` : 'no failures');
console.info(`evidence in ${dir}`);
process.exit(failures.length ? 1 : 0);
