#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Browser, type Locator, type Page, type WebSocketRoute } from 'playwright';
import { RuntimeRpc } from '../../../../e2e/agent/support/runtime.ts';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/journal-tile', uiDir, label = 'pr', stepsArg] = process.argv.slice(2);
const STEPS = ['widths', 'positions', 'ticket', 'no-journal', 'trades', 'light'] as const;
const steps = new Set(stepsArg ? stepsArg.split(',') : STEPS);
const unknown = [...steps].filter((s) => !(STEPS as readonly string[]).includes(s));
if (unknown.length) throw new Error(`no step ${unknown.join(', ')}: use ${STEPS.join(', ')}`);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });

const WIDTHS = [377, 241] as const;

const data = mkdtempSync(join(tmpdir(), 'tessera-journal-tile-'));
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const runtime = spawn(
  bin,
  ['serve', '--port', '0', '--ui-dir', uiDir ?? join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
  { stdio: ['pipe', 'pipe', 'ignore'], env: { ...process.env, TESSERA_NO_RITHMIC: '1' } },
);
const tickets: string[] = [];
const waiting: ((t: string) => void)[] = [];
const nextTicket = () => {
  const t = tickets.shift();
  return t ? Promise.resolve(t) : new Promise<string>((done) => waiting.push(done));
};
const ready = await new Promise<{ port: number; token: string }>((done, fail) => {
  runtime.once('exit', (code) => fail(new Error(`the sim runtime exited (${String(code)})`)));
  createInterface({ input: runtime.stdout }).on('line', (line) => {
    let msg: { event?: string; port?: number; ticket?: string; token?: string };
    try {
      msg = JSON.parse(line) as typeof msg;
    } catch {
      return;
    }
    if (msg.event === 'ready' && msg.port && msg.token) done({ port: msg.port, token: msg.token });
    if (msg.ticket) {
      const next = waiting.shift();
      if (next) next(msg.ticket);
      else tickets.push(msg.ticket);
    }
  });
});
const origin = `http://127.0.0.1:${String(ready.port)}`;
const rpc = await RuntimeRpc.open({ origin, token: ready.token, ticket: null });

const { dataSource } = await rpc.tool<{ dataSource: string }>('connections.list', {});
const { accounts } = await rpc.tool<{ accounts: { account: { environment: string } }[] }>('portfolio.get_accounts', {});
if (dataSource !== 'mock' || accounts.some((a) => a.account.environment !== 'paper')) {
  throw new Error('refused: not the sim runtime');
}

interface Gate {
  holdJournal: boolean;
  noJournal: boolean;
  muted: Set<string>;
  held: string[];
  socket: WebSocketRoute | null;
}

function parse<T>(m: string | Buffer): T | null {
  try {
    return JSON.parse(String(m)) as T;
  } catch {
    return null;
  }
}

let current: Page | null = null;

async function open(browser: Browser, gate: Gate): Promise<Page> {
  const context = await browser.newContext({ viewport: { width: 1600, height: 1000 }, deviceScaleFactor: 2 });
  const page = await context.newPage();
  current = page;
  await page.routeWebSocket(/\/ws/, (ws) => {
    const server = ws.connectToServer();
    gate.socket = ws;
    const asked = new Map<number, string>();
    ws.onMessage((m) => {
      const sent = parse<{ id?: number; method?: string; params?: { name?: string } }>(m);
      if (sent?.id !== undefined && sent.method)
        asked.set(sent.id, sent.method === 'tools.invoke' ? (sent.params?.name ?? '') : sent.method);
      server.send(m);
    });
    server.onMessage((m) => {
      const msg = parse<{ id?: number; method?: string; params?: { topic?: string }; result?: unknown }>(m);
      if (!msg) {
        ws.send(m);
        return;
      }
      if (msg.method === 'event' && msg.params?.topic && gate.muted.has(msg.params.topic)) return;
      const what = msg.id === undefined ? undefined : asked.get(msg.id);
      if (what === 'journal.list_trades' && gate.holdJournal) {
        gate.held.push(String(m));
        return;
      }
      if (what === 'tools.list' && gate.noJournal && Array.isArray(msg.result)) {
        msg.result = (msg.result as { name: string }[]).filter((t) => !t.name.startsWith('journal.'));
        ws.send(JSON.stringify(msg));
        return;
      }
      ws.send(m);
    });
  });
  await land(page);
  return page;
}

async function land(page: Page): Promise<void> {
  await page.setViewportSize({ width: 1600, height: 1000 });
  await page.goto(`${origin}/#ticket=${await nextTicket()}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.getByRole('region', { name: 'NQ Z6 5m' }).waitFor({ state: 'attached', timeout: 60_000 });
  await page.waitForTimeout(1_000);
  const restore = page.getByRole('button', { name: 'Restore', exact: true });
  if (await restore.count()) await restore.first().click();
  const trade = page.locator(tab('trade')).first();
  if ((await trade.getAttribute('data-active')) !== 'true') await trade.click();
  await page.waitForTimeout(800);
}

const gateOf = (over: Partial<Gate> = {}): Gate => ({
  holdJournal: false,
  noJournal: false,
  muted: new Set(),
  held: [],
  socket: null,
  ...over,
});

const release = (gate: Gate) => {
  gate.holdJournal = false;
  for (const m of gate.held.splice(0)) gate.socket?.send(m);
};

const tab = (kind: string) => `.dock-tab[data-kind="${kind}"]`;
const groupOf = (page: Page, kind: string) =>
  page.locator('.dv-groupview', { has: page.locator(tab(kind)) }).first();
const overlayOf = (page: Page, has: string) => page.locator('.dv-render-overlay', { has: page.locator(has) }).first();
const JOURNAL = '.jr-tile, .jr-empty, [aria-label="Loading the journal"]';
const POSITIONS = '.positions-tile, [aria-label="Loading positions"]';

async function journalTile(page: Page): Promise<Locator> {
  for (let i = 0; i < 3 && !(await page.locator(`${tab('journal')}[data-active="true"]`).count()); i++) {
    await page
      .locator('.dv-tabs-and-actions-container', { has: page.locator(tab('trade')) })
      .first()
      .getByRole('button', { name: 'Add a panel here' })
      .click();
    await page
      .getByRole('menuitem', { name: /^Journal/ })
      .click({ timeout: 5_000 })
      .catch(() => page.keyboard.press('Escape'));
    await page.waitForTimeout(500);
  }
  await groupOf(page, 'journal').getByRole('button', { name: 'Maximise' }).click();
  await page.waitForTimeout(400);
  return groupOf(page, 'journal');
}

async function sizeTo(page: Page, group: Locator, width: number): Promise<void> {
  for (let i = 0; i < 4; i++) {
    const box = await group.locator('.dv-content-container').boundingBox();
    const now = page.viewportSize();
    if (!box || !now) throw new Error('no journal panel');
    const off = width - Math.round(box.width);
    if (off === 0) return;
    await page.setViewportSize({ width: now.width + off, height: 640 });
    await page.waitForTimeout(300);
  }
}

interface HeadReport {
  tileWidth: number;
  headHeight: number;
  sentence: string;
  sentenceTruncated: boolean;
  sentenceBelowFigure: boolean;
}

const headReport = (body: Locator, busy: boolean): Promise<HeadReport | null> =>
  body.evaluate((root, busy) => {
    const scope = busy ? root.querySelector('[aria-label="Loading the journal"]') : root.querySelector('.t-loaded .jr-tile');
    const head = scope?.querySelector<HTMLElement>('.jr-tile-head');
    const sub = head?.querySelector<HTMLElement>('.jr-tile-sub');
    const fig = head?.querySelector<HTMLElement>('.jr-figure');
    const tile = scope?.querySelector<HTMLElement>('.jr-tile') ?? scope?.closest<HTMLElement>('.jr-tile');
    if (!head || !sub || !fig) return null;
    return {
      tileWidth: Math.round((tile ?? head).getBoundingClientRect().width),
      headHeight: Math.round(head.getBoundingClientRect().height),
      sentence: sub.textContent ?? '',
      sentenceTruncated: sub.scrollWidth > sub.clientWidth,
      sentenceBelowFigure: sub.getBoundingClientRect().top >= fig.getBoundingClientRect().bottom - 1,
    };
  }, busy);

async function openPositions(page: Page): Promise<void> {
  const body = overlayOf(page, POSITIONS);
  if ((await body.count()) && (await body.isVisible())) return;
  await page.locator(tab('positions')).first().click();
  await body.waitFor({ timeout: 10_000 });
}

const report: Record<string, unknown> = { label };
const settle = (page: Page, ms = 700) => page.waitForTimeout(ms);
const shootBoth = async (page: Page, parts: Locator[], name: string) => {
  await page.mouse.move(2, 2);
  await settle(page);
  const boxes = (await Promise.all(parts.map((p) => p.boundingBox()))).filter((b) => b !== null);
  const x = Math.min(...boxes.map((b) => b.x));
  const y = Math.min(...boxes.map((b) => b.y));
  const right = Math.max(...boxes.map((b) => b.x + b.width));
  const bottom = Math.max(...boxes.map((b) => b.y + b.height));
  await page.screenshot({ path: join(dir, `${label}-${name}.png`), clip: { x, y, width: right - x, height: bottom - y } });
};
const shoot = async (target: Locator, name: string) => {
  await target.page().mouse.move(2, 2);
  await settle(target.page());
  await target.screenshot({ path: join(dir, `${label}-${name}.png`) });
};

async function tileAt(browser: Browser, width: number, theme: string): Promise<void> {
  const gate = gateOf({ holdJournal: true });
  const page = await open(browser, gate);
  const group = await journalTile(page);
  await sizeTo(page, group, width);
  report[`${theme}-${String(width)}-mode`] = await page.evaluate(() => document.documentElement.dataset.mode);
  const body = overlayOf(page, JOURNAL);
  await body.locator('[aria-label="Loading the journal"]').waitFor({ state: 'attached', timeout: 10_000 });
  await shoot(group, `${theme}-${String(width)}-skeleton`);
  report[`${theme}-${String(width)}-skeleton`] = await headReport(body, true);
  release(gate);
  await body.locator('[aria-label="Loading the journal"]').waitFor({ state: 'detached', timeout: 30_000 });
  await shoot(group, `${theme}-${String(width)}-loaded`);
  report[`${theme}-${String(width)}-loaded`] = await headReport(body, false);
  gate.holdJournal = true;
  await land(page);
  const again = await journalTile(page);
  await sizeTo(page, again, width);
  await body.locator('[aria-label="Loading the journal"]').waitFor({ state: 'attached', timeout: 10_000 });
  await shoot(again, `${theme}-${String(width)}-skeleton-return`);
  release(gate);
  await page.context().close();
}

async function trade(browser: Browser, roundTrips: number): Promise<void> {
  const page = await open(browser, gateOf());
  const ticket = page.getByRole('region', { name: /^Ticket: / });
  for (let i = 0; i < roundTrips; i++) {
    await ticket.getByRole('button', { name: 'Buy market', exact: true }).click();
    await page.waitForTimeout(800);
    await ticket.getByRole('button', { name: 'Flat', exact: true }).click();
    await page.waitForTimeout(800);
  }
  await page.context().close();
}

async function noJournal(browser: Browser, theme: string): Promise<void> {
  const page = await open(browser, gateOf({ noJournal: true }));
  const group = await journalTile(page);
  await sizeTo(page, group, WIDTHS[0]);
  const empty = overlayOf(page, JOURNAL).locator('.jr-empty');
  await empty.waitFor({ timeout: 30_000 });
  await shoot(group, `${theme}-no-journal-tile`);
  report[`${theme}-no-journal-tile`] = await empty.textContent();
  await page.setViewportSize({ width: 1600, height: 1000 });
  await page.getByRole('navigation', { name: 'Areas' }).getByRole('button', { name: 'Journal' }).click();
  const blank = page.locator('.t-blank');
  await blank.waitFor({ timeout: 30_000 });
  await settle(page);
  await page.mouse.move(2, 2);
  await page.screenshot({ path: join(dir, `${label}-${theme}-no-journal-page.png`) });
  report[`${theme}-no-journal-page`] = await blank.textContent();
  report[`${theme}-no-journal-mode`] = await page.evaluate(() => document.documentElement.dataset.mode);
  await rpc.tool('ui.show_area', { area: 'desk' });
  await page.context().close();
}

const browser = await chromium.launch({ headless: true });
try {
  if (steps.has('widths')) for (const width of WIDTHS) await tileAt(browser, width, 'dark');

  if (steps.has('positions')) {
    const page = await open(browser, gateOf());
    await openPositions(page);
    const panel = groupOf(page, 'positions');
    await overlayOf(page, POSITIONS).getByText('Flat', { exact: true }).waitFor({ timeout: 30_000 });
    await shootBoth(page, [panel, overlayOf(page, POSITIONS)], 'positions-flat');
    const gate = gateOf({ muted: new Set(['positions']) });
    await page.context().close();
    const again = await open(browser, gate);
    await openPositions(again);
    const panel2 = groupOf(again, 'positions');
    const words = overlayOf(again, POSITIONS).locator('.pz-flat');
    await words.waitFor({ timeout: 30_000 });
    report.positionsBeforeDrop = await words.textContent();
    await gate.socket?.close({ code: 1012, reason: 'verify: drop' });
    await overlayOf(again, POSITIONS).getByText('Loading…', { exact: true }).waitFor({ timeout: 30_000 });
    await openPositions(again);
    await shootBoth(again, [panel2, overlayOf(again, POSITIONS)], 'positions-loading');
    report.positionsLoading = await words.textContent();
    await again.context().close();
  }

  if (steps.has('ticket')) {
    const page = await open(browser, gateOf({ muted: new Set(['accounts']) }));
    const ticket = page.getByRole('region', { name: /^Ticket: / });
    const tips: Record<string, string | null> = {};
    for (const name of ['Cancel', 'Breakeven', 'Reverse']) {
      const button = ticket.getByRole('button', { name, exact: true });
      await page.mouse.move(2, 2);
      await settle(page, 800);
      await button.locator('..').hover();
      const tip = page.getByRole('tooltip');
      await tip.waitFor({ timeout: 5_000 });
      await settle(page, 400);
      tips[name] = await tip.textContent();
      const box = await ticket.boundingBox();
      const tipBox = await tip.boundingBox();
      if (box && tipBox) {
        const x = Math.min(box.x, tipBox.x) - 8;
        const y = Math.min(box.y, tipBox.y) - 8;
        await page.screenshot({
          path: join(dir, `${label}-ticket-${name.toLowerCase()}.png`),
          clip: {
            x,
            y,
            width: Math.max(box.x + box.width, tipBox.x + tipBox.width) - x + 8,
            height: Math.max(box.y + box.height, tipBox.y + tipBox.height) - y + 8,
          },
        });
      }
      await page.mouse.move(2, 2);
      await tip.waitFor({ state: 'detached', timeout: 5_000 }).catch(() => undefined);
    }
    report.ticketTips = tips;
    await page.context().close();
  }

  if (steps.has('no-journal')) await noJournal(browser, 'dark');

  if (steps.has('trades')) {
    await trade(browser, 2);
    for (const width of WIDTHS) await tileAt(browser, width, 'dark-trades');
  }

  if (steps.has('light')) {
    const page = await open(browser, gateOf());
    await rpc.tool('ui.show_area', { area: 'settings', item: 'appearance' });
    await page.getByRole('radiogroup', { name: 'Appearance' }).getByRole('radio', { name: 'Light' }).click();
    await page.waitForFunction(() => document.documentElement.dataset.mode === 'light');
    await rpc.tool('ui.show_area', { area: 'desk' });
    await page.context().close();
    if (steps.has('no-journal')) await noJournal(browser, 'light');
    if (steps.has('trades')) for (const width of WIDTHS) await tileAt(browser, width, 'light-trades');
  }

  writeFileSync(join(dir, `${label}-report.json`), JSON.stringify(report, null, 2));
  console.log(JSON.stringify(report, null, 2));
  console.log(`stills in ${dir}`);
} catch (err) {
  await current?.screenshot({ path: join(dir, `${label}-failed.png`) }).catch(() => undefined);
  throw err;
} finally {
  await browser.close();
  rpc.close();
  runtime.kill('SIGTERM');
  rmSync(data, { recursive: true, force: true });
}
