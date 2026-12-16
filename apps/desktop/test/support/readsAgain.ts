import { vi } from 'vitest';
import { sessionAgainMs } from '../../src/market/flow/hub.ts';
import { ASK_AGAIN_AFTER_A_WAIT_MS } from '../../src/market/flow/profiles.ts';

export async function readsAgain(attempt: number): Promise<void> {
  const noJitter = vi.spyOn(Math, 'random').mockReturnValue(0);
  const wait = sessionAgainMs(attempt);
  noJitter.mockRestore();
  await vi.advanceTimersByTimeAsync(wait);
}

export async function profileReadsAgain(): Promise<void> {
  await vi.advanceTimersByTimeAsync(ASK_AGAIN_AFTER_A_WAIT_MS);
}
