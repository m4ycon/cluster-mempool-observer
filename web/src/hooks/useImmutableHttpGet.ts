import { useEffect, useState } from 'react';
import { httpClient } from '../lib/http';
import type { HttpGetState } from './useHttpGet';

interface Failure {
  path: string;
  error: Error;
}

/** `useHttpGet` for answers that never change: while mounted, each path is fetched only once. */
export function useImmutableHttpGet<T>(path: string): HttpGetState<T> {
  const [answers, setAnswers] = useState<ReadonlyMap<string, T>>(new Map());
  const [failure, setFailure] = useState<Failure | null>(null);
  const answered = answers.has(path);

  useEffect(() => {
    setFailure(null);
    if (answered) return;
    const controller = new AbortController();

    httpClient
      .get<T>(path, { signal: controller.signal })
      .then((data) => setAnswers((prev) => new Map(prev).set(path, data)))
      .catch((err: unknown) => {
        // Aborted by the cleanup below, not by a failure.
        if (controller.signal.aborted) return;
        setFailure({
          path,
          error: err instanceof Error ? err : new Error(String(err)),
        });
      });

    return () => controller.abort();
  }, [path, answered]);

  if (answered) return { status: 'loaded', data: answers.get(path) as T };
  if (failure?.path === path) return { status: 'error', error: failure.error };
  return { status: 'loading' };
}
