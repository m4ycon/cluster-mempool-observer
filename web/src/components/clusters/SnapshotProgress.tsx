import { NumberFormat } from '../../lib/format';

export interface SnapshotProgressProps {
  received: number;
  /** Null while the clusters are still being found. */
  total: number | null;
}

export function SnapshotProgress({ received, total }: SnapshotProgressProps) {
  const percent = total ? (received / total) * 100 : 0;
  return (
    <div className="fixed bottom-4 left-1/2 z-40 w-88 max-w-[calc(100vw-2rem)] -translate-x-1/2 border border-line bg-bg px-4 py-3 font-mono">
      <div className="flex items-center justify-between gap-2 text-xs">
        <span className="flex items-center gap-2 text-ink tracking-widest">
          <span
            aria-hidden="true"
            className="size-2 animate-blink-fast rounded-full bg-orange"
          />
          LOADING SNAPSHOT
        </span>
        <span className="text-dim">
          {total === null
            ? 'finding clusters...'
            : `${NumberFormat.grouped(received)} / ${NumberFormat.grouped(total)}`}
        </span>
      </div>
      <div
        role="progressbar"
        aria-label="Snapshot loading"
        aria-valuemin={0}
        aria-valuemax={total ?? undefined}
        aria-valuenow={total === null ? undefined : received}
        className="mt-3 h-1 bg-line"
      >
        <div
          className="h-full bg-orange transition-[width] duration-300"
          style={{ width: `${percent}%` }}
        />
      </div>
    </div>
  );
}
