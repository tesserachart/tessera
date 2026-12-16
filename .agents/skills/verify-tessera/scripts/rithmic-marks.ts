#!/usr/bin/env node
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium, type Locator, type Page } from 'playwright';
import { RuntimeRpc } from '../../../../e2e/agent/support/runtime.ts';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/rithmic-marks', uiDir, scene = 'pr', binArg] = process.argv.slice(2);
if (scene !== 'pr' && scene !== 'main') {
  console.error('usage: rithmic-marks.ts [evidence dir] [ui dir] [pr|main] [runtime bin]');
  process.exit(2);
}
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const ui = uiDir || join(repo, 'apps/desktop/dist');
const bin = binArg ?? resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const MARKS = ['Trading Platform by Rithmic', 'Powered by OMNE'];

const failures: string[] = [];
const expectThat = (ok: boolean, line: string) => {
  if (scene === 'main') return;
  console.info(`${ok ? 'ok' : 'FAIL'}: ${line}`);
  if (!ok) failures.push(line);
};

interface Runtime {
  port: number;
  ticket: string;
  token: string;
  child: ChildProcess;
  data: string;
}

async function launch(): Promise<Runtime> {
  const data = mkdtempSync(join(tmpdir(), 'tessera-rithmic-marks-'));
  const child = spawn(bin, ['serve', '--port', '0', '--ui-dir', ui, '--data-dir', data, '--launch-tickets'], {
    stdio: ['pipe', 'pipe', 'inherit'],
    env: { ...process.env, TESSERA_TEST_RITHMIC: 'traded' },
  });
  const ready = await new Promise<{ port: number; ticket: string; token: string }>((done, fail) => {
    child.once('exit', (code) => fail(new Error(`the sim runtime exited (${String(code)})`)));
    const seen: { port?: number; ticket?: string; token?: string } = {};
    createInterface({ input: child.stdout! }).on('line', (line) => {
      try {
        Object.assign(seen, JSON.parse(line) as object);
      } catch {
        return;
      }
      if (seen.port && seen.ticket && seen.token) done({ port: seen.port, ticket: seen.ticket, token: seen.token });
    });
  });
  return { ...ready, child, data };
}

async function stop(runtime: Runtime) {
  const exited = new Promise((done) => runtime.child.once('exit', done));
  runtime.child.kill('SIGTERM');
  await exited;
  rmSync(runtime.data, { recursive: true, force: true });
}

const marksIn = async (where: Locator): Promise<string[]> => {
  const group = where.getByRole('group', { name: 'Rithmic attribution' });
  if ((await group.count()) === 0) return [];
  return group.getByRole('img').evaluateAll((imgs) => imgs.map((i) => (i as HTMLImageElement).alt));
};

const settle = (page: Page, ms = 900) => page.waitForTimeout(ms);

async function shoot(page: Page, name: string, crop?: Locator) {
  await page.mouse.move(1590, 500);
  await settle(page);
  await page.screenshot({ path: join(dir, `${scene}-${name}.png`) });
  if (crop) await crop.screenshot({ path: join(dir, `${scene}-${name}-crop.png`) });
}

const browser = await chromium.launch();
const runtime = await launch();
const origin = `http://127.0.0.1:${String(runtime.port)}`;
const rpc = await RuntimeRpc.open({ origin, token: runtime.token, ticket: runtime.ticket });
const words: string[] = [];
try {
  const { dataSource } = await rpc.tool<{ dataSource: string }>('connections.list', {});
  const { accounts } = await rpc.tool<{ accounts: { account: { environment: string } }[] }>(
    'portfolio.get_accounts',
    {},
  );
  if (dataSource !== 'mock' || accounts.some((a) => a.account.environment !== 'paper')) {
    throw new Error('refused: not the sim runtime');
  }

  const context = await browser.newContext({ viewport: { width: 1600, height: 1000 }, deviceScaleFactor: 2 });
  const page = await context.newPage();
  await page.goto(`${origin}/#ticket=${runtime.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.waitForFunction(() => document.querySelectorAll('.t-splash').length === 0, null, { timeout: 60_000 });
  const positions = page.locator('.positions-tile:not([role="status"] *)').first();
  const journalHead = page.locator('.jr-pagehead');
  const showArea = (area: string, journal?: object) =>
    rpc.tool('ui.show_area', journal ? { area, journal } : { area });
  const unfoldPositions = async () => {
    if (await positions.isVisible()) return;
    await page.getByText('Positions', { exact: true }).filter({ visible: true }).first().click();
    await positions.waitFor({ state: 'visible', timeout: 10_000 });
  };

  const ticket = page.getByRole('region', { name: /^Ticket: / });
  await ticket.getByRole('button', { name: 'Buy market', exact: true }).waitFor({ timeout: 60_000 });
  await ticket.getByRole('button', { name: 'Buy market', exact: true }).click();
  await settle(page, 2_000);
  await ticket.getByRole('button', { name: 'Sell market', exact: true }).click();
  await unfoldPositions();
  await positions.getByText(/^Fills today · 2/).waitFor({ timeout: 30_000 });
  await shoot(page, 'positions-paper', positions);
  expectThat((await marksIn(positions)).length === 0, 'Positions with paper fills only: no marks');
  await showArea('journal', { section: 'overview', account: 'all' });
  await journalHead.waitFor();
  await settle(page, 2_000);
  await shoot(page, 'journal-paper', journalHead);
  expectThat((await marksIn(journalHead)).length === 0, 'Journal with paper trades only: no marks');

  await page.getByRole('button', { name: /^Settings/ }).first().click();
  await page.getByRole('button', { name: 'Connections', exact: true }).first().click();
  await page.getByRole('button', { name: 'Add connection' }).first().click();
  await page.getByRole('menuitem', { name: /^Rithmic/ }).click();
  const form = page.getByRole('region', { name: 'Add a Rithmic login' });
  await form.getByRole('button', { name: 'Firm' }).click();
  await page.getByRole('option', { name: 'Tessera Test' }).click();
  await form.getByRole('combobox', { name: 'Gateway' }).filter({ hasText: 'Chicago Area' }).waitFor();
  await form.getByLabel('User').fill('trader');
  await form.getByLabel('Password').fill('demo');
  await form.getByRole('button', { name: /^Test and save/ }).click();
  await page
    .getByRole('navigation', { name: 'Connection status' })
    .getByRole('button', { name: /^Tessera Test · Rithmic: / })
    .waitFor({ timeout: 60_000 });
  await page.reload();
  await page.getByRole('region', { name: 'Your connections' }).waitFor({ timeout: 60_000 });

  for (const [theme, preset] of [
    ['dark', 'tessera'],
    ['light', 'tessera-light'],
  ] as const) {
    await rpc.tool('settings.set', { key: 'appearance.theme', value: { preset } });
    await page.getByRole('navigation', { name: 'Areas' }).getByRole('button', { name: /^Desk/ }).click();
    await page.getByRole('main', { name: 'Workspace' }).waitFor({ state: 'visible' });
    await settle(page, 1_500);
    await unfoldPositions();
    await positions.getByText(/^Fills today · 6/).waitFor({ timeout: 30_000 });
    await shoot(page, `positions-${theme}`, positions);
    const onPositions = await marksIn(positions);
    words.push(`positions ${theme}: ${onPositions.join(', ') || 'no marks'}`);
    expectThat(String(onPositions) === String(MARKS), `Positions with Rithmic fills (${theme}): both marks`);
    const tile = await positions.boundingBox();
    const group = positions.getByRole('group', { name: 'Rithmic attribution' });
    const marks = (await group.count()) > 0 ? await group.boundingBox() : null;
    expectThat(
      !!tile && !!marks && marks.y + marks.height <= tile.y + tile.height && tile.y + tile.height <= 1000,
      `the Positions marks sit inside the panel, on screen (${theme})`,
    );

    await showArea('journal', { section: 'overview', account: 'all' });
    if (scene === 'pr')
      await journalHead.getByRole('group', { name: 'Rithmic attribution' }).waitFor({ timeout: 60_000 });
    else await settle(page, 3_000);
    await shoot(page, `journal-${theme}`, journalHead);
    const onJournal = await marksIn(journalHead);
    words.push(`journal ${theme}: ${onJournal.join(', ') || 'no marks'}`);
    expectThat(String(onJournal) === String(MARKS), `Journal over every account (${theme}): both marks`);

    await showArea('journal', { section: 'trades', account: 'all' });
    await settle(page, 1_500);
    await shoot(page, `journal-trades-${theme}`, journalHead);
  }

  await showArea('journal', { section: 'overview', account: 'paper-main' });
  await settle(page, 2_000);
  await shoot(page, 'journal-paper-account', journalHead);
  expectThat((await marksIn(journalHead)).length === 0, 'Journal scoped to the Paper account: no marks');
  writeFileSync(join(dir, `${scene}-words.txt`), `${words.join('\n')}\n`);
} finally {
  rpc.close();
  await stop(runtime);
  await browser.close();
}

if (failures.length > 0) {
  console.error(`${String(failures.length)} failed`);
  process.exit(1);
}
