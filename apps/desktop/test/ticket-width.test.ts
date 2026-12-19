import { createDockview, type DockviewApi } from 'dockview-react';
import { afterEach, describe, expect, it } from 'vitest';
import { installMinimums } from '../src/workspace/dock/minimums.ts';
import { tesseraDockTheme } from '../src/workspace/dockTheme.ts';
import { tileMinWidth } from '../src/workspace/tiles/index.ts';
import { TICKET_MIN_WIDTH } from '../src/workspace/tiles/TradeTile.tsx';

const settle = () => new Promise<void>((r) => queueMicrotask(r));

function desk(): DockviewApi {
  const host = document.createElement('div');
  document.body.appendChild(host);
  const api = createDockview(host, {
    theme: tesseraDockTheme,
    createComponent: () => ({ element: document.createElement('div'), init: () => undefined }),
  });
  api.layout(1200, 700);
  api.addPanel({ id: 'nq', component: 'chart', title: 'NQ Z6' });
  api.addPanel({
    id: 'trade',
    component: 'trade',
    title: 'Trade',
    position: { referencePanel: 'nq', direction: 'right' },
  });
  api.getPanel('trade')!.group.api.setSize({ width: 324 });
  return api;
}

afterEach(() => {
  document.body.innerHTML = '';
});

describe('a ticket moved out of its column', () => {
  it('is never held narrower than the width its labels need', async () => {
    const api = desk();
    const off = installMinimums(api, tileMinWidth);
    await settle();
    const trade = api.getPanel('trade')!.group;
    expect(tileMinWidth('trade')).toBe(TICKET_MIN_WIDTH);
    expect(trade.minimumWidth).toBe(TICKET_MIN_WIDTH);
    trade.api.setSize({ width: 120 });
    expect(trade.width).toBeGreaterThan(TICKET_MIN_WIDTH - 1);
    api.layout(400, 700);
    expect(trade.width).toBeGreaterThan(TICKET_MIN_WIDTH - 1);
    off();
  });
});
