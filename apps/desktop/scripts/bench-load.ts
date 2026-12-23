import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { parseArgs } from 'node:util';
import { chromium, type Browser, type Page } from 'playwright';
import type { PaintFrame } from '@tessera/chart';
import { askRuntimeToExit, resolveRuntimeBinary, TEST_RUNTIME } from '../dev/runtime-bin.ts';

interface SceneLayer {
  kind: string;
  params?: { inputs: Record<string, string | number> };
}

interface Scene {
  tf: string;
  template: string | null;
  layers: readonly SceneLayer[];
  baseline: string;
  vpLabel?: string;
  now?: string;
  quirks?: Quirks;
}

const kinds = (...k: string[]): SceneLayer[] => k.map((kind) => ({ kind }));

const SCENES = {
  'order-flow': {
    tf: '1m',
    template: 'Order flow',
    layers: [],
    baseline: 'load-baseline.json',
  },
  'order-flow-5m': {
    tf: '5m',
    template: null,
    layers: kinds('vwap', 'volume_profile', 'delta', 'footprint'),
    baseline: 'load-baseline.order-flow-5m.json',
  },
  'big-trades-5m': {
    tf: '5m',
    template: null,
    layers: kinds('vwap', 'volume_profile', 'delta', 'footprint', 'big_trades'),
    baseline: 'load-baseline.big-trades-5m.json',
  },
  'live-desk-5m': {
    tf: '5m',
    template: null,
    layers: [
      { kind: 'vwap' },
      {
        kind: 'volume_profile',
        params: { inputs: { period: 'composite', compositePeriod: 'session', length: 5 } },
      },
      { kind: 'footprint', params: { inputs: { ratio: 3 } } },
      { kind: 'big_trades' },
      { kind: 'delta' },
    ],
    baseline: 'load-baseline.live-desk-5m.json',
    vpLabel: 'VP 5 days',
    quirks: { minutesToday: 'silent', replyStop: 10_000 },
  },
  'composite-5m': {
    tf: '5m',
    template: null,
    layers: [
      {
        kind: 'volume_profile',
        params: { inputs: { period: 'composite', compositePeriod: 'session', length: 5 } },
      },
    ],
    baseline: 'load-baseline.composite-5m.json',
    vpLabel: 'VP 5 days',
  },
  'rollover-5m': {
    tf: '5m',
    template: null,
    layers: kinds('vwap', 'volume_profile', 'delta', 'footprint', 'big_trades'),
    baseline: 'load-baseline.rollover-5m.json',
    now: '2026-12-10T23:04:30Z',
    quirks: { minutesToday: 'silent', replyStop: 10_000 },
  },
} as const satisfies Record<string, Scene>;
type SceneName = keyof typeof SCENES;

const { values: args } = parseArgs({
  options: {
    setup: { type: 'string', default: 'order-flow' },
    runs: { type: 'string', default: '3' },
    tf: { type: 'string' },
    fill: { type: 'string', default: '8' },
    timeout: { type: 'string', default: '300' },
    scenes: { type: 'string', default: 'cold,warm' },
    calls: { type: 'boolean' },
    log: { type: 'string' },
    shots: { type: 'string' },
    save: { type: 'boolean' },
    json: { type: 'boolean' },
    trace: { type: 'boolean' },
    'open-after': { type: 'string', default: '60' },
    feed: { type: 'string' },
    'switch-from': { type: 'string' },
    'switch-after': { type: 'string', default: '11' },
    instrument: { type: 'string', default: 'NQ' },
    now: { type: 'string' },
    'clock-runs': { type: 'boolean', default: false },
    'minutes-today': { type: 'string' },
  },
});

if (!(args.setup in SCENES)) {
  console.error(`[bench] --setup is one of ${Object.keys(SCENES).join(', ')}`);
  process.exit(2);
}
const scene: Scene = SCENES[args.setup as SceneName];

const repo = resolve(import.meta.dirname, '../../..');
const uiDir = join(repo, 'apps/desktop/dist');
const baselinePath = join(repo, 'apps/desktop/bench', scene.baseline);

// One live Rithmic connection (Apex, NQ, 9 Dec 2026, #620) answers a history request after about 0.16 s, then streams
// about 15,000 prints a second, one request at a time.
const MEASURED_FEED = { requestMs: 160, printsPerSecond: 15_000 };
const LIVE_FEED = args.feed
  ? (([requestMs, printsPerSecond]) => ({ requestMs: Number(requestMs), printsPerSecond: Number(printsPerSecond) }))(
      args.feed.split(':'),
    )
  : MEASURED_FEED;
const DAY_BEFORE = '2026-10-01T17:30:00-04:00';
interface Quirks {
  minutesToday?: 'silent' | 'refused';
  replyStop?: number;
}
const LOGIN = { system: 'Tessera Test', gateway: 'Chicago Area', user: 'trader', password: 'demo' };
const TILE = { layoutId: 'default', tileId: 'chart-1' };

const QUIET_MS = 3_000;
const POLL_MS = 100;

const ALL_STUDIES = [
  { key: 'bars', label: 'bars', kind: null },
  { key: 'footprint', label: 'footprint', kind: 'footprint' },
  { key: 'vp', label: scene.vpLabel ?? 'VP day', kind: 'volume_profile' },
  { key: 'cvd', label: 'Delta/CVD', kind: 'delta' },
  { key: 'vwap', label: 'VWAP', kind: 'vwap' },
  { key: 'bigTrades', label: 'big trades', kind: 'big_trades' },
] as const;
type StudyKey = (typeof ALL_STUDIES)[number]['key'];
const TEMPLATE_KINDS: Record<string, readonly string[]> = {
  'Order flow': ['footprint', 'volume_profile', 'big_trades', 'delta'],
};
const sceneKinds: readonly string[] = scene.template
  ? (TEMPLATE_KINDS[scene.template] ?? [])
  : scene.layers.map((l) => l.kind);
const STUDIES = ALL_STUDIES.filter((s) => s.kind === null || sceneKinds.includes(s.kind));
type Mode = 'cold' | 'reload' | 'warm' | 'next-day' | 'added' | 'busy' | 'sign-in';
const MODES = (['cold', 'reload', 'warm', 'next-day', 'added', 'busy', 'sign-in'] as const).filter((m) =>
  args.scenes.split(',').includes(m),
);
if (MODES.length === 0 || ((MODES.includes('warm') || MODES.includes('reload')) && !MODES.includes('cold'))) {
  console.error(
    '[bench] --scenes lists cold, reload, warm, next-day, added, busy or sign-in; reload and warm need cold',
  );
  process.exit(2);
}
const OPEN_AFTER_MS = Number(args['open-after']) * 1000;
const SWITCH_FROM = args['switch-from'] ?? null;
const INSTRUMENT = args.instrument;
const SWITCH_AFTER_MS = Number(args['switch-after']) * 1000;
if (MODES.includes('busy') && Number(args.fill) === 0) {
  console.error('[bench] the busy scene opens the desk while a history fill runs: --fill must be above 0');
  process.exit(2);
}
const ADD_QUIET_MS = 1_500;
const BUSY_AFTER_MS = 15_000;

interface Timing {
  drawn: number | null;
  whole?: number | null;
  settled: number | null;
  refines: number;
}
type Sheet = Partial<Record<Mode, Partial<Record<StudyKey, Timing>>>>;

interface Call {
  name: string;
  at: number;
  ms: number | null;
}

interface Fill {
  days: number;
  saved: number;
  prints: number;
}

interface Run {
  sheet: Sheet;
  fills: Partial<Record<Mode, Fill>>;
  calls: Partial<Record<Mode, Call[]>>;
  ends: Partial<Record<Mode, End>>;
}

interface Baseline {
  commit: string;
  date: string;
  setup: Setup;
  sheet: Sheet;
}

interface Setup {
  instrument: string;
  tf: string;
  template?: string;
  layers?: readonly (string | SceneLayer)[];
  feed: typeof LIVE_FEED;
  now?: string;
  quirks?: Quirks;
  fillDays: number;
  runs: number;
  timeoutS: number;
}

function quirksOf(scene: Quirks | undefined, minutesToday: string | undefined): { quirks?: Quirks } {
  if (minutesToday === undefined) return scene ? { quirks: scene } : {};
  if (!['served', 'silent', 'refused'].includes(minutesToday)) {
    console.error('[bench] --minutes-today is served, silent or refused');
    process.exit(2);
  }
  const { minutesToday: _, ...rest } = scene ?? {};
  const quirks: Quirks = minutesToday === 'served' ? rest : { ...rest, minutesToday: minutesToday as 'silent' };
  return Object.keys(quirks).length > 0 ? { quirks } : {};
}

const setup: Setup = {
  instrument: INSTRUMENT,
  tf: args.tf ?? scene.tf,
  ...(scene.template ? { template: scene.template } : { layers: scene.layers.map((l) => (l.params ? l : l.kind)) }),
  feed: LIVE_FEED,
  ...(args.now ? { now: args.now } : 'now' in scene ? { now: scene.now } : {}),
  ...quirksOf('quirks' in scene ? scene.quirks : undefined, args['minutes-today']),
  fillDays: Number(args.fill),
  runs: Number(args.runs),
  timeoutS: Number(args.timeout),
};

if (!existsSync(join(uiDir, 'index.html'))) {
  console.error(`[bench] no built UI at ${uiDir}: run \`bun run build\` (bun run bench:load does it first).`);
  process.exit(2);
}
const bin = resolveRuntimeBinary(repo, { quiet: true, target: TEST_RUNTIME, release: true }).path;

class Sim {
  readonly origin: string;
  readonly ticket: string;
  private readonly token: string;
  private readonly child: ChildProcess;

  private constructor(child: ChildProcess, ready: { port: number; token: string; ticket: string }) {
    this.child = child;
    this.origin = `http://127.0.0.1:${String(ready.port)}`;
    this.token = ready.token;
    this.ticket = ready.ticket;
  }

  static async start(dataDir: string, log: string | null, now?: string): Promise<Sim> {
    const child = spawn(bin, ['serve', '--port', '0', '--ui-dir', uiDir, '--data-dir', dataDir, '--launch-tickets'], {
      stdio: ['pipe', 'pipe', log ? openSync(log, 'a') : 'ignore'],
      env: {
        ...process.env,
        TESSERA_TEST_MARKET: 'rithmic',
        ...(args['clock-runs'] ? { TESSERA_TEST_CLOCK: 'running' } : {}),
        TESSERA_TEST_HISTORY_MS: String(LIVE_FEED.requestMs),
        TESSERA_TEST_PRINTS_PER_SECOND: String(LIVE_FEED.printsPerSecond),
        ...((now ?? setup.now) ? { TESSERA_TEST_NOW: now ?? setup.now } : {}),
        ...(setup.quirks?.minutesToday ? { TESSERA_TEST_MINUTES_TODAY: setup.quirks.minutesToday } : {}),
        ...(setup.quirks?.replyStop ? { TESSERA_TEST_REPLY_STOP: String(setup.quirks.replyStop) } : {}),
      },
    });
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
    return new Sim(child, ready);
  }

  async tool<T>(name: string, input: unknown): Promise<T> {
    const ws = new WebSocket(`${this.origin.replace(/^http/, 'ws')}/ws`);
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
        client: { name: 'bench-load', version: '0', platform: 'node' },
        protocolVersion: 1,
        token: this.token,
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

  async stop(): Promise<void> {
    if (this.child.exitCode !== null) return;
    const exited = new Promise((done) => this.child.once('exit', done));
    askRuntimeToExit(this.child);
    const kill = setTimeout(() => this.child.kill('SIGKILL'), 10_000);
    await exited;
    clearTimeout(kill);
  }
}

interface PullSummary {
  id: string;
  progress: { days: number; saved: number; alreadySaved: number; prints: number };
}

interface ChartModel {
  charts: Record<string, { layers: { id: string; kind: string }[] }>;
}

function tradeDatesBefore(last: string, count: number, skip: number): { from: string; to: string } {
  const dates: string[] = [];
  const d = new Date(`${last}T12:00:00Z`);
  while (dates.length < skip + count) {
    const day = d.getUTCDay();
    if (day !== 0 && day !== 6) dates.push(d.toISOString().slice(0, 10));
    d.setUTCDate(d.getUTCDate() - 1);
  }
  const range = dates.slice(skip);
  return { from: range.at(-1)!, to: range[0]! };
}

async function chartLayers(sim: Sim): Promise<Map<string, string>> {
  const layout = await sim.tool<ChartModel>('layout.get', { layoutId: TILE.layoutId });
  return new Map((layout.charts[TILE.tileId]?.layers ?? []).map((l) => [`model:${l.id}`, l.kind] as const));
}

async function today(sim: Sim): Promise<string> {
  const around = await sim.tool<{ sessions: { tradeDate: string }[] }>('market.get_sessions', {
    instrument: INSTRUMENT,
  });
  const [, current] = around.sessions;
  if (!current) throw new Error('[bench] market.get_sessions gave no current trade date');
  return current.tradeDate;
}

async function fillRunning(sim: Sim, id: string): Promise<boolean> {
  const p = (await sim.tool<{ pulls: (PullSummary & { current: unknown })[] }>('market.list_pulls', { id })).pulls[0];
  return Boolean(p?.current);
}

async function openChart(sim: Sim, mode: Mode): Promise<{ layerKinds: Map<string, string>; fill: string | null }> {
  if (mode === 'reload') return { layerKinds: await chartLayers(sim), fill: null };
  await sim.tool('connections.add_rithmic', LOGIN);
  const savedWorkspace = mode === 'warm' || mode === 'next-day';
  if (!savedWorkspace) {
    await sim.tool('chart.set_symbol', { ...TILE, instrument: INSTRUMENT });
    await sim.tool('chart.set_timeframe', { ...TILE, tf: SWITCH_FROM ?? setup.tf });
    if (mode !== 'added') {
      if (setup.template) await sim.tool('chart.apply_template', { ...TILE, template: setup.template });
      for (const l of setup.template ? [] : scene.layers) await sim.tool('chart.add_layer', { ...TILE, ...l });
    }
    await sim.tool('workspace.save', { layoutId: TILE.layoutId });
  }
  const layerKinds = await chartLayers(sim);
  let fill: string | null = null;
  if (setup.fillDays > 0) {
    const skip = mode === 'warm' ? 1 + setup.fillDays : 1;
    const range = tradeDatesBefore(await today(sim), setup.fillDays, skip);
    const pull = await sim.tool<PullSummary>('market.pull_trades', {
      instrument: INSTRUMENT,
      ...range,
      scope: 'session',
    });
    fill = pull.id;
    if (mode === 'busy') {
      await new Promise((done) => setTimeout(done, BUSY_AFTER_MS));
      if (!(await fillRunning(sim, fill)))
        throw new Error('[bench] busy: the history fill was not running when the desk opened');
    }
  }
  if (mode === 'sign-in') await new Promise((done) => setTimeout(done, OPEN_AFTER_MS));
  return { layerKinds, fill };
}

interface WireTrade {
  t: number;
  size: number;
  price: number;
  side: string;
  tier: string | null;
  outcome: { kind: string } | null;
}

interface BigTradesAnswer {
  count: number;
  tiers: Record<string, number>;
  buyVolume: number;
  sellVolume: number;
  orders: number;
  filling: boolean;
  tiersFilling: boolean;
  rule: { cuts: unknown };
  trades: WireTrade[];
}

interface DayEnd {
  tradeDate: string;
  count: number;
  tiers: Record<string, number>;
  buyVolume: number;
  sellVolume: number;
  orders: number;
  cuts: unknown;
  settled: boolean;
  digest: string;
}

interface StudyEnd {
  tradeDate: string;
  volume: number;
  delta: number;
  poc: number | null;
  vah: number | null;
  val: number | null;
  bars: number;
  barVolume: number;
  barDelta: number;
  digest: string;
}

interface End {
  bigTrades: DayEnd[];
  studies: StudyEnd[];
}

const digestOf = (value: unknown) => createHash('sha256').update(JSON.stringify(value)).digest('hex').slice(0, 16);

interface ProfileEnd {
  profiles: {
    volume: number;
    delta: number;
    poc: number | null;
    vah: number | null;
    val: number | null;
    rows: unknown[];
  }[];
}

interface FootprintEnd {
  bars: { t: number; volume: number; delta: number; cells: unknown[] }[];
}

async function studyEnd(sim: Sim, s: { tradeDate: string; open: number; close: number }): Promise<StudyEnd> {
  const profile = await sim.tool<ProfileEnd>('market.get_volume_profile', {
    instrument: INSTRUMENT,
    from: s.open,
    to: s.close,
    rowTicks: 1,
    maxRows: 500,
  });
  const footprint = await sim.tool<FootprintEnd>('market.get_footprint', {
    instrument: INSTRUMENT,
    tf: '15m',
    from: s.open,
    to: s.close,
    rowTicks: 4,
    limit: 200,
  });
  const p = profile.profiles[0];
  return {
    tradeDate: s.tradeDate,
    volume: p?.volume ?? 0,
    delta: p?.delta ?? 0,
    poc: p?.poc ?? null,
    vah: p?.vah ?? null,
    val: p?.val ?? null,
    bars: footprint.bars.length,
    barVolume: footprint.bars.reduce((sum, b) => sum + b.volume, 0),
    barDelta: footprint.bars.reduce((sum, b) => sum + b.delta, 0),
    digest: digestOf([p?.rows ?? [], footprint.bars.map((b) => [b.t, b.cells])]),
  };
}

async function endState(sim: Sim): Promise<End> {
  const around = await sim.tool<{ sessions: { tradeDate: string; open: number; close: number }[] }>(
    'market.get_sessions',
    { instrument: INSTRUMENT },
  );
  const bigTrades: DayEnd[] = [];
  const studies: StudyEnd[] = [];
  for (const s of around.sessions.slice(0, 2)) {
    studies.push(await studyEnd(sim, s));
    const out = await sim.tool<BigTradesAnswer>('market.get_big_trades', {
      instrument: INSTRUMENT,
      from: s.open,
      to: s.close,
      limit: 5000,
    });
    const rows = out.trades.map((t) => [t.t, t.size, t.price, t.side, t.tier, t.outcome?.kind ?? null]);
    bigTrades.push({
      tradeDate: s.tradeDate,
      count: out.count,
      tiers: out.tiers,
      buyVolume: out.buyVolume,
      sellVolume: out.sellVolume,
      orders: out.orders,
      cuts: out.rule.cuts,
      settled: !out.filling && !out.tiersFilling,
      digest: digestOf(rows),
    });
  }
  return { bigTrades, studies };
}

async function fillState(sim: Sim, id: string | null): Promise<Fill> {
  const p = id ? (await sim.tool<{ pulls: PullSummary[] }>('market.list_pulls', { id })).pulls[0] : undefined;
  return p
    ? { days: p.progress.days, saved: p.progress.saved + p.progress.alreadySaved, prints: p.progress.prints }
    : { days: 0, saved: 0, prints: 0 };
}

class Watch {
  private chart: number | null = null;
  private readonly furniture = new Map<string, number>();
  private readonly last = new Map<StudyKey, { print: string; data: number }>();
  private readonly loading = new Map<StudyKey, boolean>();
  readonly timings = Object.fromEntries(
    ALL_STUDIES.map((s) => [s.key, { drawn: null, whole: null, settled: null, refines: 0 }]),
  ) as Record<StudyKey, Timing>;
  lastChange = 0;
  barsSeen = false;
  private layerKinds: Map<string, string>;

  constructor(layerKinds: Map<string, string>) {
    this.layerKinds = layerKinds;
  }

  see(layerKinds: Map<string, string>): void {
    this.layerKinds = layerKinds;
  }

  done(key: StudyKey): boolean {
    return this.timings[key].drawn !== null && this.loading.get(key) === false;
  }

  take(frame: PaintFrame): void {
    if (frame.bars.count > 0 && !this.barsSeen) {
      this.barsSeen = true;
      this.lastChange = frame.at;
    }
    if (this.chart === null && frame.layers.some((l) => this.studyOf(l.id) !== null)) this.chart = frame.chart;
    if (frame.chart !== this.chart) return;
    if (frame.bars.count > 0) {
      this.saw(
        'bars',
        frame.at,
        `${String(frame.bars.count)}|${String(frame.bars.first)}|${String(frame.bars.last)}`,
        0,
      );
      this.loading.set('bars', false);
      this.timings.bars.whole ??= this.timings.bars.drawn;
    }
    const byStudy = new Map<StudyKey, { ops: number; print: string; data: number; loading: boolean; notice: string }>();
    for (const l of frame.layers) {
      const key = this.studyOf(l.id);
      if (!key) continue;
      if (frame.bars.count === 0) this.furniture.set(l.id, Math.max(this.furniture.get(l.id) ?? 0, l.ops));
      const drew = l.ops > (this.furniture.get(l.id) ?? 0) && (this.furniture.has(l.id) || l.data > 0);
      const s = byStudy.get(key) ?? { ops: 0, print: '', data: 0, loading: false, notice: '' };
      byStudy.set(key, {
        ops: s.ops + (drew ? l.ops : 0),
        print: `${s.print}${l.id}:${drew ? String(l.print) : '-'};`,
        data: s.data + l.data,
        loading: s.loading || l.reading || (l.notice?.startsWith('Loading') ?? false),
        notice: s.notice || (l.notice ?? (l.reading ? 'reading' : '')),
      });
    }
    for (const [key, s] of byStudy) {
      this.loading.set(key, s.loading);
      if (s.ops > 0) this.saw(key, frame.at, s.print, s.data);
      const t = this.timings[key];
      if (t.drawn !== null && !s.loading) t.whole ??= frame.at;
      this.trace(key, frame.at, s.notice);
    }
  }

  settled(): boolean {
    return STUDIES.every((s) => this.done(s.key));
  }

  finish(since: Partial<Record<StudyKey, number>> = {}): Partial<Record<StudyKey, Timing>> {
    const out: Partial<Record<StudyKey, Timing>> = {};
    for (const s of STUDIES) {
      if (s.kind === null && Object.keys(since).length > 0) continue;
      const t = this.timings[s.key];
      const from = since[s.key] ?? 0;
      out[s.key] = {
        drawn: t.drawn === null ? null : t.drawn - from,
        whole: t.whole === null || t.whole === undefined ? null : t.whole - from,
        settled: t.settled === null || this.loading.get(s.key) !== false ? null : t.settled - from,
        refines: t.refines,
      };
    }
    return out;
  }

  private readonly traced = new Map<StudyKey, string>();

  private trace(key: StudyKey, at: number, notice: string): void {
    if (!args.trace) return;
    const t = this.timings[key];
    const state = `${t.drawn === null ? 'not drawn' : `drawn, ${String(t.refines)} refines`}${notice ? ` · ${notice}` : ''}`;
    if (this.traced.get(key) === state) return;
    this.traced.set(key, state);
    console.info(`[trace] ${(at / 1000).toFixed(1).padStart(7)} s  ${key.padEnd(10)} ${state}`);
  }

  private saw(key: StudyKey, at: number, print: string, data: number): void {
    const before = this.last.get(key);
    if (before?.print === print) return;
    const t = this.timings[key];
    if (before && key !== 'bars' && before.data === data) return;
    this.last.set(key, { print, data });
    if (t.drawn === null) t.drawn = at;
    else t.refines++;
    t.settled = at;
    this.lastChange = at;
  }

  private studyOf(layerId: string): StudyKey | null {
    const model = layerId.split(':').slice(0, 2).join(':');
    const kind = this.layerKinds.get(model);
    return ALL_STUDIES.find((s) => s.kind !== null && s.kind === kind)?.key ?? null;
  }
}

function recordFramesAndCalls(): void {
  const frames: unknown[] = [];
  const calls: { name: string; at: number; ms: number | null }[] = [];
  Object.assign(window, { __benchFrames: frames, __benchCalls: calls });
  globalThis.__TESSERA_PAINT_HOOK__ = (f) => frames.push(f);
  const open = new WeakMap<WebSocket, Map<unknown, { name: string; at: number; ms: number | null }>>();
  const send = Object.getOwnPropertyDescriptor(WebSocket.prototype, 'send')!.value as WebSocket['send'];
  WebSocket.prototype.send = function (this: WebSocket, data: Parameters<WebSocket['send']>[0]) {
    let waiting = open.get(this);
    if (!waiting) {
      const mine = new Map<unknown, { name: string; at: number; ms: number | null }>();
      waiting = mine;
      open.set(this, mine);
      this.addEventListener('message', (e: MessageEvent) => {
        if (typeof e.data !== 'string' || !e.data.includes('"id"')) return;
        try {
          const m = JSON.parse(e.data) as { id?: unknown } | { id?: unknown }[];
          for (const r of Array.isArray(m) ? m : [m]) {
            const c = mine.get(r.id);
            if (!c) continue;
            c.ms = performance.now() - c.at;
            mine.delete(r.id);
          }
        } catch {
          return;
        }
      });
    }
    if (typeof data === 'string' && data.includes('tools.invoke')) {
      try {
        const m = JSON.parse(data) as
          | { id?: unknown; method?: string; params?: { name?: string } }
          | { id?: unknown; method?: string; params?: { name?: string } }[];
        for (const r of Array.isArray(m) ? m : [m]) {
          if (r.method !== 'tools.invoke' || r.id === undefined) continue;
          const c = { name: r.params?.name ?? '?', at: performance.now(), ms: null };
          calls.push(c);
          waiting.set(r.id, c);
        }
      } catch {
        return send.call(this, data);
      }
    }
    return send.call(this, data);
  };
}

async function measure(
  browser: Browser,
  sim: Sim,
  mode: Mode,
  run: number,
  opened: Page | null = null,
  label: string = mode,
): Promise<{ timings: Partial<Record<StudyKey, Timing>>; fill: Fill; calls: Call[]; end: End; page: Page }> {
  const { layerKinds, fill } = await openChart(sim, mode);
  const page = opened ?? (await newPage(browser));
  const watch = new Watch(layerKinds);
  const drain = async (p: Page) => {
    const frames = await p.evaluate(() =>
      (window as unknown as { __benchFrames: PaintFrame[] }).__benchFrames.splice(0),
    );
    for (const f of frames) watch.take(f);
    return p.evaluate(() => performance.now());
  };
  if (opened) await page.reload();
  else await page.goto(`${sim.origin}/#ticket=${sim.ticket}`);
  if (SWITCH_FROM && mode !== 'reload' && mode !== 'warm')
    setTimeout(() => void sim.tool('chart.set_timeframe', { ...TILE, tf: setup.tf }), SWITCH_AFTER_MS);
  const limit = setup.timeoutS * 1000;
  const added: Partial<Record<StudyKey, number>> = {};
  const until = async (done: (now: number) => boolean, cap: number) => {
    for (;;) {
      const now = await drain(page);
      if (done(now) || now >= cap) return now;
      await page.waitForTimeout(POLL_MS);
    }
  };
  if (mode === 'added') {
    const opened = await until((now) => watch.barsSeen && now - watch.lastChange >= QUIET_MS, limit);
    for (const kind of sceneKinds) {
      const key = ALL_STUDIES.find((s) => s.kind === kind)!.key;
      const at = await page.evaluate(() => performance.now());
      added[key] = at;
      await sim.tool('chart.add_layer', { ...TILE, ...(scene.layers.find((l) => l.kind === kind) ?? { kind }) });
      watch.see(await chartLayers(sim));
      await until((now) => watch.timings[key].drawn !== null && now - watch.lastChange >= ADD_QUIET_MS, at + limit);
    }
    await until((now) => watch.settled() && now - watch.lastChange >= QUIET_MS, opened + limit);
  } else {
    await until((now) => watch.settled() && now - watch.lastChange >= QUIET_MS, limit);
  }
  if (args.shots) {
    mkdirSync(args.shots, { recursive: true });
    await page.screenshot({ path: join(args.shots, `run${String(run + 1)}-${label}.png`) });
  }
  const calls = await page.evaluate(() => (window as unknown as { __benchCalls: Call[] }).__benchCalls);
  const filled = await fillState(sim, fill);
  const end = await endState(sim);
  return { timings: watch.finish(added), fill: filled, calls, end, page };
}

async function newPage(browser: Browser): Promise<Page> {
  const context = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  await context.addInitScript(recordFramesAndCalls);
  const page = await context.newPage();
  page.on('pageerror', (e) => console.error('[bench] page error:', e.message));
  return page;
}

async function oneRun(browser: Browser, run: number): Promise<Run> {
  const sheet: Sheet = {};
  const fills: Run['fills'] = {};
  const calls: Run['calls'] = {};
  const ends: Run['ends'] = {};
  let dataDir = '';
  let sim: Sim | null = null;
  let page: Page | null = null;
  const closePage = async () => {
    await page?.context().close();
    page = null;
  };
  const logOf = (mode: string) => (args.log ? `${args.log}.run${String(run + 1)}-${mode}.log` : null);
  const fresh = () => {
    if (dataDir) rmSync(dataDir, { recursive: true, force: true });
    dataDir = mkdtempSync(join(tmpdir(), 'tessera-bench-load-'));
  };
  try {
    for (const mode of MODES) {
      if (mode !== 'reload') {
        await closePage();
        await sim?.stop();
        sim = null;
      }
      if (mode !== 'warm' && mode !== 'reload') fresh();
      if (mode === 'next-day') {
        const before = await Sim.start(dataDir, logOf('day-before'), DAY_BEFORE);
        try {
          await (await measure(browser, before, 'cold', run, null, 'day-before')).page.context().close();
        } finally {
          await before.stop();
        }
      }
      sim ??= await Sim.start(dataDir, logOf(mode));
      const m = await measure(browser, sim, mode, run, mode === 'reload' ? page : null);
      page = m.page;
      sheet[mode] = m.timings;
      fills[mode] = m.fill;
      calls[mode] = m.calls;
      ends[mode] = m.end;
    }
  } finally {
    await closePage();
    await sim?.stop();
    if (dataDir) rmSync(dataDir, { recursive: true, force: true });
  }
  return { sheet, fills, calls, ends };
}

function median(xs: readonly (number | null)[]): number | null {
  if (xs.some((x) => x === null)) return null;
  const s = (xs as number[]).toSorted((a, b) => a - b);
  return s.length === 0 ? null : Math.round(s[s.length >> 1]!);
}

function medianSheet(runs: readonly Run[]): Sheet {
  const out: Sheet = {};
  for (const mode of MODES) {
    const row: Partial<Record<StudyKey, Timing>> = {};
    for (const s of STUDIES) {
      if (runs.every((r) => r.sheet[mode]?.[s.key] === undefined)) continue;
      const ts = runs.map((r) => r.sheet[mode]?.[s.key] ?? { drawn: null, whole: null, settled: null, refines: 0 });
      row[s.key] = {
        drawn: median(ts.map((t) => t.drawn)),
        whole: median(ts.map((t) => t.whole ?? null)),
        settled: median(ts.map((t) => t.settled)),
        refines: median(ts.map((t) => t.refines)) ?? 0,
      };
    }
    out[mode] = row;
  }
  return out;
}

function reportCalls(runs: readonly Run[]): void {
  const SLOW_MS = 1_000;
  for (const mode of MODES) {
    const calls = runs[0]?.calls[mode] ?? [];
    const end = Math.max(0, ...calls.map((c) => c.at + (c.ms ?? 0)));
    const byTool = new Map<string, { count: number; slow: number; ms: number[]; open: number }>();
    for (const c of calls) {
      const t = byTool.get(c.name) ?? { count: 0, slow: 0, ms: [], open: 0 };
      t.count++;
      if (c.ms === null) t.open++;
      else {
        t.ms.push(c.ms);
        if (c.ms >= SLOW_MS) t.slow++;
      }
      byTool.set(c.name, t);
    }
    const rows = [...byTool]
      .map(([name, t]) => ({ name, ...t, max: Math.max(0, ...t.ms), median: median(t.ms) ?? 0 }))
      .filter((t) => t.slow > 0 || t.open > 0)
      .sort((a, b) => b.max - a.max);
    console.info(
      `\n${mode}: ${String(calls.length)} tool calls from the desk, ${String(calls.filter((c) => (c.ms ?? Infinity) >= SLOW_MS).length)} took 1 s or more (run 1)`,
    );
    for (const r of rows)
      console.info(
        `  ${r.name.padEnd(34)} ${String(r.count).padStart(4)} calls  ${String(r.slow).padStart(3)} slow  median ${(r.median / 1000).toFixed(1).padStart(5)} s  max ${(r.max / 1000).toFixed(1).padStart(5)} s${r.open ? `  ${String(r.open)} unanswered at ${(end / 1000).toFixed(0)} s` : ''}`,
      );
  }
}

function seconds(ms: number | null): string {
  return ms === null ? `>${String(setup.timeoutS)}` : (ms / 1000).toFixed(1);
}

function delta(now: number | null, before: number | null): string {
  if (now === null || before === null) return now === before ? '' : now === null ? 'worse' : 'better';
  const d = (now - before) / 1000;
  return Math.abs(d) < 0.05 ? '=' : `${d > 0 ? '+' : '−'}${Math.abs(d).toFixed(1)}`;
}

function report(sheet: Sheet, runs: readonly Run[], baseline: Baseline | null): void {
  const feed = `${(LIVE_FEED.requestMs / 1000).toFixed(2)} s a request, ${LIVE_FEED.printsPerSecond.toLocaleString('en-US')} prints/s`;
  const studies =
    setup.template ??
    scene.layers.map((l) => (l.params ? `${l.kind} ${JSON.stringify(l.params.inputs)}` : l.kind)).join(', ');
  console.info(
    `chart load: ${INSTRUMENT} ${setup.tf} with ${studies} on the default desk, sim on the fake Rithmic login ` +
      `at the live pace (${feed}), ${String(setup.fillDays)} days of history filling, median of ${String(runs.length)}`,
  );
  if (setup.now) console.info(`the clock stands at ${setup.now}`);
  if (setup.quirks?.minutesToday)
    console.info(
      `the feed leaves the volume-profile minutes of the trade date in progress ${setup.quirks.minutesToday}`,
    );
  if (setup.quirks?.replyStop)
    console.info(`the feed stops each tick reply at ${setup.quirks.replyStop.toLocaleString('en-US')} prints`);
  console.info(
    'seconds from opening the app to each study drawn (its first picture, partial or not), whole (its first picture of every session it reads, not loading) and settled (its last refine, done loading);',
  );
  console.info(
    'cold: an empty data directory; reload: the app opened again on the same runtime; warm: the runtime restarted on the same directory',
  );
  if (MODES.includes('next-day'))
    console.info(
      'next-day: a fresh directory where the desk was open the day before until it settled, the runtime restarted on the next day',
    );
  if (MODES.includes('busy'))
    console.info(
      `busy: an empty data directory, the desk opened ${String(BUSY_AFTER_MS / 1000)} s after the history fill started, while it streams`,
    );
  if (MODES.includes('sign-in'))
    console.info(
      `sign-in: an empty data directory, signed in and the desk saved, the app opened ${String(OPEN_AFTER_MS / 1000)} s later`,
    );
  if (MODES.includes('added'))
    console.info(
      'added: an empty data directory, the chart open with bars only, then each study added in turn once the one before drew; seconds from its add',
    );
  const pad = (s: string, n: number) => s.padStart(n);
  const head = (base: boolean) => MODES.map((m) => m.padEnd(base ? 47 : 31)).join('  ');
  const sub = (base: boolean) =>
    MODES.map(() =>
      base
        ? `${pad('drawn', 7)}${pad('Δ', 6)}${pad('whole', 7)}${pad('Δ', 6)}${pad('settled', 9)}${pad('Δ', 6)}${pad('refines', 8)}`
        : `${pad('drawn', 7)}${pad('whole', 7)}${pad('settled', 9)}${pad('refines', 8)}`,
    ).join('  ');
  const b = baseline?.sheet ?? null;
  console.info(`\n${''.padEnd(12)}${head(b !== null)}`);
  console.info(`${''.padEnd(12)}${sub(b !== null)}`);
  for (const s of STUDIES) {
    const cells = MODES.map((m) => {
      const t = sheet[m]?.[s.key];
      const was = b?.[m]?.[s.key];
      if (!t) return ''.padEnd(was ? 47 : 31);
      return was
        ? `${pad(seconds(t.drawn), 7)}${pad(delta(t.drawn, was.drawn), 6)}${pad(seconds(t.whole ?? null), 7)}${pad(delta(t.whole ?? null, was.whole ?? null), 6)}${pad(seconds(t.settled), 9)}${pad(delta(t.settled, was.settled), 6)}${pad(String(t.refines), 8)}`
        : `${pad(seconds(t.drawn), 7)}${pad(seconds(t.whole ?? null), 7)}${pad(seconds(t.settled), 9)}${pad(String(t.refines), 8)}`;
    });
    console.info(`${s.label.padEnd(12)}${cells.join('  ')}`);
  }
  const fills = MODES.map((m) => {
    const f = runs[0]!.fills[m] ?? { saved: 0, days: 0, prints: 0 };
    return `${m} ${String(f.saved)} of ${String(f.days)} days saved (${f.prints.toLocaleString('en-US')} prints fetched)`;
  });
  console.info(`\nhistory fill when each measure ended (run 1): ${fills.join(', ')}`);
  for (const m of MODES)
    runs.forEach((r, i) => {
      const end = r.ends[m];
      if (!end) return;
      const days = end.bigTrades.map(
        (d) =>
          `${d.tradeDate} ${String(d.count)} big (${Object.entries(d.tiers)
            .map(([k, n]) => `${k} ${String(n)}`)
            .join(', ')}) of ${String(d.orders)} orders, ${d.settled ? 'settled' : 'still filling'} #${d.digest}`,
      );
      const studies = end.studies.map(
        (d) =>
          `${d.tradeDate} profile ${String(d.volume)} (delta ${String(d.delta)}, POC ${String(d.poc)}, VA ${String(d.val)}–${String(d.vah)}), ${String(d.bars)} footprint bars of ${String(d.barVolume)} (delta ${String(d.barDelta)}) #${d.digest}`,
      );
      console.info(`end of ${m} (run ${String(i + 1)}): big trades ${days.join('; ')}; studies ${studies.join('; ')}`);
    });
  if (baseline)
    console.info(
      `Δ: seconds against the baseline of ${baseline.commit} (${baseline.date}, apps/desktop/bench/load-baseline.json), + is slower`,
    );
}

function commit(): string {
  const r = spawnSync('git', ['-C', repo, 'rev-parse', '--short', 'HEAD'], { encoding: 'utf8' });
  return r.status === 0 ? r.stdout.trim() : 'unknown';
}

const baseline = existsSync(baselinePath) ? (JSON.parse(readFileSync(baselinePath, 'utf8')) as Baseline) : null;
const sameSetup = (a: Setup, b: Setup) => JSON.stringify({ ...a, runs: 0 }) === JSON.stringify({ ...b, runs: 0 });
const comparable = baseline && sameSetup(baseline.setup, setup) ? baseline : null;
const browser = await chromium.launch();
const runs: Run[] = [];
try {
  for (let i = 0; i < setup.runs; i++) {
    if (!args.json) console.info(`[bench] run ${String(i + 1)} of ${String(setup.runs)}`);
    runs.push(await oneRun(browser, i));
  }
} finally {
  await browser.close();
}
const sheet = medianSheet(runs);
if (args.json) console.info(JSON.stringify({ setup, sheet, runs }, null, 2));
else {
  report(sheet, runs, args.save ? null : comparable);
  if (args.calls) reportCalls(runs);
}
if (baseline && !comparable && !args.save)
  console.info('the committed baseline was measured with other settings: no Δ');
if (args.save) {
  const saved: Baseline = { commit: commit(), date: new Date().toISOString().slice(0, 10), setup, sheet };
  writeFileSync(baselinePath, `${JSON.stringify(saved, null, 2)}\n`);
  console.info(`saved the baseline to ${baselinePath}`);
}
