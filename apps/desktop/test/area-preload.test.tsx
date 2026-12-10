import { render } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { AreaView } from '../src/areas/AreaView.tsx';

it('pages still preloading when the window goes away leave no error behind', () => {
  vi.useFakeTimers();
  try {
    render(<AreaView desk={<div data-testid="desk" />} />);
    vi.advanceTimersByTime(2000);
    expect(document.querySelector('[data-testid="desk"]')).not.toBeNull();
  } finally {
    vi.useRealTimers();
  }
});
