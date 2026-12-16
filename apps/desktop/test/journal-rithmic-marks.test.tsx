import type { JournalAccount, JournalCatalog, TradeDetail } from '@tessera/protocol';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { journalShowsRithmic, showsRithmicData } from '../src/accounts/rithmicData.ts';
import { queryClient } from '../src/app/queries.ts';
import { patch } from '../src/app/store.ts';
import { useRithmicShown } from '../src/areas/journal/data.ts';
import { journalUiStore, type JournalSection } from '../src/areas/journal/store.ts';
import { journalTrade } from './support/journal.ts';
import { SIM, simAnswer } from './support/loading.tsx';
import { answeringClient, seedTools, setTestServices, TestRuntime } from './support/runtime.tsx';

afterEach(() => {
  cleanup();
  queryClient.clear();
});

beforeEach(() => {
  patch(journalUiStore, { section: 'overview', scope: { account: 'all', range: 'all' }, trade: null, filter: {} });
});

const account = (id: string, sources: string[]): JournalAccount => ({
  id,
  name: id,
  origin: sources.includes('manual') ? 'manual' : sources.some((s) => s.startsWith('csv:')) ? 'import' : 'broker',
  platform: null,
  sources,
  trades: 3,
});

const PAPER = account('paper-main', ['paper']);
const RITHMIC = account('rithmic-apex-ab12', ['rithmic']);
const IMPORTED = account('import-rtrader', ['csv:rithmic']);

describe('whether a view shows data from Rithmic', () => {
  const accounts = [
    { id: 'paper-main', connectionId: 'paper' },
    { id: 'rithmic-apex-ab12', connectionId: 'rithmic-apex' },
  ];

  it('counts a fill from Rithmic, or a row of a Rithmic account', () => {
    expect(showsRithmicData({ accountIds: [], fills: [{ source: 'rithmic' }] }, accounts)).toBe(true);
    expect(showsRithmicData({ accountIds: ['rithmic-apex-ab12'], fills: [] }, accounts)).toBe(true);
  });

  it('never counts paper or imported fills, nor a paper account', () => {
    const fills = [{ source: 'paper' }, { source: 'csv:rithmic' }, { source: 'manual' }];
    expect(showsRithmicData({ accountIds: ['paper-main'], fills }, accounts)).toBe(false);
    expect(showsRithmicData({ accountIds: [], fills: [] }, accounts)).toBe(false);
  });

  it('counts a journal account whose trades came from Rithmic, on every account or on that one', () => {
    const journal = [PAPER, RITHMIC, IMPORTED];
    expect(journalShowsRithmic(journal, null)).toBe(true);
    expect(journalShowsRithmic(journal, RITHMIC.id)).toBe(true);
    expect(journalShowsRithmic(journal, PAPER.id)).toBe(false);
    expect(journalShowsRithmic(journal, IMPORTED.id)).toBe(false);
    expect(journalShowsRithmic([PAPER, IMPORTED], null)).toBe(false);
  });
});

function openTrade(id: string, source: string): TradeDetail {
  return {
    trade: { ...journalTrade(id, '2026-10-02', 80, 10), source },
    executions: [],
    notes: '',
    attachments: [],
    rules: [],
    prevId: null,
    nextId: null,
    pointValue: 20,
    tickSize: 0.25,
    excursionNote: null,
    activity: null,
    drawings: [],
  };
}

function Shown() {
  return <p>{useRithmicShown() ? 'Rithmic' : 'none'}</p>;
}

async function shownOn(view: { section: JournalSection; account?: string; trade?: { id: string; source: string } }) {
  cleanup();
  queryClient.clear();
  const catalog: JournalCatalog = {
    ...(simAnswer(SIM, 'journal.get_catalog', {}) as JournalCatalog),
    accounts: [PAPER, RITHMIC, IMPORTED],
  };
  const { client, calls } = answeringClient({
    'journal.get_catalog': () => catalog,
    'journal.get_trade': ({ id }) => openTrade(id, view.trade?.source ?? 'paper'),
  });
  setTestServices(client);
  seedTools(['journal.get_catalog', 'journal.get_trade']);
  patch(journalUiStore, {
    section: view.section,
    scope: { account: view.account ?? 'all', range: 'all' },
    trade: view.trade?.id ?? null,
  });
  render(
    <TestRuntime client={client}>
      <Shown />
    </TestRuntime>,
  );
  await waitFor(() => expect(calls.map((c) => c.name)).toContain('journal.get_catalog'));
  if (view.trade) await waitFor(() => expect(calls.map((c) => c.name)).toContain('journal.get_trade'));
  await act(() => new Promise((r) => setTimeout(r, 30)));
  return screen.getByText(/^(Rithmic|none)$/).textContent;
}

describe('the Journal shows the Rithmic and OMNE marks', () => {
  it('on its account-scoped sections while the scope holds trades from Rithmic', async () => {
    expect(await shownOn({ section: 'overview' })).toBe('Rithmic');
    expect(await shownOn({ section: 'reports', account: RITHMIC.id })).toBe('Rithmic');
    expect(await shownOn({ section: 'playbooks', account: PAPER.id })).toBe('none');
    expect(await shownOn({ section: 'trades', account: IMPORTED.id })).toBe('none');
  });

  it('on Days, which shows every account', async () => {
    expect(await shownOn({ section: 'days', account: PAPER.id })).toBe('Rithmic');
  });

  it('never on Import or the journal’s settings', async () => {
    expect(await shownOn({ section: 'import' })).toBe('none');
    expect(await shownOn({ section: 'settings' })).toBe('none');
  });

  it('on an open trade by where its own fills came from', async () => {
    expect(await shownOn({ section: 'trades', trade: { id: 'T-1', source: 'rithmic' } })).toBe('Rithmic');
    expect(await shownOn({ section: 'trades', trade: { id: 'T-2', source: 'paper' } })).toBe('none');
    expect(await shownOn({ section: 'trades', trade: { id: 'T-3', source: 'csv:rithmic' } })).toBe('none');
  });
});
