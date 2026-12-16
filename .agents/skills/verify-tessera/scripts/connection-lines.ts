#!/usr/bin/env node
import { spawn, type ChildProcess } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { chromium } from 'playwright';
import { resolveRuntimeBinary, TEST_RUNTIME } from '../../../../apps/desktop/dev/runtime-bin.ts';

const [out = '.e2e/artifacts/verify/connection-lines', uiDir] = process.argv.slice(2);
const repo = resolve(import.meta.dirname, '../../../..');
const dir = resolve(out);
mkdirSync(dir, { recursive: true });
const data = mkdtempSync(join(tmpdir(), 'tessera-connection-lines-'));
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME }).path;
const AFTER_MS = 20_000;

interface Served {
  process: ChildProcess;
  origin: string;
  token: string;
  ticket: string;
}

async function serve(): Promise<Served> {
  const child = spawn(
    bin,
    ['serve', '--port', '0', '--ui-dir', uiDir ?? join(repo, 'apps/desktop/dist'), '--data-dir', data, '--launch-tickets'],
    {
      stdio: ['pipe', 'pipe', 'inherit'],
      env: { ...process.env, TESSERA_NO_RITHMIC: '1', TESSERA_TEST_MARKET: 'busy' },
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
  return { process: child, origin: `http://127.0.0.1:${String(ready.port)}`, token: ready.token, ticket: ready.ticket };
}

async function connect(at: Served): Promise<{ tool: (name: string, input: unknown) => Promise<unknown>; close: () => void }> {
  const ws = new WebSocket(`${at.origin.replace(/^http/, 'ws')}/ws`);
  await new Promise((done, fail) => {
    ws.onopen = done;
    ws.onerror = fail;
  });
  const waiting = new Map<number, (m: { result?: unknown }) => void>();
  ws.onmessage = (e) => {
    const m = JSON.parse(String(e.data)) as { id?: number; result?: unknown };
    if (m.id !== undefined) waiting.get(m.id)?.(m);
  };
  let id = 0;
  const call = (method: string, params: unknown) =>
    new Promise<{ result?: unknown }>((done) => {
      waiting.set(++id, done);
      ws.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
    });
  await call('session.hello', {
    client: { name: 'connection-lines', version: '0', platform: 'node' },
    protocolVersion: 1,
    token: at.token,
  });
  return {
    tool: async (name, input) => ((await call('tools.invoke', { name, input })).result as { output?: unknown }).output,
    close: () => ws.close(),
  };
}

interface Played {
  line: string;
}

function tagClips(): void {
  const urlOf = new WeakMap<object, string>();
  const played: Played[] = [];
  const arrayBuffer = Response.prototype.arrayBuffer;
  Response.prototype.arrayBuffer = async function (this: Response) {
    const buf = await arrayBuffer.call(this);
    urlOf.set(buf, this.url);
    return buf;
  };
  const decode = BaseAudioContext.prototype.decodeAudioData;
  BaseAudioContext.prototype.decodeAudioData = async function (this: BaseAudioContext, bytes: ArrayBuffer) {
    const url = urlOf.get(bytes);
    const audio = await decode.call(this, bytes);
    if (url) urlOf.set(audio, url);
    return audio;
  } as typeof decode;
  const start = AudioBufferSourceNode.prototype.start;
  AudioBufferSourceNode.prototype.start = function (this: AudioBufferSourceNode, ...args: number[]) {
    const url = this.buffer ? urlOf.get(this.buffer) : undefined;
    const file = url ? (url.split('/').pop() ?? '') : '';
    played.push({ line: file.replace(/-[^-]+\.mp3$/, '') });
    start.apply(this, args);
  };
  (window as unknown as { voiceProbe: () => Played[] }).voiceProbe = () => played.map((p) => ({ ...p }));
}

interface MockHealth {
  status: string;
  connection?: { state: string };
  message: string | null;
}

const browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] });
const page = await browser.newPage({ viewport: { width: 1600, height: 1000 } });
await page.addInitScript(tagClips);
const at = await serve();
const rpc = await connect(at);
const failures: string[] = [];
const steps: { step: string; heard: string[]; health: MockHealth | undefined }[] = [];
const heardNow = async () =>
  (await page.evaluate(() => (window as unknown as { voiceProbe: () => Played[] }).voiceProbe())).map((p) => p.line);
const mockHealth = async () => {
  const listed = (await rpc.tool('connections.list', {})) as { connections: { id: string; health: MockHealth }[] };
  return listed.connections.find((c) => c.id === 'mock')?.health;
};
const voiceLines = (heard: string[]) => heard.filter((l) => l.startsWith('connection_'));

async function hears(step: string, expected: string[], act: () => void, watchMs: number): Promise<void> {
  const before = (await heardNow()).length;
  act();
  await page.waitForTimeout(watchMs);
  const heard = voiceLines((await heardNow()).slice(before));
  const health = await mockHealth();
  steps.push({ step, heard, health });
  const ok = JSON.stringify(heard) === JSON.stringify(expected);
  console.info(
    `${ok ? 'ok  ' : 'FAIL'} ${step}: heard ${heard.length ? heard.join(', ') : 'nothing'} (wanted ${expected.join(', ') || 'nothing'}); mock ${health?.status ?? '?'} ${health?.connection?.state ?? ''}`,
  );
  if (!ok) failures.push(step);
}

try {
  const connections = (await rpc.tool('connections.list', {})) as { dataSource: string };
  if (connections.dataSource !== 'mock') throw new Error('refused: not the sim runtime');

  await page.goto(`${at.origin}/#ticket=${at.ticket}`);
  await page.getByRole('main', { name: 'Workspace' }).waitFor({ timeout: 60_000 });
  await page.waitForTimeout(8_000);

  await hears('the mock market drops', ['connection_lost'], () => at.process.kill('SIGUSR1'), 8_000);
  await page.screenshot({ path: join(dir, 'dropped.png') });
  await hears(
    'the mock market is back and its gap fills',
    ['connection_restored'],
    () => at.process.kill('SIGUSR2'),
    AFTER_MS,
  );
  await page.screenshot({ path: join(dir, 'back.png') });

  const log = join(data, 'logs', 'runtime.log');
  const changes = existsSync(log)
    ? readFileSync(log, 'utf8')
        .split('\n')
        .filter((l) => l.includes('health mock '))
        .map((l) => (JSON.parse(l) as { fields: { message: string } }).fields.message)
    : [];
  writeFileSync(join(dir, 'health-changes.txt'), `${changes.join('\n')}\n`);
  const logged = (what: RegExp) => changes.some((c) => what.test(c));
  for (const [what, line] of [
    [/Ok -> Degraded; connection Reconnecting \{ attempt: 1, reason: "simulated outage" \}/, 'the drop is logged with its reason'],
    [/Degraded -> (Ok|Degraded); connection Live/, 'the return is logged'],
  ] as const) {
    console.info(`${logged(what) ? 'ok  ' : 'FAIL'} ${line}`);
    if (!logged(what)) failures.push(line);
  }
} catch (err) {
  failures.push(err instanceof Error ? err.message.split('\n')[0]! : String(err));
  console.error(err);
} finally {
  writeFileSync(join(dir, 'connection-lines.json'), `${JSON.stringify({ failures, steps }, null, 2)}\n`);
  rpc.close();
  await browser.close();
  at.process.kill();
  rmSync(data, { recursive: true, force: true });
}
for (const f of failures) console.error(`FAIL: ${f}`);
console.info(failures.length === 0 ? `ok: evidence in ${dir}` : `failed: evidence in ${dir}`);
process.exit(failures.length === 0 ? 0 : 1);
