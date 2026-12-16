import type { Fill, JournalAccount, TradingAccount } from '@tessera/protocol';

export function rithmicConnection(id: string): boolean {
  return /rithmic/i.test(id);
}

const RITHMIC_SOURCE = 'rithmic';

export function fromRithmic(source: string): boolean {
  return source === RITHMIC_SOURCE;
}

export function showsRithmicData(
  shown: { accountIds: readonly string[]; fills: readonly Pick<Fill, 'source'>[] },
  accounts: readonly Pick<TradingAccount, 'id' | 'connectionId'>[],
): boolean {
  if (shown.fills.some((f) => fromRithmic(f.source))) return true;
  const rithmic = new Set(accounts.filter((a) => rithmicConnection(a.connectionId)).map((a) => a.id));
  return shown.accountIds.some((id) => rithmic.has(id));
}

export function journalShowsRithmic(
  accounts: readonly Pick<JournalAccount, 'id' | 'sources'>[],
  account: string | null,
): boolean {
  return accounts.some((a) => (account === null || a.id === account) && a.sources.some(fromRithmic));
}
