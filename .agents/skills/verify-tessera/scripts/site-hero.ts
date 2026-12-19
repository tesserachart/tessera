#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';
import { RuntimeRpc } from '../../../../e2e/agent/support/runtime.ts';

interface Zoom {
  name: string;
  bars: number;
  price: { priceMin: number; priceMax: number } | { autoScale: true };
}

function zoomOf(spec: string): Zoom {
  const [bars, min, max] = spec.split(/[:-]/).map(Number);
  if (!bars || bars < 1 || (min !== undefined && !(max! > min))) {
    throw new Error(`no footprint zoom "${spec}": write bars, or bars:priceMin-priceMax`);
  }
  return {
    name: spec.replace(':', '-'),
    bars,
    price: min === undefined ? { autoScale: true } : { priceMin: min, priceMax: max! },
  };
}

const [out = '.e2e/artifacts/verify/site-hero', uiDir, ...zooms] = process.argv.slice(2);
const footprintZooms = (zooms.length > 0 ? zooms : ['3']).map(zoomOf);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });

const WINDOW = { width: 1440, height: 900 };
const DOM_TITLE_ROOM_PX = 24;
const SETTLE_MS = 4_000;
const DRAFT_SETTLE_MS = 600;
const RESTING_POINTER = { x: 36, y: 600 };
const DRAFT_BELOW_LAST = 8;
const STOP_TICKS = '40';
const TARGET_TICKS = '80';

interface Clip {
  fromChartEdge: number;
  y: number;
  width: number;
  height: number;
}

const PHONE_CLIPS = {
  chart: { fromChartEdge: 520, y: 160, width: 520, height: 650 },
  footprint: { fromChartEdge: 507, y: 130, width: 507, height: 634 },
  position: { fromChartEdge: 380, y: 96, width: 380, height: 475 },
} satisfies Record<string, Clip>;
const DRAFT_PHONE_CLIP = { x: WINDOW.width - 343, y: 372, width: 343, height: 429 };

const data = mkdtempSync(join(tmpdir(), 'tessera-site-hero-'));
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const runtime = spawn(
  bin,
  ['serve', '--port', '0', '--ui-dir', uiDir || join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
  { stdio: ['pipe', 'pipe', 'inherit'], env: { ...process.env, TESSERA_NO_RITHMIC: '1' } },
);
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
const rpc = await RuntimeRpc.open({ origin, token: ready.token, ticket: ready.ticket });

async function paperAccount(): Promise<string> {
  const { dataSource } = await rpc.tool<{ dataSource: string }>('connections.list', {});
  const { accounts } = await rpc.tool<{ accounts: { account: { id: string; environment: string } }[] }>(
    'portfolio.get_accounts',
    {},
  );
  const paper = accounts.find((a) => a.account.environment === 'paper')?.account.id;
  if (dataSource !== 'mock' || !paper || accounts.some((a) => a.account.environment !== 'paper')) {
    throw new Error('refused: not the sim runtime');
  }
  return paper;
}

async function draftBuyLimit(account: string): Promise<void> {
  const quote = await rpc.tool<{ last: number | null }>('market.get_quote', { instrument: 'NQ' });
  if (quote.last === null) throw new Error('NQ has no last price');
  const { token } = await rpc.tool<{ token: string }>('mcp.add_client', { kind: 'other' });
  const res = await fetch(`${origin}/mcp`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'tools/call',
      params: {
        name: 'orders_submit',
        arguments: {
          accountId: account,
          instrument: 'NQ',
          side: 'buy',
          qty: 1,
          orderType: 'limit',
          limitPrice: quote.last - DRAFT_BELOW_LAST,
        },
      },
    }),
  });
  if (!res.ok) throw new Error(`the draft was refused (${String(res.status)})`);
}

const browser = await chromium.launch({ headless: true });
const page = await browser.newPage({ viewport: WINDOW, deviceScaleFactor: 2 });
await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
const chart = page.getByRole('region', { name: /^NQ \S+ 1m$/ }).first();

async function chartEdge(): Promise<number> {
  const box = await chart.boundingBox();
  if (!box) throw new Error('no NQ 1m chart on the desk');
  return box.x + box.width;
}

async function widenDom(): Promise<void> {
  const edge = await chartEdge();
  const sash = await page.locator('.dv-sash').evaluateAll(
    (els, x) =>
      els
        .map((e) => e.getBoundingClientRect())
        .filter((r) => r.height > r.width && Math.abs(r.x + r.width / 2 - x) < 8)
        .map((r) => ({ x: r.x + r.width / 2, y: r.y + r.height / 2 }))[0] ?? null,
    edge,
  );
  if (!sash) throw new Error('no sash between the chart and the DOM');
  await page.mouse.move(sash.x, sash.y);
  await page.mouse.down();
  await page.mouse.move(sash.x - DOM_TITLE_ROOM_PX / 2, sash.y, { steps: 4 });
  await page.mouse.move(sash.x - DOM_TITLE_ROOM_PX, sash.y, { steps: 4 });
  await page.mouse.up();
}

async function shot(
  name: string,
  phone: { x: number; y: number; width: number; height: number } | null,
  settleMs = SETTLE_MS,
) {
  await page.mouse.move(RESTING_POINTER.x, RESTING_POINTER.y);
  await page.waitForTimeout(settleMs);
  await page.screenshot({ path: join(dir, `${name}.png`) });
  if (phone) await page.screenshot({ path: join(dir, `${name}-phone.png`), clip: phone });
  console.info(`shot ${name}`);
}

async function chartClip(c: Clip) {
  const edge = await chartEdge();
  return { x: edge - c.fromChartEdge, y: c.y, width: c.width, height: c.height };
}

try {
  const account = await paperAccount();
  await page.goto(`${origin}/#ticket=${ready.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  const layouts = async () =>
    (await rpc.tool<{ layouts: { id: string; charts: { tileId: string }[] }[] }>('layout.list', {})).layouts;
  const before = new Set((await layouts()).map((l) => l.id));
  await rpc.tool('workspace.apply_preset', { preset: 'scalp' });
  await page.getByRole('button', { name: /^Don.t save$/ }).click({ timeout: 10_000 });
  await chart.waitFor({ timeout: 30_000 });
  await page.getByText(/^Auto low/).waitFor({ timeout: 120_000 });
  const scalp = (await layouts()).find((l) => !before.has(l.id));
  const tileId = scalp?.charts[0]?.tileId;
  if (!scalp || !tileId) throw new Error('the Scalp preset made no workspace with a chart');
  const layoutId = scalp.id;
  await widenDom();
  await shot('chart', await chartClip(PHONE_CLIPS.chart));

  const zoom = async (z: Zoom) => {
    const { columns, bars } = await rpc.tool<{ columns: string[]; bars: number[][] }>('market.get_candles', {
      instrument: 'NQ',
      tf: '1m',
      limit: z.bars,
    });
    const t = columns.findIndex((c) => /^t(ime|s)?$/.test(c));
    if (t < 0 || bars.length < z.bars) throw new Error(`NQ has no ${String(z.bars)} one-minute bars`);
    await rpc.tool('chart.set_viewport', { layoutId, tileId, from: bars[0]![t], to: bars.at(-1)![t], ...z.price });
  };
  for (const z of footprintZooms) {
    await zoom(z);
    await shot(footprintZooms.length > 1 ? `footprint-${z.name}` : 'footprint', await chartClip(PHONE_CLIPS.footprint));
  }
  await zoom(footprintZooms[0]!);

  await rpc.tool('workspace.save', { layoutId });
  await page.reload();
  await page.getByText(/^Auto low/).waitFor({ timeout: 120_000 });
  const ticket = page.getByRole('region', { name: /^Ticket: / });
  await ticket.getByRole('switch', { name: 'Bracket' }).click();
  await ticket.getByRole('textbox', { name: 'Stop distance' }).fill(STOP_TICKS);
  await ticket.getByRole('textbox', { name: 'Stop distance' }).press('Tab');
  await ticket.getByRole('textbox', { name: 'Target distance' }).fill(TARGET_TICKS);
  await ticket.getByRole('textbox', { name: 'Target distance' }).press('Tab');
  await page.getByRole('tab', { name: /^Analyst/ }).click();
  await draftBuyLimit(account);
  const reject = page.getByRole('button', { name: 'Reject', exact: true });
  await reject.waitFor({ timeout: 30_000 });
  await shot('draft', DRAFT_PHONE_CLIP, DRAFT_SETTLE_MS);
  await reject.click();

  await page.getByRole('tab', { name: /^Trade/ }).click();
  await ticket.getByRole('button', { name: 'Buy market', exact: true }).click();
  await ticket.getByText(/^\+1 @/).waitFor({ timeout: 30_000 });
  await shot('position', await chartClip(PHONE_CLIPS.position));
  console.info(`ok: frames in ${dir}`);
} catch (err) {
  await page.screenshot({ path: join(dir, 'failed.png') });
  throw err;
} finally {
  await browser.close();
  rpc.close();
  runtime.kill('SIGTERM');
  rmSync(data, { recursive: true, force: true });
}
