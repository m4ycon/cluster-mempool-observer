import { useEffect, useState } from 'react';
import { httpClient } from '../lib/http';
import { ApiRoutes } from '../lib/routes';
import type { ClusterRef, ClusterSnapshotEvent } from '../types/events';

export type ClusterSnapshotState =
  /** `total` is null until the api has found which clusters were active. */
  | { status: 'loading'; received: number; total: number | null }
  | { status: 'error' }
  | { status: 'loaded'; clusters: ClusterRef[] };

const STARTING: ClusterSnapshotState = {
  status: 'loading',
  received: 0,
  total: null,
};

/** The clusters active at `at`, handed over only once all of them have arrived. */
export function useClusterSnapshot(at: string): ClusterSnapshotState {
  const [state, setState] = useState<ClusterSnapshotState>(STARTING);

  useEffect(() => {
    const controller = new AbortController();
    const clusters: ClusterRef[] = [];
    let total: number | null = null;
    let complete = false;
    setState(STARTING);

    httpClient
      .getJsonLines<ClusterSnapshotEvent>(
        ApiRoutes.clustersAt(at),
        (event) => {
          switch (event.event) {
            case 'total':
              total = event.payload;
              break;
            case 'clusters':
              clusters.push(...event.payload);
              break;
            case 'done':
              complete = true;
              return;
          }
          setState({ status: 'loading', received: clusters.length, total });
        },
        { signal: controller.signal },
      )
      .then(() =>
        setState(
          complete ? { status: 'loaded', clusters } : { status: 'error' },
        ),
      )
      .catch(() => {
        // Aborted by the cleanup below, not by a failure.
        if (controller.signal.aborted) return;
        setState({ status: 'error' });
      });

    return () => controller.abort();
  }, [at]);

  return state;
}
