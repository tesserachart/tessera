import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it } from 'vitest';
import { Splash } from '../src/shell/Splash.tsx';
import { CONNECTED, TestRuntime, answeringClient } from './support/runtime.tsx';

afterEach(cleanup);

describe('a surface that loads says nothing in words', () => {
  it('shows only the mark while the window connects', () => {
    render(
      <TestRuntime client={answeringClient({}).client}>
        <Splash />
      </TestRuntime>,
    );
    const splash = screen.getByRole('alert', { name: 'Connecting' });
    expect(splash.textContent).toBe('');
  });

  it('in the desktop app, says Tessera can’t start and that it is trying again, in plain words', () => {
    const failing = { ...CONNECTED, status: 'reconnecting' as const, everConnected: false, attempt: 3 };
    render(
      <TestRuntime
        client={{
          ...answeringClient({}).client,
          state: { getSnapshot: () => failing, subscribe: () => () => undefined },
        }}
        bridge={{ kind: 'tauri' }}
      >
        <Splash />
      </TestRuntime>,
    );
    const splash = screen.getByRole('alert');
    expect(splash.querySelector('.say')?.textContent).toBe('Tessera can’t start');
    expect(splash.querySelector('.doc')?.textContent).toBe('Trying again. If this stays, quit and reopen Tessera.');
    expect(splash.textContent).not.toMatch(/runtime|sidecar|shell|log/i);
  });
});
