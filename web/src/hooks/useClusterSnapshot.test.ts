import { act, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useClusterSnapshot } from './useClusterSnapshot';

afterEach(() => {
  vi.unstubAllGlobals();
});

it('starts over, without an error, when the instant changes mid-load', async () => {
  const signals: AbortSignal[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn((_url: string, init: RequestInit) => {
      const signal = init.signal as AbortSignal;
      signals.push(signal);
      const isFirst = signals.length === 1;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          // The second load stays silent, so nothing can cover up an error
          // left by the first.
          if (isFirst) {
            controller.enqueue(
              new TextEncoder().encode('{"event":"total","payload":900}\n'),
            );
          }
          signal.addEventListener('abort', () =>
            controller.error(signal.reason),
          );
        },
      });
      return Promise.resolve(new Response(body));
    }),
  );
  const { result, rerender } = renderHook(({ at }) => useClusterSnapshot(at), {
    initialProps: { at: '2026-12-01T12:00:00Z' },
  });
  await waitFor(() => expect(result.current).toMatchObject({ total: 900 }));

  rerender({ at: '2026-12-02T12:00:00Z' });
  await act(() => new Promise((resolve) => setTimeout(resolve)));

  expect(signals.map((signal) => signal.aborted)).toEqual([true, false]);
  expect(result.current).toEqual({
    status: 'loading',
    received: 0,
    total: null,
  });
});
