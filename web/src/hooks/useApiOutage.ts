import { useEffect, useState } from 'react';
import { ReadyState } from 'react-use-websocket';
import { httpClient } from '../lib/http';
import { ApiRoutes } from '../lib/routes';
import type { HealthReport } from '../types/generated/HealthReport';
import type { StartupPhase } from '../types/generated/StartupPhase';
import { useWsReadyState } from '../ws/useWsReadyState';

export type ApiOutageKind = Exclude<StartupPhase, 'ready'> | 'offline';

export interface ApiOutage {
  kind: ApiOutageKind;
  /** Epoch ms the stats feed dropped. */
  since: number;
}

export const POLL_INTERVAL_MS = 5_000;
export const OFFLINE_AFTER_MS = 30_000;

/**
 * A silence shorter than `OFFLINE_AFTER_MS` keeps the last reported phase, so a
 * network blip neither raises nor clears the toast.
 */
export function outageKind(
  lastReport: HealthReport | null,
  msSinceContact: number,
): ApiOutageKind | null {
  if (msSinceContact >= OFFLINE_AFTER_MS) return 'offline';
  if (lastReport === null || lastReport.phase === 'ready') return null;
  return lastReport.phase;
}

/**
 * Why the api is not serving, or null when it is. Polls `/health` only while
 * the stats feed is down: the open socket already proves the api is ready.
 */
export function useApiOutage(): ApiOutage | null {
  const wsOpen = useWsReadyState() === ReadyState.OPEN;
  const [outage, setOutage] = useState<ApiOutage | null>(null);

  useEffect(() => {
    if (wsOpen) {
      setOutage(null);
      return;
    }

    const since = Date.now();
    const controller = new AbortController();
    let lastReport: HealthReport | null = null;
    let lastContactAt = since;
    let timer: ReturnType<typeof setTimeout>;

    const publish = () => {
      const kind = outageKind(lastReport, Date.now() - lastContactAt);
      setOutage((prev) =>
        kind === null ? null : prev?.kind === kind ? prev : { kind, since },
      );
    };

    const poll = async () => {
      publish();
      try {
        lastReport = await httpClient.get<HealthReport>(ApiRoutes.health, {
          signal: controller.signal,
        });
        lastContactAt = Date.now();
      } catch {
        if (controller.signal.aborted) return;
      }
      publish();
      timer = setTimeout(poll, POLL_INTERVAL_MS);
    };
    poll();

    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [wsOpen]);

  return outage;
}
