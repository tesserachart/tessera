import type { ToolName, TradeFilter } from '@tessera/protocol';
import { useMemo } from 'react';
import { fromRithmic, journalShowsRithmic } from '../../accounts/rithmicData.ts';
import { useClock } from '../../app/clock.ts';
import {
  refreshTools,
  runTool,
  useHasTool,
  useTool,
  valueOf,
  type ToolInput,
  type ToolOutput,
} from '../../app/tools.ts';
import { useTopicEffect } from '../../app/useTopic.ts';
import { todayIn } from './model/format.ts';
import { ALL_ACCOUNTS, scopedFilter } from './model/scope.ts';
import { useJournalUi, type JournalSection } from './store.ts';
import { useDisplayZone } from '../../state/timeZone.ts';

const JOURNAL = 'journal.*';

export const JOURNAL_CHANGES = { refresh: [JOURNAL] };

export function useJournalLive(): void {
  const has = useHasTool('journal.get_catalog');
  useTopicEffect('journal.changes', has ? {} : null, (change) => {
    if (change.reason === 'snapshot' || change.reason === 'drawings') return;
    void refreshTools(JOURNAL);
  });
}

export function useJournalAction() {
  return <N extends ToolName>(name: N, input: ToolInput<N>): Promise<ToolOutput<N>> =>
    runTool(name, input, { refresh: [JOURNAL] });
}

export function useCatalog() {
  const has = useHasTool('journal.get_catalog');
  return useTool('journal.get_catalog', has ? {} : null, { keepFor: 60_000 });
}

export function useToday(): string {
  const clock = useClock();
  const zone = useDisplayZone();
  const now = clock.now();
  const day = todayIn(zone, now);
  return useMemo(() => day, [day]);
}

export function useScopedFilter(withFilter: boolean): TradeFilter {
  const scope = useJournalUi((s) => s.scope);
  const filter = useJournalUi((s) => s.filter);
  const today = useToday();
  return useMemo(() => scopedFilter(scope, withFilter ? filter : {}, today), [scope, filter, withFilter, today]);
}

export function useStats(filter: TradeFilter, compact = false) {
  const has = useHasTool('journal.get_stats');
  return useTool('journal.get_stats', has ? { filter, ...(compact ? { compact } : {}) } : null, { keepPrevious: true });
}

export function useTrades(
  filter: TradeFilter,
  sort?: ToolInput<'journal.list_trades'>['sort'],
  ascending?: boolean,
  limit = 500,
) {
  const has = useHasTool('journal.list_trades');
  return useTool(
    'journal.list_trades',
    has ? { filter, ...(sort ? { sort } : {}), ...(ascending ? { ascending } : {}), limit } : null,
    { keepPrevious: true },
  );
}

export function useCalendar(from: string, to: string, filter: TradeFilter) {
  const has = useHasTool('journal.get_calendar');
  return useTool('journal.get_calendar', has ? { from, to, filter } : null, { keepPrevious: true });
}

const ACCOUNT_SCOPED: ReadonlySet<JournalSection> = new Set(['overview', 'trades', 'reports', 'playbooks']);

export function useRithmicShown(): boolean {
  const section = useJournalUi((s) => s.section);
  const account = useJournalUi((s) => s.scope.account);
  const trade = useJournalUi((s) => (s.section === 'trades' ? s.trade : null));
  const filter = useScopedFilter(true);
  const hasTrade = useHasTool('journal.get_trade');
  const open = valueOf(
    useTool('journal.get_trade', hasTrade && trade ? { id: trade, filter } : null, {
      keepFor: 15_000,
      keepPrevious: true,
    }),
  );
  const accounts = valueOf(useCatalog())?.accounts ?? [];
  if (trade) return open?.trade.id === trade && fromRithmic(open.trade.source);
  if (section === 'days') return journalShowsRithmic(accounts, null);
  if (!ACCOUNT_SCOPED.has(section)) return false;
  return journalShowsRithmic(accounts, account === ALL_ACCOUNTS ? null : account);
}
