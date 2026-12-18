#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Page } from 'playwright';
import { RuntimeRpc } from '../../../../e2e/agent/support/runtime.ts';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/label-widths', uiDir, label = 'pr', binArg] = process.argv.slice(2);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });

const WINDOW_MIN = { width: 1100, height: 680 };
const TICKET_SHOTS = [280, 240, 200];
const RIGHT_COLUMN_FOLD = 320;

const data = mkdtempSync(join(tmpdir(), 'tessera-labels-'));
const bin = binArg ?? resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const runtime = spawn(
  bin,
  ['serve', '--port', '0', '--ui-dir', uiDir ?? join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
  { stdio: ['pipe', 'pipe', 'ignore'], env: { ...process.env, TESSERA_NO_RITHMIC: '1' } },
);
const ready = await new Promise<{ port: number; ticket: string; token: string }>((done, fail) => {
  runtime.once('exit', (code) => fail(new Error(`the sim runtime exited (${String(code)})`)));
  const seen: { port?: number; ticket?: string; token?: string } = {};
  createInterface({ input: runtime.stdout }).on('line', (line) => {
    try {
      Object.assign(seen, JSON.parse(line) as object);
    } catch {
      return;
    }
    if (seen.port && seen.ticket && seen.token) done({ port: seen.port, ticket: seen.ticket, token: seen.token });
  });
});
const origin = `http://127.0.0.1:${String(ready.port)}`;
const rpc = await RuntimeRpc.open({ origin, token: ready.token, ticket: ready.ticket });

const { dataSource } = await rpc.tool<{ dataSource: string }>('connections.list', {});
const { accounts } = await rpc.tool<{ accounts: { account: { environment: string } }[] }>('portfolio.get_accounts', {});
if (dataSource !== 'mock' || accounts.some((a) => a.account.environment !== 'paper')) {
  throw new Error('refused: not the sim runtime');
}

const setup = await rpc.tool<{ id: string }>('journal.save_setup', { name: 'Opening drive' });
const days = ['2026-09-14', '2026-09-21', '2026-09-28', '2026-09-29', '2026-09-30', '2026-10-01', '2026-10-02'];
for (const [i, day] of days.entries()) {
  const entryPrice = 24000 + i * 9;
  await rpc.tool('journal.log_trade', {
    account: 'Label check',
    symbol: 'NQZ6',
    side: i % 2 ? 'sell' : 'buy',
    qty: 1 + (i % 3),
    entryPrice,
    entryTime: `${day}T14:00:00Z`,
    exitPrice: entryPrice + (i % 3 === 0 ? -12.5 : 18.25) * (i % 2 ? -1 : 1),
    exitTime: `${day}T14:40:00Z`,
    fees: 2.4,
    stopPrice: i % 2 ? entryPrice + 20 : entryPrice - 20,
    setupId: setup.id,
  });
}

interface Fault {
  where: string;
  text: string;
  fault: 'clipped' | 'wrapped';
  width: number;
}

async function faults(page: Page, where: string, selector: string, width: number): Promise<Fault[]> {
  return page.evaluate(
    ({ where, selector, width }) => {
      const found: { where: string; text: string; fault: 'clipped' | 'wrapped'; width: number }[] = [];
      const hidden = (el: Element) => {
        const box = el.getBoundingClientRect();
        const cs = getComputedStyle(el);
        return box.width <= 1 || box.height <= 1 || cs.visibility === 'hidden' || cs.clipPath.startsWith('inset');
      };
      for (const el of document.querySelectorAll<HTMLElement>(selector)) {
        if (!el.offsetParent || hidden(el)) continue;
        const cs = getComputedStyle(el);
        const box = el.getBoundingClientRect();
        const left = box.left + Number.parseFloat(cs.paddingLeft) + Number.parseFloat(cs.borderLeftWidth);
        const right = box.right - Number.parseFloat(cs.paddingRight) - Number.parseFloat(cs.borderRightWidth);
        const text = (el.textContent ?? '').trim().replace(/\s+/g, ' ');
        let clipped = false;
        let wrapped = false;
        const walk = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        for (let n = walk.nextNode(); n; n = walk.nextNode()) {
          if (!n.textContent?.trim() || !n.parentElement || hidden(n.parentElement)) continue;
          const range = document.createRange();
          range.selectNodeContents(n);
          const rects = [...range.getClientRects()].filter((r) => r.width > 0);
          const tops = rects.map((r) => r.top).sort((x, y) => x - y);
          if (tops.length > 1 && tops[tops.length - 1]! - tops[0]! > 4) wrapped = true;
          const span = range.getBoundingClientRect();
          if (span.right > right + 0.5 || span.left < left - 0.5) clipped = true;
        }
        if (cs.flexWrap === 'wrap') {
          const kids = [...el.children].filter((k) => !hidden(k)).map((k) => k.getBoundingClientRect());
          const rows = kids.map((k) => k.top + k.height / 2);
          if (rows.length > 1 && Math.max(...rows) - Math.min(...rows) > 4) wrapped = true;
        }
        if (clipped) found.push({ where, text, fault: 'clipped', width });
        if (wrapped) found.push({ where, text, fault: 'wrapped', width });
      }
      return found;
    },
    { where, selector, width },
  );
}

async function settle(page: Page, ms = 400) {
  await page.evaluate(() => document.fonts.ready);
  await page.waitForTimeout(ms);
}

async function ticketWidth(page: Page) {
  const box = await page.locator('.tk').first().boundingBox();
  if (!box) throw new Error('the ticket is not on screen');
  return box;
}

async function narrowTicketTo(page: Page, width: number) {
  for (let tries = 0; tries < 4; tries++) {
    const tk = await ticketWidth(page);
    if (Math.abs(tk.width - width) < 1) return;
    const sashes = await page.locator('.dv-sash').evaluateAll((els) =>
      els.map((e) => {
        const r = e.getBoundingClientRect();
        return { x: r.x + r.width / 2, y: r.y + r.height / 2, w: r.width, h: r.height };
      }),
    );
    const sash = sashes
      .filter((s) => s.h > s.w && s.y > tk.y && s.y - s.h / 2 <= tk.y + tk.height)
      .sort((a, b) => Math.abs(a.x - tk.x) - Math.abs(b.x - tk.x))[0];
    if (!sash) throw new Error('no sash beside the ticket');
    await page.mouse.move(sash.x, tk.y + 40);
    await page.mouse.down();
    await page.mouse.move(sash.x + (tk.width - width), tk.y + 40, { steps: 8 });
    await page.mouse.up();
    await settle(page, 200);
  }
}

const browser = await chromium.launch();
const report: { label: string; faults: Fault[]; ticket: Record<string, number | null> } = {
  label,
  faults: [],
  ticket: {},
};
try {
  const page = await browser.newPage({ viewport: WINDOW_MIN, deviceScaleFactor: 2 });
  await page.goto(`${origin}/#ticket=${ready.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  const ticket = page.getByRole('region', { name: /^Ticket: / });
  await ticket.locator('.tk-exit').first().waitFor({ timeout: 120_000 });
  await settle(page, 1_500);
  await ticket.getByRole('button', { name: 'Buy market', exact: true }).click({ timeout: 120_000 });
  await ticket.locator('.tk-exit.is-primary:not(:disabled)').waitFor({ timeout: 30_000 });
  await settle(page, 600);

  const shootTicket = async (name: string, width: number) => {
    const tk = await ticketWidth(page);
    const row = await ticket.locator('.tk-grid-row.is-exits').boundingBox();
    if (!row) throw new Error('no exit row');
    report.faults.push(...(await faults(page, name, '.tk-exit', width)));
    const top = Math.max(tk.y, row.y - 120);
    await page.screenshot({
      path: join(dir, `${label}-${name}.png`),
      clip: { x: tk.x, y: top, width: tk.width, height: row.y + row.height + 10 - top },
    });
  };

  const start = Math.round((await ticketWidth(page)).width);
  report.ticket.columnStart = start;
  await shootTicket(`ticket-column-${String(start)}`, start);
  for (let w = start - 2; w >= RIGHT_COLUMN_FOLD + 4; w -= 2) await narrowTicketTo(page, w);
  const narrowest = Math.round((await ticketWidth(page)).width);
  if (narrowest === 0 || narrowest > RIGHT_COLUMN_FOLD + 6) throw new Error(`the column did not hold near its fold: ${String(narrowest)}`);
  report.ticket.columnNarrowest = narrowest;
  await shootTicket(`ticket-column-${String(narrowest)}`, narrowest);

  const firstClip: Record<string, number> = {};
  for (let w = narrowest - (narrowest % 2); w >= 100; w -= 2) {
    await page.evaluate((px) => {
      const tk = document.querySelector<HTMLElement>('.tk');
      if (tk) Object.assign(tk.style, { flex: 'none', width: `${String(px)}px` });
    }, w);
    await page.waitForTimeout(30);
    for (const f of await faults(page, 'held ticket', '.tk-exit', w)) firstClip[f.text] ??= w;
    if (TICKET_SHOTS.includes(w)) await shootTicket(`ticket-held-${String(w)}`, w);
  }
  for (const [word, w] of Object.entries(firstClip)) report.ticket[`${word} first clips at`] = w;
  report.faults = report.faults.filter((f) => !f.where.startsWith('ticket-held'));

  const journalPages = [
    { name: 'dashboard', view: { section: 'overview', range: 'all', account: 'all' }, root: '.jd-cal, .jr-page' },
    { name: 'trades', view: { section: 'trades', range: 'all', account: 'all' }, root: '.jr-trades' },
    { name: 'import', view: { section: 'import' }, root: '.ji-steps' },
  ] as const;
  const labelSelectors = [
    '.jk-label',
    '.jk-badge',
    '.jd-cal-dow span',
    '.jd-today-badge',
    '.jd-cal-date',
    '.ji-steps li',
    '.jr-trades .jr-table thead th',
  ].join(', ');
  for (const jp of journalPages) {
    await page.setViewportSize({ width: 1600, height: 1000 });
    await rpc.tool('ui.show_area', { area: 'journal', journal: jp.view });
    await page.locator(jp.root).first().waitFor({ timeout: 30_000 });
    await settle(page, 1_200);
    for (let width = 1600; width >= WINDOW_MIN.width; width -= 20) {
      await page.setViewportSize({ width, height: WINDOW_MIN.height });
      await page.waitForTimeout(40);
      report.faults.push(...(await faults(page, jp.name, labelSelectors, width)));
    }
    await page.setViewportSize(WINDOW_MIN);
    await settle(page);
    await page.screenshot({ path: join(dir, `${label}-journal-${jp.name}-1100.png`) });
  }
  const cal = page.locator('.jd-cal').first();
  await rpc.tool('ui.show_area', { area: 'journal', journal: { section: 'overview', range: 'all', account: 'all' } });
  await cal.waitFor({ timeout: 30_000 });
  {
    await cal.scrollIntoViewIfNeeded();
    await settle(page);
    await cal.screenshot({ path: join(dir, `${label}-journal-calendar-1100.png`) });
  }
  await rpc.tool('ui.show_area', { area: 'journal', journal: { section: 'trades', range: 'all', account: 'all' } });
  const head = page.locator('.jr-trades .jr-table-wrap').first();
  await head.waitFor({ timeout: 30_000 });
  await settle(page);
  const hb = await head.boundingBox();
  if (hb) {
    await page.screenshot({
      path: join(dir, `${label}-journal-trades-head-1100.png`),
      clip: { x: hb.x, y: hb.y, width: hb.width, height: Math.min(hb.height, 160) },
    });
  }
  const scrolled = await page.evaluate(() => {
    const wrap = document.querySelector('.jr-trades .jr-table-wrap');
    const scroller = [...(wrap?.querySelectorAll<HTMLElement>('*') ?? [])].find((e) => e.scrollWidth > e.clientWidth + 1);
    if (!scroller) return false;
    scroller.scrollLeft = scroller.scrollWidth;
    return true;
  });
  report.ticket.tradesTableScrollsSideways = scrolled ? 1 : 0;
  if (scrolled && hb) {
    await settle(page, 300);
    report.faults.push(...(await faults(page, 'trades scrolled to the end', labelSelectors, WINDOW_MIN.width)));
    await page.screenshot({
      path: join(dir, `${label}-journal-trades-head-1100-end.png`),
      clip: { x: hb.x, y: hb.y, width: hb.width, height: Math.min(hb.height, 160) },
    });
  }
  writeFileSync(join(dir, `${label}-report.json`), JSON.stringify(report, null, 2));
  console.info(JSON.stringify({ label, ticket: report.ticket, faults: report.faults.length }));
} finally {
  rpc.close();
  await browser.close();
  runtime.kill();
  rmSync(data, { recursive: true, force: true });
}
