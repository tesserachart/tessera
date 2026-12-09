import type { Quote } from '@tessera/protocol';
import { act, cleanup, render } from '@testing-library/react';
import { afterEach, describe, expect, it } from 'vitest';
import { quoteStore, useTouchQuote, type TouchQuote } from '../src/market/quotes.ts';

const NQ = 'NQZ6.CME';

function quote(fields: Partial<Quote>): void {
  act(() => {
    quoteStore.apply({
      instrument: NQ,
      ts: 0,
      bid: 20641.25,
      ask: 20641.5,
      bidSize: 3,
      askSize: 4,
      last: 20641.25,
      lastSize: 1,
      source: { provider: 'mock' },
      ...fields,
    } as Quote);
    quoteStore.notifyNow();
  });
}

function mount(withLast = false) {
  const seen: (TouchQuote | undefined)[] = [];
  function Probe() {
    seen.push(useTouchQuote(NQ, withLast));
    return null;
  }
  render(<Probe />);
  return seen;
}

afterEach(() => {
  cleanup();
  quoteStore.dispose();
});

describe('useTouchQuote', () => {
  it('renders when the bid or ask moves, not on each print or size change', () => {
    quote({});
    const seen = mount();
    const first = seen.length;
    quote({ last: 20641.5, lastSize: 2, bidSize: 9, askSize: 1 });
    quote({ last: 20641.25, lastSize: 5 });
    expect(seen.length).toBe(first);
    quote({ bid: 20641.5, ask: 20641.75 });
    expect(seen.length).toBe(first + 1);
    expect(seen.at(-1)).toEqual({ bid: 20641.5, ask: 20641.75, last: null, provider: 'mock' });
  });

  it('keeps the last price while one side of the book is missing', () => {
    quote({ ask: null });
    const seen = mount();
    quote({ ask: null, last: 20640 });
    expect(seen.at(-1)).toEqual({ bid: 20641.25, ask: null, last: 20640, provider: 'mock' });
  });

  it('follows every last price while asked to', () => {
    quote({});
    const seen = mount(true);
    quote({ last: 20642 });
    expect(seen.at(-1)?.last).toBe(20642);
  });
});
