import type { ChartState, ContractSpecOutput, Drawing, Layout } from '@tessera/protocol';
import { afterEach, describe, expect, it } from 'vitest';
import { read, write } from '../src/app/store.ts';
import { defaultChartState, layoutsStore, putLayout } from '../src/state/layouts.ts';
import { deskToasts } from '../src/workspace/dock/deskToasts.ts';
import {
  codedMonth,
  expiredRolls,
  forgetExpiredChecks,
  frontMonthFor,
  hasEnded,
  hasExpired,
  moveExpiredCharts,
  rolledChart,
  rollNotices,
  type SpecAnswer,
  type SpecOf,
} from '../src/workspace/expiredCharts.ts';

const NS_PER_MS = 1e6;
const DAY_MS = 86_400_000;
const NOW = Date.UTC(2026, 11, 18, 15, 0);

function contract(id: string, expiry: string | null, lastTradeMs: number | null, tradable = true): ContractSpecOutput {
  const [symbol, exchange] = id.split('.');
  const root = /^[A-Z]+?(?=[FGHJKMNQUVXZ]\d+$)/.exec(symbol!)?.[0] ?? symbol!;
  return {
    instrument: {
      id,
      symbol: symbol!,
      name: symbol!,
      assetClass: 'future',
      exchange: exchange!,
      currency: 'USD',
      root,
      expiry,
      isFront: false,
      tradable,
    },
    spec: {
      instrument: id,
      root,
      expiry,
      lastTrade: lastTradeMs === null ? null : lastTradeMs * NS_PER_MS,
      tz: 'America/Chicago',
    } as ContractSpecOutput['spec'],
  };
}

const Z6 = contract('NQZ6.CME', '2026-12-18', NOW - 2 * 3_600_000);
const H7 = contract('NQH7.CME', '2027-03-19', Date.UTC(2027, 2, 19, 13, 30));
const M7 = contract('NQM7.CME', '2027-06-18', Date.UTC(2027, 5, 18, 13, 30));

function market(known: Record<string, ContractSpecOutput | 'unsure'>): SpecOf & { asked: string[] } {
  const asked: string[] = [];
  const specOf = (instrument: string): Promise<SpecAnswer> => {
    asked.push(instrument);
    const a = known[instrument];
    if (a === undefined) return Promise.resolve({ kind: 'unknown' });
    if (a === 'unsure') return Promise.resolve({ kind: 'unsure' });
    return Promise.resolve({ kind: 'found', out: a });
  };
  return Object.assign(specOf, { asked });
}

const FRONT_H7 = { 'NQZ6.CME': Z6, 'NQH7.CME': H7, 'NQM7.CME': M7, NQ: H7 };

const DEC_24 = Date.UTC(2026, 11, 24, 15, 0);
const ES_H7 = contract('ESH7.CME-RITHMIC', '2027-03-19', Date.UTC(2027, 2, 19, 13, 30));
const NQ_H7 = contract('NQH7.CME-RITHMIC', '2027-03-19', Date.UTC(2027, 2, 19, 13, 30));

function undated(id: string, tradable: boolean): ContractSpecOutput {
  return contract(id, null, null, tradable);
}

const RITHMIC_AFTER_ROLL = {
  'NQZ6.CME-RITHMIC': undated('NQZ6.CME-RITHMIC', false),
  'ESZ6.CME-RITHMIC': undated('ESZ6.CME-RITHMIC', false),
  NQ: NQ_H7,
  ES: ES_H7,
};

function drawing(id: string, instrument: string): Drawing {
  return { id, kind: 'horizontal', instrument, points: [], locked: false } as unknown as Drawing;
}

function chart(tileId: string, instrument: string): ChartState {
  return {
    ...defaultChartState(tileId, `Chart ${tileId.slice(-1)}`, instrument, '5m', null),
    layers: [{ id: 'vwap-1', namespace: 'user' } as unknown as ChartState['layers'][number]],
    viewport: { from: 1, to: 2 } as unknown as ChartState['viewport'],
    drawings: [drawing('dr_1', instrument), drawing('dr_2', 'ESZ6.CME')],
    annotations: [
      { id: 'an_1', instrument } as unknown as ChartState['annotations'][number],
      { id: 'an_2', instrument: null } as unknown as ChartState['annotations'][number],
    ],
  };
}

describe('a chart saved on an expired contract', () => {
  afterEach(() => {
    forgetExpiredChecks();
    deskToasts.clear();
  });

  it('moves to the front month once its last trade has passed', async () => {
    expect(await frontMonthFor('NQZ6.CME', NOW, market(FRONT_H7))).toEqual({ to: 'NQH7.CME', unsure: false });
  });

  it('stays on a later month someone chose on purpose, and never asks for the front month', async () => {
    const m = market(FRONT_H7);
    expect(await frontMonthFor('NQM7.CME', NOW, m)).toEqual({ to: null, unsure: false });
    expect(m.asked).toEqual(['NQM7.CME']);
  });

  it('stays on a contract past its roll date but still trading', async () => {
    const trading = contract('NQZ6.CME', '2026-12-18', NOW + 3_600_000);
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ ...FRONT_H7, 'NQZ6.CME': trading }))).toEqual({
      to: null,
      unsure: false,
    });
  });

  it('judges a contract with no last-trade instant by its expiry date in the exchange’s zone', () => {
    const dated = contract('CLF7.NYMEX', '2026-12-17', null).spec;
    expect(hasExpired(dated, NOW)).toBe(true);
    expect(hasExpired({ ...dated, expiry: '2026-12-18' }, NOW)).toBe(false);
    expect(hasExpired({ ...dated, expiry: null }, NOW)).toBe(false);
  });

  it('moves a contract the connection no longer lists when it is earlier than the front month', async () => {
    const { 'NQZ6.CME': _gone, ...listed } = FRONT_H7;
    expect(await frontMonthFor('NQZ6.CME', NOW, market(listed))).toEqual({ to: 'NQH7.CME', unsure: false });
    expect(await frontMonthFor('NQU7.CME', NOW, market(listed))).toEqual({ to: null, unsure: false });
  });

  it('reads a one-digit year as the one nearest the front month’s', () => {
    expect(codedMonth('NQZ6.CME', 2027)).toEqual({ year: 2026, month: 12 });
    expect(codedMonth('NQH8.CME', 2027)).toEqual({ year: 2028, month: 3 });
    expect(codedMonth('NQH0.CME', 2029)).toEqual({ year: 2030, month: 3 });
    expect(codedMonth('NQZ26.CME', 2027)).toEqual({ year: 2026, month: 12 });
    expect(codedMonth('NQ.CME', 2027)).toBeNull();
  });

  it('stays when the front month is another root, another venue, or itself expired', async () => {
    const elsewhere = contract('NQH7.CME-RITHMIC', '2027-03-19', Date.UTC(2027, 2, 19));
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ ...FRONT_H7, NQ: elsewhere }))).toMatchObject({ to: null });
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ ...FRONT_H7, NQ: Z6 }))).toMatchObject({ to: null });
    const stale = contract('NQU6.CME', '2026-09-18', NOW - 90 * DAY_MS);
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ ...FRONT_H7, NQ: stale }))).toMatchObject({ to: null });
  });

  it('waits when the market cannot answer yet, and never moves replays or continuous symbols', async () => {
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ ...FRONT_H7, NQ: 'unsure' }))).toEqual({
      to: null,
      unsure: true,
    });
    expect(await frontMonthFor('NQZ6.CME', NOW, market({ 'NQZ6.CME': 'unsure' }))).toEqual({ to: null, unsure: true });
    const m = market(FRONT_H7);
    expect(await frontMonthFor('NQZ6.CME-R1', NOW, m)).toMatchObject({ to: null });
    expect(await frontMonthFor('NQ.CME', NOW, m)).toMatchObject({ to: null });
    expect(m.asked).toEqual(['NQ.CME']);
  });

  it('keeps its studies and layout, and carries the drawings and annotations made on the expired contract', () => {
    const before = chart('chart-1', 'NQZ6.CME');
    const after = rolledChart(before, 'NQZ6.CME', 'NQH7.CME');
    expect(after).toMatchObject({ tileId: 'chart-1', title: 'Chart 1', timeframe: '5m', linkGroup: '1' });
    expect(after.instrument).toBe('NQH7.CME');
    expect(after.layers).toBe(before.layers);
    expect(after.viewport).toBeNull();
    expect(after.drawings?.map((d) => [d.id, d.instrument])).toEqual([
      ['dr_1', 'NQH7.CME'],
      ['dr_2', 'ESZ6.CME'],
    ]);
    expect(after.annotations.map((a) => [a.id, a.instrument])).toEqual([
      ['an_1', 'NQH7.CME'],
      ['an_2', null],
    ]);
    expect(rolledChart(after, 'NQZ6.CME', 'NQH7.CME')).toBe(after);
  });

  it('asks once per contract for a desk of several charts', async () => {
    const m = market(FRONT_H7);
    const out = await expiredRolls(
      [chart('chart-1', 'NQZ6.CME'), chart('chart-2', 'NQZ6.CME'), chart('chart-3', 'NQM7.CME')],
      NOW,
      m,
    );
    expect(out.rolls).toEqual([
      { tileId: 'chart-1', from: 'NQZ6.CME', to: 'NQH7.CME' },
      { tileId: 'chart-2', from: 'NQZ6.CME', to: 'NQH7.CME' },
    ]);
    expect(m.asked.filter((a) => a === 'NQZ6.CME')).toHaveLength(1);
  });

  it('says in one line what moved', () => {
    const one = rollNotices('main', [{ tileId: 'chart-1', from: 'NQZ6.CME', to: 'NQH7.CME' }]);
    expect(one).toEqual([
      { key: 'expired-contract:main:NQZ6.CME', title: 'NQ Z6 expired', detail: 'Chart moved to NQ H7' },
    ]);
    const two = rollNotices('main', [
      { tileId: 'chart-1', from: 'NQZ6.CME', to: 'NQH7.CME' },
      { tileId: 'chart-2', from: 'NQZ6.CME', to: 'NQH7.CME' },
      { tileId: 'chart-3', from: 'ESZ6.CME', to: 'ESH7.CME' },
    ]);
    expect(two.map((n) => `${n.title} · ${n.detail}`)).toEqual([
      'NQ Z6 expired · 2 charts moved to NQ H7',
      'ES Z6 expired · Chart moved to ES H7',
    ]);
  });

  it('moves the desk’s expired charts on open with a notice that stays until dismissed, once', async () => {
    write(layoutsStore, { layouts: {}, chartToolRevision: {}, views: {} });
    const layout: Layout = {
      id: 'bench',
      name: 'Bench',
      revision: 1,
      updatedAt: 0,
      activeChartId: 'chart-1',
      dock: null,
      trade: null,
      charts: { 'chart-1': chart('chart-1', 'NQZ6.CME'), 'chart-2': chart('chart-2', 'NQM7.CME') },
    };
    putLayout(layout);
    const m = market(FRONT_H7);
    const moved = await moveExpiredCharts('bench', () => NOW, m);
    expect(moved).toEqual([{ tileId: 'chart-1', from: 'NQZ6.CME', to: 'NQH7.CME' }]);
    const charts = read(layoutsStore).layouts.bench!.charts;
    expect(charts['chart-1']!.instrument).toBe('NQH7.CME');
    expect(charts['chart-1']!.drawings?.[0]?.instrument).toBe('NQH7.CME');
    expect(charts['chart-2']!.instrument).toBe('NQM7.CME');
    const shown = deskToasts.getSnapshot().filter((t) => t.state === 'open');
    expect(shown).toMatchObject([{ tone: 'info', ms: null, title: 'NQ Z6 expired', detail: 'Chart moved to NQ H7' }]);
    expect(await moveExpiredCharts('bench', () => NOW, m)).toEqual([]);
    expect(m.asked.filter((a) => a === 'NQZ6.CME')).toHaveLength(1);
    expect(deskToasts.getSnapshot().filter((t) => t.state === 'open')).toHaveLength(1);
  });

  describe('when the connection sends no expiry or last trade', () => {
    it('moves a month the connection no longer trades to the later front month', async () => {
      expect(await frontMonthFor('NQZ6.CME-RITHMIC', DEC_24, market(RITHMIC_AFTER_ROLL))).toEqual({
        to: 'NQH7.CME-RITHMIC',
        unsure: false,
      });
    });

    it('stays on a month the connection still trades once it knows the front month', async () => {
      const m = market({ ...RITHMIC_AFTER_ROLL, 'NQZ6.CME-RITHMIC': undated('NQZ6.CME-RITHMIC', true) });
      expect(await frontMonthFor('NQZ6.CME-RITHMIC', DEC_24, m)).toEqual({ to: null, unsure: false });
      expect(m.asked).toEqual(['NQZ6.CME-RITHMIC', 'NQ', 'NQZ6.CME-RITHMIC']);
    });

    it('asks the month again once the connection knows its front month, as Rithmic judges it only then', async () => {
      const m = market(RITHMIC_AFTER_ROLL);
      const judgesAfterFront: SpecOf = (instrument) =>
        instrument === 'NQZ6.CME-RITHMIC' && !m.asked.includes('NQ')
          ? Promise.resolve({ kind: 'found', out: undated(instrument, true) })
          : m(instrument);
      expect(await frontMonthFor('NQZ6.CME-RITHMIC', DEC_24, judgesAfterFront)).toEqual({
        to: 'NQH7.CME-RITHMIC',
        unsure: false,
      });
      const fresh = market(RITHMIC_AFTER_ROLL);
      const waiting: SpecOf = (instrument) => {
        if (instrument === 'NQ') return fresh(instrument);
        fresh.asked.push(instrument);
        return Promise.resolve(
          fresh.asked.includes('NQ') ? { kind: 'unsure' } : { kind: 'found', out: undated(instrument, true) },
        );
      };
      expect(await frontMonthFor('NQZ6.CME-RITHMIC', DEC_24, waiting)).toEqual({ to: null, unsure: true });
      expect(fresh.asked).toEqual(['NQZ6.CME-RITHMIC', 'NQ', 'NQZ6.CME-RITHMIC']);
    });

    it('stays on a later month chosen on purpose, even one the connection does not trade', async () => {
      const m = market({ ...RITHMIC_AFTER_ROLL, 'NQM7.CME-RITHMIC': undated('NQM7.CME-RITHMIC', false) });
      expect(await frontMonthFor('NQM7.CME-RITHMIC', DEC_24, m)).toEqual({ to: null, unsure: false });
      const same = market({ ...RITHMIC_AFTER_ROLL, 'NQH7.CME-RITHMIC': undated('NQH7.CME-RITHMIC', false) });
      expect(await frontMonthFor('NQH7.CME-RITHMIC', DEC_24, same)).toEqual({ to: null, unsure: false });
    });

    it('never reads an untradable symbol with no month code, or a replay, as expired', async () => {
      expect(hasEnded(undated('NQ.CME-RITHMIC', false), DEC_24)).toBe(false);
      expect(hasEnded(undated('SPX.CBOE', false), DEC_24)).toBe(false);
      const m = market(RITHMIC_AFTER_ROLL);
      expect(await frontMonthFor('NQZ6.CME-RITHMIC-R1', DEC_24, m)).toEqual({ to: null, unsure: false });
      expect(m.asked).toEqual([]);
    });

    it('reopens both saved charts on H7 with their studies, drawings and notice', async () => {
      write(layoutsStore, { layouts: {}, chartToolRevision: {}, views: {} });
      putLayout({
        id: 'flow',
        name: 'Order flow',
        revision: 1,
        updatedAt: 0,
        activeChartId: 'chart-1',
        dock: null,
        trade: null,
        charts: {
          'chart-1': chart('chart-1', 'NQZ6.CME-RITHMIC'),
          'chart-2': chart('chart-2', 'ESZ6.CME-RITHMIC'),
        },
      });
      const moved = await moveExpiredCharts('flow', () => DEC_24, market(RITHMIC_AFTER_ROLL));
      expect(moved).toEqual([
        { tileId: 'chart-1', from: 'NQZ6.CME-RITHMIC', to: 'NQH7.CME-RITHMIC' },
        { tileId: 'chart-2', from: 'ESZ6.CME-RITHMIC', to: 'ESH7.CME-RITHMIC' },
      ]);
      const charts = read(layoutsStore).layouts.flow!.charts;
      expect(charts['chart-1']).toMatchObject({ instrument: 'NQH7.CME-RITHMIC', timeframe: '5m' });
      expect(charts['chart-2']).toMatchObject({ instrument: 'ESH7.CME-RITHMIC', timeframe: '5m' });
      expect(charts['chart-1']!.layers.map((l) => l.id)).toEqual(['vwap-1']);
      expect(charts['chart-2']!.layers.map((l) => l.id)).toEqual(['vwap-1']);
      expect(charts['chart-1']!.drawings?.map((d) => d.instrument)).toEqual(['NQH7.CME-RITHMIC', 'ESZ6.CME']);
      expect(charts['chart-2']!.drawings?.map((d) => d.instrument)).toEqual(['ESH7.CME-RITHMIC', 'ESZ6.CME']);
      const shown = deskToasts.getSnapshot().filter((t) => t.state === 'open');
      expect(shown.map((t) => `${t.title} · ${String(t.detail)}`)).toEqual([
        'NQ Z6 expired · Chart moved to NQ H7',
        'ES Z6 expired · Chart moved to ES H7',
      ]);
    });
  });
});
