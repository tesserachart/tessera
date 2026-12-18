import { Button, Loaded, cx, formatMoney } from '@tessera/ui';
import type { Bucket } from '@tessera/protocol';
import type { IDockviewPanelProps } from 'dockview-react';
import { useHasTool, valueOf } from '../../app/tools.ts';
import { showArea } from '../../areas/store.ts';
import { useJournalLive, useToday, useTrades } from '../../areas/journal/data.ts';
import { NO_JOURNAL, clock, pct, plural, rLabel, sideWord, tradeOpen } from '../../areas/journal/model/format.ts';
import { Spark, sparkDraws } from '../../graphs/index.ts';
import { openDay, openTrade } from '../../areas/journal/store.ts';
import { registerTile } from './registry.ts';
import '../../areas/journal/journal.css';

function daySentence(s: Bucket | undefined): string {
  if (!s?.n) return 'No trades yet today';
  return `${plural(s.n, 'trade')} · ${pct(s.winRate, 0)} won${s.nR ? ` · ${rLabel(s.totalR)}` : ''}`;
}

interface JournalTileHeadProps {
  net: number | undefined;
  curve: number[];
  sentence: string;
  onOpen?: () => void;
}

function JournalTileHead({ net, curve, sentence, onOpen }: JournalTileHeadProps) {
  return (
    <div className="jr-tile-head">
      <Button size="s" variant="quiet" onClick={onOpen}>
        Today’s page
      </Button>
      <span className={cx('jr-figure s', net === undefined ? null : net > 0 ? 'up' : net < 0 ? 'down' : null)}>
        {net === undefined ? '—' : formatMoney(net, { signed: true })}
      </span>
      {sparkDraws(curve) && <Spark values={curve} width={72} height={22} />}
      <span className="text-t3 jr-tile-sub">{sentence}</span>
    </div>
  );
}

function JournalTileBody() {
  useJournalLive();
  const has = useHasTool('journal.list_trades');
  const today = useToday();
  const q = valueOf(useTrades({ from: today, to: today }, 'opened', false, 200));
  const trades = q?.trades ?? [];
  const s = q?.summary;
  const curve = [...trades]
    .reverse()
    .filter((t) => !tradeOpen(t))
    .map((t) => t.netPnl);
  const go = (id: string) => {
    openTrade(id);
    showArea('journal');
  };
  if (!has) return <div className="jr-empty">{NO_JOURNAL}</div>;
  return (
    <div className="jr-tile">
      <JournalTileHead
        net={s?.net}
        curve={curve}
        sentence={daySentence(s)}
        onOpen={() => {
          openDay(today);
          showArea('journal');
        }}
      />
      <ol className="jr-mini-trades jr-tile-list">
        {trades.map((t) => (
          <li key={t.id}>
            <button type="button" onClick={() => go(t.id)}>
              <span className="text-t3">{clock(t.openedAt)}</span>
              <b>{t.symbol}</b>
              <span className={t.side === 'buy' ? 'up' : 'down'}>{sideWord(t.side)}</span>
              <span className="text-t3">{tradeOpen(t) ? 'Open' : (t.setupName ?? '')}</span>
              <span className={cx('r', t.netPnl > 0 ? 'up' : t.netPnl < 0 ? 'down' : null)}>
                {formatMoney(t.netPnl, { signed: true })}
              </span>
            </button>
          </li>
        ))}
      </ol>
    </div>
  );
}

function JournalTileSample() {
  return (
    <div className="jr-tile">
      <JournalTileHead net={0} curve={[]} sentence={daySentence(undefined)} />
    </div>
  );
}

export function JournalTile(_props: IDockviewPanelProps) {
  return (
    <Loaded label="Loading the journal" sample={<JournalTileSample />}>
      <JournalTileBody />
    </Loaded>
  );
}

registerTile({
  kind: 'journal',
  private: true,
  title: 'Journal',
  component: JournalTile,
  icon: 'journal',
  home: 'centre',
  singleton: true,
  order: 2,
});
