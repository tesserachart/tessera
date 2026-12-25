import type { ChartState, ContractSpecOutput } from '@tessera/protocol';
import { normalizeEpochMs } from '@tessera/protocol';
import { read } from '../app/store.ts';
import { runTool, toolCode } from '../app/tools.ts';
import { displaySymbol, isReplay } from '../market/instruments.ts';
import { layoutsStore, patchChart } from '../state/layouts.ts';
import { dateIn } from '../state/timeZone.ts';
import { deskContextOf, saveLayout } from './controller.ts';
import { deskToasts } from './dock/deskToasts.ts';

export type SpecAnswer = { kind: 'found'; out: ContractSpecOutput } | { kind: 'unknown' } | { kind: 'unsure' };

export type SpecOf = (instrument: string) => Promise<SpecAnswer>;

export interface Roll {
  tileId: string;
  from: string;
  to: string;
}

interface Month {
  year: number;
  month: number;
}

const MONTH_CODES = 'FGHJKMNQUVXZ';

const DATED_CONTRACT = /^([A-Z][A-Z0-9]{0,2})([FGHJKMNQUVXZ])(\d{1,2})$/;

const DECADE = 10;

function venueOf(instrument: string): string | null {
  const dot = instrument.indexOf('.');
  return dot < 0 ? null : instrument.slice(dot + 1);
}

function datedParts(instrument: string): { root: string; code: string; year: string } | null {
  const m = DATED_CONTRACT.exec(instrument.split('.')[0] ?? '');
  return m ? { root: m[1]!, code: m[2]!, year: m[3]! } : null;
}

function monthOfExpiry(expiry: string | null): Month | null {
  const m = /^(\d{4})-(\d{2})/.exec(expiry ?? '');
  return m ? { year: Number(m[1]), month: Number(m[2]) } : null;
}

function before(a: Month, b: Month): boolean {
  return a.year < b.year || (a.year === b.year && a.month < b.month);
}

export function codedMonth(instrument: string, near: number): Month | null {
  const parts = datedParts(instrument);
  if (!parts) return null;
  const month = MONTH_CODES.indexOf(parts.code) + 1;
  if (parts.year.length === 2) return { year: 2000 + Number(parts.year), month };
  const digit = Number(parts.year);
  const candidates = [-1, 0, 1].map((d) => near - (near % DECADE) + d * DECADE + digit);
  const year = candidates.reduce((best, y) => (Math.abs(y - near) < Math.abs(best - near) ? y : best));
  return { year, month };
}

export function hasExpired(spec: ContractSpecOutput['spec'], now: number): boolean {
  if (spec.lastTrade !== null) return normalizeEpochMs(spec.lastTrade) <= now;
  return spec.expiry !== null && spec.expiry < dateIn(now, spec.tz);
}

function undated(spec: ContractSpecOutput['spec']): boolean {
  return spec.lastTrade === null && spec.expiry === null;
}

export function hasEnded({ instrument, spec }: ContractSpecOutput, now: number): boolean {
  if (!undated(spec)) return hasExpired(spec, now);
  return !instrument.tradable && datedParts(instrument.id) !== null;
}

function stillTrading(out: ContractSpecOutput, now: number): boolean {
  if (undated(out.spec)) return datedParts(out.instrument.id) === null;
  return !hasExpired(out.spec, now);
}

function laterContract(
  front: ContractSpecOutput,
  charted: { root: string; venue: string | null; month: Month },
): boolean {
  const month = monthOfExpiry(front.spec.expiry);
  return (
    month !== null &&
    (front.spec.root ?? datedParts(front.instrument.id)?.root) === charted.root &&
    venueOf(front.instrument.id) === charted.venue &&
    before(charted.month, month)
  );
}

interface FrontAnswer {
  to: string | null;
  unsure: boolean;
}

async function endedOnSecondLook(instrument: string, now: number, specOf: SpecOf): Promise<FrontAnswer | null> {
  const again = await specOf(instrument);
  if (again.kind === 'unsure') return { to: null, unsure: true };
  return again.kind === 'found' && hasEnded(again.out, now) ? null : { to: null, unsure: false };
}

export async function frontMonthFor(instrument: string, now: number, specOf: SpecOf): Promise<FrontAnswer> {
  const none: FrontAnswer = { to: null, unsure: false };
  if (isReplay(instrument)) return none;
  const own = await specOf(instrument);
  if (own.kind === 'unsure') return { to: null, unsure: true };
  if (own.kind === 'found' && stillTrading(own.out, now)) return none;
  const root =
    own.kind === 'found' ? (own.out.spec.root ?? datedParts(instrument)?.root) : datedParts(instrument)?.root;
  if (!root) return none;
  const front = await specOf(root);
  if (front.kind === 'unsure') return { to: null, unsure: true };
  if (front.kind === 'unknown' || front.out.instrument.id === instrument) return none;
  if (hasExpired(front.out.spec, now)) return none;
  const frontMonth = monthOfExpiry(front.out.spec.expiry);
  const ownMonth = own.kind === 'found' ? monthOfExpiry(own.out.spec.expiry) : null;
  const month = ownMonth ?? (frontMonth ? codedMonth(instrument, frontMonth.year) : null);
  if (!month || !laterContract(front.out, { root, venue: venueOf(instrument), month })) return none;
  if (own.kind === 'found' && !hasEnded(own.out, now)) {
    const kept = await endedOnSecondLook(instrument, now, specOf);
    if (kept) return kept;
  }
  return { to: front.out.instrument.id, unsure: false };
}

export function rolledChart(c: ChartState, from: string, to: string): ChartState {
  if (c.instrument !== from) return c;
  const next: ChartState = {
    ...c,
    instrument: to,
    viewport: null,
    annotations: c.annotations.map((a) => (a.instrument === from ? { ...a, instrument: to } : a)),
  };
  if (c.drawings) next.drawings = c.drawings.map((d) => (d.instrument === from ? { ...d, instrument: to } : d));
  return next;
}

export interface RollNotice {
  key: string;
  title: string;
  detail: string;
}

export function rollNotices(layoutId: string, rolls: readonly Roll[]): RollNotice[] {
  const byMove = new Map<string, Roll[]>();
  for (const r of rolls) {
    const key = `${r.from}>${r.to}`;
    byMove.set(key, [...(byMove.get(key) ?? []), r]);
  }
  return [...byMove.values()].map((moved) => {
    const { from, to } = moved[0]!;
    const charts = moved.length === 1 ? 'Chart' : `${String(moved.length)} charts`;
    return {
      key: `expired-contract:${layoutId}:${from}`,
      title: `${displaySymbol(from)} expired`,
      detail: `${charts} moved to ${displaySymbol(to)}`,
    };
  });
}

async function askSpec(instrument: string): Promise<SpecAnswer> {
  try {
    return { kind: 'found', out: await runTool('market.get_contract_spec', { instrument }) };
  } catch (err) {
    return toolCode(err) === 'not_found' ? { kind: 'unknown' } : { kind: 'unsure' };
  }
}

export async function expiredRolls(
  charts: readonly Pick<ChartState, 'tileId' | 'instrument'>[],
  now: number,
  specOf: SpecOf,
): Promise<{ rolls: Roll[]; unsure: string[] }> {
  const instruments = [...new Set(charts.map((c) => c.instrument))];
  const answers = await Promise.all(instruments.map((i) => frontMonthFor(i, now, specOf)));
  const to = new Map(instruments.map((i, n) => [i, answers[n]!]));
  const rolls: Roll[] = [];
  const unsure: string[] = [];
  for (const c of charts) {
    const a = to.get(c.instrument)!;
    if (a.to) rolls.push({ tileId: c.tileId, from: c.instrument, to: a.to });
    else if (a.unsure) unsure.push(c.instrument);
  }
  return { rolls, unsure };
}

const settled = new Set<string>();
const checking = new Set<string>();

const ASK_AGAIN_MS = 5_000;
const ASKS = 12;

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

function unchecked(layoutId: string): ChartState[] {
  const charts = Object.values(read(layoutsStore).layouts[layoutId]?.charts ?? {});
  return charts.filter((c) => !settled.has(`${layoutId}|${c.tileId}|${c.instrument}`));
}

export async function moveExpiredCharts(
  layoutId: string,
  now: () => number,
  specOf: SpecOf = askSpec,
): Promise<Roll[]> {
  if (checking.has(layoutId)) return [];
  checking.add(layoutId);
  try {
    const moved: Roll[] = [];
    for (let ask = 0; ask < ASKS; ask++) {
      if (ask > 0) await sleep(ASK_AGAIN_MS);
      const charts = unchecked(layoutId);
      if (charts.length === 0) break;
      const { rolls, unsure } = await expiredRolls(charts, now(), specOf);
      for (const c of charts)
        if (!unsure.includes(c.instrument)) settled.add(`${layoutId}|${c.tileId}|${c.instrument}`);
      const applied = rolls.filter((r) => {
        const shown = read(layoutsStore).layouts[layoutId]?.charts[r.tileId];
        if (shown?.instrument !== r.from) return false;
        patchChart(layoutId, r.tileId, (c) => rolledChart(c, r.from, r.to));
        return true;
      });
      if (applied.length > 0) {
        for (const n of rollNotices(layoutId, applied)) deskToasts.push({ tone: 'info', ms: null, ...n });
        moved.push(...applied);
        await saveLayout(deskContextOf(layoutId));
      }
      if (unsure.length === 0) break;
    }
    return moved;
  } finally {
    checking.delete(layoutId);
  }
}

export function forgetExpiredChecks(): void {
  settled.clear();
}
