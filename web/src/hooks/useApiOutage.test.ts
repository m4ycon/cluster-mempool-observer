import { act, renderHook } from '@testing-library/react';
import { ReadyState } from 'react-use-websocket';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { HealthReport } from '../types/generated/HealthReport';
import type { StartupPhase } from '../types/generated/StartupPhase';
import {
  OFFLINE_AFTER_MS,
  outageKind,
  POLL_INTERVAL_MS,
  useApiOutage,
} from './useApiOutage';

const ws = vi.hoisted(() => ({ readyState: 3 }));

vi.mock('../ws/useWsReadyState', () => ({
  useWsReadyState: () => ws.readyState,
}));

function report(phase: StartupPhase): HealthReport {
  return { ready: phase === 'ready', phase, node: { reachable: true } };
}

function healthReply(phase: StartupPhase): Response {
  return {
    ok: true,
    status: 200,
    statusText: 'OK',
    json: () => Promise.resolve(report(phase)),
  } as Response;
}

const badGateway = {
  ok: false,
  status: 502,
  statusText: 'Bad Gateway',
} as Response;

/** Serves each poll the next response; the last one repeats. */
function serve(...responses: Response[]) {
  const fetchMock = vi.fn((_url: string) =>
    Promise.resolve(
      responses.length > 1 ? (responses.shift() as Response) : responses[0],
    ),
  );
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

async function elapse(ms: number) {
  await act(() => vi.advanceTimersByTimeAsync(ms));
}

beforeEach(() => {
  vi.useFakeTimers();
  ws.readyState = ReadyState.CLOSED;
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('outageKind', () => {
  it('names the phase the api is stuck in', () => {
    expect(outageKind(report('bootstrapping'), 0)).toBe('bootstrapping');
    expect(outageKind(report('waiting_for_node'), 0)).toBe('waiting_for_node');
  });

  it('reports nothing for a ready api or before any reply', () => {
    expect(outageKind(report('ready'), 0)).toBeNull();
    expect(outageKind(null, OFFLINE_AFTER_MS - 1)).toBeNull();
  });

  it('turns offline once the api has been silent long enough', () => {
    expect(outageKind(null, OFFLINE_AFTER_MS)).toBe('offline');
    expect(outageKind(report('bootstrapping'), OFFLINE_AFTER_MS)).toBe(
      'offline',
    );
  });
});

describe('useApiOutage', () => {
  it('does not poll while the stats feed is open', async () => {
    ws.readyState = ReadyState.OPEN;
    const fetchMock = serve(healthReply('ready'));

    const { result } = renderHook(() => useApiOutage());
    await elapse(OFFLINE_AFTER_MS);

    expect(fetchMock).not.toHaveBeenCalled();
    expect(result.current).toBeNull();
  });

  it('reports the phase /health gives while the feed is down', async () => {
    const fetchMock = serve(healthReply('bootstrapping'));

    const { result } = renderHook(() => useApiOutage());
    await elapse(0);

    expect(fetchMock.mock.calls[0][0]).toContain('/health');
    expect(result.current).toEqual({
      kind: 'bootstrapping',
      since: Date.now(),
    });

    await elapse(POLL_INTERVAL_MS);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('stays quiet through a short silence, then goes offline', async () => {
    serve(badGateway);

    const { result } = renderHook(() => useApiOutage());
    await elapse(OFFLINE_AFTER_MS - POLL_INTERVAL_MS);
    expect(result.current).toBeNull();

    await elapse(POLL_INTERVAL_MS);
    expect(result.current?.kind).toBe('offline');
  });

  it('counts the silence from the last reply, not from the drop', async () => {
    serve(
      badGateway,
      badGateway,
      badGateway,
      badGateway,
      healthReply('bootstrapping'),
      badGateway,
    );

    const { result } = renderHook(() => useApiOutage());
    // Polls at 0, 5, 10, 15 s fail; the one at 20 s answers.
    await elapse(4 * POLL_INTERVAL_MS);
    expect(result.current?.kind).toBe('bootstrapping');

    await elapse(OFFLINE_AFTER_MS - POLL_INTERVAL_MS);
    expect(result.current?.kind).toBe('bootstrapping');

    await elapse(POLL_INTERVAL_MS);
    expect(result.current?.kind).toBe('offline');
  });

  it('waits for a hanging request before polling again', async () => {
    const fetchMock = vi.fn((_url: string) => new Promise<Response>(() => {}));
    vi.stubGlobal('fetch', fetchMock);

    renderHook(() => useApiOutage());
    await elapse(3 * POLL_INTERVAL_MS);

    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('goes offline on time even when each request hangs until it times out', async () => {
    // Fake timers do not drive AbortSignal.timeout, so the mock times out itself.
    vi.stubGlobal(
      'fetch',
      vi.fn(
        (_url: string) =>
          new Promise<Response>((_, reject) =>
            setTimeout(() => reject(new Error('timeout')), 10_000),
          ),
      ),
    );

    const { result } = renderHook(() => useApiOutage());
    await elapse(OFFLINE_AFTER_MS);

    expect(result.current?.kind).toBe('offline');
  });

  it('clears and stops polling once the feed reopens', async () => {
    const fetchMock = serve(healthReply('bootstrapping'));

    const { result, rerender } = renderHook(() => useApiOutage());
    await elapse(0);
    expect(result.current?.kind).toBe('bootstrapping');

    ws.readyState = ReadyState.OPEN;
    rerender();
    const calls = fetchMock.mock.calls.length;
    await elapse(OFFLINE_AFTER_MS);

    expect(result.current).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(calls);
  });
});
