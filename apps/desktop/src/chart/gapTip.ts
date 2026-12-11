import { displayZone } from '../state/timeZone.ts';

const DAY_MS = 86_400_000;

export function gapTipWords(fromMs: number, toMs: number, timeframeMs: number, partial = false): string {
  const timeZone = displayZone();
  const clock = new Intl.DateTimeFormat('en-US', { timeZone, hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const day = new Intl.DateTimeFormat('en-GB', { timeZone, day: 'numeric', month: 'short' });
  const what = partial ? 'Trade history incomplete' : 'No trade history';
  if (timeframeMs >= DAY_MS) {
    const first = day.format(fromMs);
    const last = day.format(toMs - timeframeMs);
    return first === last ? `${what} on ${first}` : `${what} ${first} – ${last}`;
  }
  if (day.format(fromMs) === day.format(toMs - 1)) {
    return `${what} ${clock.format(fromMs)}–${clock.format(toMs)}`;
  }
  return `${what} ${day.format(fromMs)} ${clock.format(fromMs)} – ${day.format(toMs)} ${clock.format(toMs)}`;
}
