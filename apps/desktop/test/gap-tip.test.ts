import { afterEach, describe, expect, it } from 'vitest';
import { gapTipWords } from '../src/chart/gapTip.ts';
import { putRuntimeSettings } from '../src/state/runtimeSettings.ts';

const MINUTE = 60_000;
const DAY = 86_400_000;

describe('the gap strip tip', () => {
  afterEach(() => putRuntimeSettings({ 'display.timeZone': null }, false));

  it('says in plain words which time has no trade history, in the desk time zone', () => {
    putRuntimeSettings({ 'display.timeZone': 'America/New_York' }, false);
    const from = Date.parse('2026-10-02T10:00:00-04:00');
    expect(gapTipWords(from, from + 3 * MINUTE, MINUTE)).toBe('No trade history 10:00–10:03');
  });

  it('names the days of a hole that runs over midnight', () => {
    putRuntimeSettings({ 'display.timeZone': 'Europe/Paris' }, false);
    const from = Date.parse('2026-12-09T22:30:00+01:00');
    const to = Date.parse('2026-12-10T15:48:00+01:00');
    expect(gapTipWords(from, to, MINUTE)).toBe('No trade history 9 Dec 22:30 – 10 Dec 15:48');
  });

  it('says a bar the gap only cuts into has incomplete trade history', () => {
    putRuntimeSettings({ 'display.timeZone': 'America/New_York' }, false);
    const from = Date.parse('2026-10-02T09:33:00-04:00');
    expect(gapTipWords(from, from + MINUTE, MINUTE, true)).toBe('Trade history incomplete 09:33–09:34');
    expect(gapTipWords(from, from + DAY, DAY, true)).toBe('Trade history incomplete on 2 Oct');
  });

  it('labels the days of a daily chart that have no trade history', () => {
    putRuntimeSettings({ 'display.timeZone': 'America/New_York' }, false);
    const monday = Date.parse('2026-12-07T00:00:00-05:00');
    expect(gapTipWords(monday, monday + DAY, DAY)).toBe('No trade history on 7 Dec');
    expect(gapTipWords(monday, monday + 3 * DAY, DAY)).toBe('No trade history 7 Dec – 9 Dec');
  });
});
