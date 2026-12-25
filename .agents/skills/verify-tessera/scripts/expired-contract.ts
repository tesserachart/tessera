#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';
import { RuntimeRpc, type LayoutModel } from '../../../../e2e/agent/support/runtime.ts';

const [out = '.e2e/artifacts/verify/expired-contract', uiDir, label = 'pr', dates = 'dated'] = process.argv.slice(2);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });

const EXPIRED = 'NQU6.CME';

const data = mkdtempSync(join(tmpdir(), 'tessera-expired-contract-'));
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const runtime = spawn(
  bin,
  ['serve', '--port', '0', '--ui-dir', uiDir ?? join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
  {
    stdio: ['pipe', 'pipe', 'ignore'],
    env: {
      ...process.env,
      TESSERA_NO_RITHMIC: '1',
      ...(dates === 'undated' ? { TESSERA_TEST_EXPIRED: 'undated' } : {}),
    },
  },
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

interface ChartView {
  tileId: string;
  instrument: string;
  layers: string[];
  drawings: string[];
}

async function desk(): Promise<{ id: string; unsaved: boolean; charts: ChartView[] }> {
  const { activeId } = await rpc.tool<{ activeId: string }>('layout.list', {});
  const l = await rpc.tool<LayoutModel & { unsaved?: boolean }>('layout.get', { layoutId: activeId });
  return {
    id: l.id,
    unsaved: l.unsaved === true,
    charts: Object.values(l.charts).map((c) => {
      const chart = c as unknown as {
        tileId: string;
        instrument: string;
        layers: { kind: string }[];
        drawings?: { kind: string; instrument: string }[];
      };
      return {
        tileId: chart.tileId,
        instrument: chart.instrument,
        layers: chart.layers.map((x) => x.kind),
        drawings: (chart.drawings ?? []).map((d) => `${d.kind} on ${d.instrument}`),
      };
    }),
  };
}

const report: Record<string, unknown> = { label, dates };
const browser = await chromium.launch({ headless: true });
const context = await browser.newContext({ viewport: { width: 1600, height: 1000 }, deviceScaleFactor: 2 });
const page = await context.newPage();
try {
  await page.goto(`${origin}/#ticket=${ready.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.getByRole('region', { name: 'NQ Z6 5m' }).waitFor({ timeout: 60_000 });
  await page.waitForTimeout(2_000);

  const first = await desk();
  const tileId = first.charts[0]!.tileId;
  const quote = await rpc.tool<{ last: number | null; bid: number | null }>('market.get_quote', {
    instrument: 'NQZ6.CME',
  });
  await rpc.tool('chart.set_symbol', { layoutId: first.id, tileId, instrument: EXPIRED });
  await rpc.tool('chart.add_layer', { layoutId: first.id, tileId, kind: 'ema' });
  await rpc.tool('chart.add_drawing', {
    layoutId: first.id,
    tileId,
    kind: 'horizontal_line',
    points: [{ t: null, price: Math.round(quote.last ?? quote.bid ?? 0) }],
  });
  await rpc.tool('workspace.save', { layoutId: first.id });
  report.saved = await desk();
  report.savedSpec = await rpc
    .tool<{ instrument: { tradable: boolean }; spec: { expiry: string | null; lastTrade: number | null } }>(
      'market.get_contract_spec',
      { instrument: EXPIRED },
    )
    .then((s) => ({ tradable: s.instrument.tradable, expiry: s.spec.expiry, lastTrade: s.spec.lastTrade }));

  await page.reload();
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  const moved = await page
    .getByRole('region', { name: 'NQ Z6 5m' })
    .waitFor({ timeout: 30_000 })
    .then(() => true)
    .catch(() => false);
  await page.waitForTimeout(3_000);
  report.movedOnScreen = moved;
  report.notice = await page
    .getByRole('region', { name: 'Desk notices' })
    .or(page.locator('[aria-label="Desk notices"]'))
    .first()
    .innerText()
    .catch(() => null);
  report.chartTabs = await page.locator('.dock-tab[data-kind="chart"]').allInnerTexts();
  await page.screenshot({ path: join(dir, `${label}-opened.png`) });
  report.opened = await desk();
} finally {
  writeFileSync(join(dir, `${label}-report.json`), JSON.stringify(report, null, 2));
  console.log(JSON.stringify(report, null, 2));
  rpc.close();
  await browser.close();
  runtime.kill('SIGTERM');
  rmSync(data, { recursive: true, force: true });
}
