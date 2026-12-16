import { getRouteApi } from '@tanstack/react-router';
import { useMemo, useState } from 'react';
import { useDebouncedCallback } from 'use-debounce';
import { BackLink } from '../components/BackLink';
import { ClusterCanvas } from '../components/clusters/ClusterCanvas';
import type { LiveFeedControls } from '../components/clusters/ClusterControls';
import { ClusterControls } from '../components/clusters/ClusterControls';
import { ClusterLegend } from '../components/clusters/ClusterLegend';
import { ClusterStatsPanel } from '../components/clusters/ClusterStatsPanel';
import { ClustersTable } from '../components/clusters/ClustersTable';
import { SelectedClusterPanel } from '../components/clusters/SelectedClusterPanel';
import { SnapshotProgress } from '../components/clusters/SnapshotProgress';
import type { ClusterUpdate } from '../hooks/useClusterDeltaSocket';
import { useClusterDeltaSocket } from '../hooks/useClusterDeltaSocket';
import { useClusterSnapshot } from '../hooks/useClusterSnapshot';
import { useHttpGet } from '../hooks/useHttpGet';
import { clusterTxCount } from '../lib/clusterChunks';
import { histogramLayout } from '../lib/clusterHistogram';
import { packLayout, treemapLayout } from '../lib/clusterLayout';
import type { ClusterMetric } from '../lib/clusterMetrics';
import { ClusterMetrics } from '../lib/clusterMetrics';
import { clusterStats } from '../lib/clusterStats';
import type {
  ClusterColumnKey,
  ClustersViz,
  VizType,
} from '../lib/clustersSearch';
import {
  decodeClustersSearch,
  patchClustersSearch,
} from '../lib/clustersSearch';
import type { SortState } from '../lib/dataTable';
import { NumberFormat, TimeFormat } from '../lib/format';
import { ApiRoutes } from '../lib/routes';
import type { ClusterRef } from '../types/events';

const route = getRouteApi('/clusters');

/** How long a slider must settle before its move is written to the URL. */
export const SLIDER_COMMIT_MS = 200;

/** Ceiling on that wait, so a drag that never pauses still reaches the URL. */
const SLIDER_COMMIT_MAX_MS = 500;

/** What a click picks out in each viz; null where nothing is selectable. */
const INSPECT_TARGET: Record<VizType, string | null> = {
  circles: 'BUBBLE',
  treemap: 'CELL',
  table: 'ROW',
  histogram: null,
};

type ClusterSource =
  | { kind: 'live'; controls: LiveFeedControls }
  | {
      kind: 'snapshot';
      at: string;
      status: 'loading' | 'error' | 'loaded';
      onGoLive: () => void;
    };

interface SnapshotClustersProps {
  at: string;
  onGoLive: () => void;
}

interface SnapshotSelectedPanelProps {
  at: string;
  clusterId: number;
}

interface ClustersViewProps {
  clusters: ClusterRef[];
  lastUpdates: Map<number, ClusterUpdate>;
  source: ClusterSource;
}

function useSetViz() {
  const navigate = route.useNavigate();
  return (patch: Partial<ClustersViz>) =>
    navigate({
      search: (prev) => patchClustersSearch(prev, patch),
      replace: true,
      resetScroll: false,
    });
}

export function Clusters() {
  const { snapshotAt } = decodeClustersSearch(route.useSearch());
  const setViz = useSetViz();
  const [live, setLive] = useState(snapshotAt === null);

  if (live || snapshotAt === null) return <LiveClusters />;
  return (
    <SnapshotClusters
      at={snapshotAt}
      onGoLive={() => {
        setLive(true);
        setViz({ snapshotAt: null });
      }}
    />
  );
}

function LiveClusters() {
  const { clusters, lastUpdates, readyState, paused, togglePaused } =
    useClusterDeltaSocket();
  const setViz = useSetViz();

  const onTogglePause = () => {
    togglePaused();
    setViz({ snapshotAt: paused ? null : new Date().toISOString() });
  };

  return (
    <ClustersView
      clusters={clusters}
      lastUpdates={lastUpdates}
      source={{
        kind: 'live',
        controls: { readyState, paused, onTogglePause },
      }}
    />
  );
}

const NO_CLUSTERS: ClusterRef[] = [];
const NO_UPDATES = new Map<number, ClusterUpdate>();

function SnapshotClusters({ at, onGoLive }: SnapshotClustersProps) {
  const snapshot = useClusterSnapshot(at);

  return (
    <>
      <ClustersView
        clusters={
          snapshot.status === 'loaded' ? snapshot.clusters : NO_CLUSTERS
        }
        lastUpdates={NO_UPDATES}
        source={{ kind: 'snapshot', at, status: snapshot.status, onGoLive }}
      />
      {snapshot.status === 'loading' && (
        <SnapshotProgress received={snapshot.received} total={snapshot.total} />
      )}
    </>
  );
}

/** The snapshot list leaves member txids out, so the selected cluster is fetched whole. */
function SnapshotSelectedPanel({ at, clusterId }: SnapshotSelectedPanelProps) {
  const cluster = useHttpGet<ClusterRef>(ApiRoutes.clusterAt(clusterId, at));
  return (
    <SelectedClusterPanel
      cluster={cluster.status === 'loaded' ? cluster.data : undefined}
      emptyLabel={
        cluster.status === 'error'
          ? 'failed to load cluster'
          : 'loading cluster...'
      }
    />
  );
}

function ClustersView({ clusters, lastUpdates, source }: ClustersViewProps) {
  const search = route.useSearch();
  const setViz = useSetViz();

  const [draft, setDraft] = useState<Partial<ClustersViz>>({});

  const commitDraft = useDebouncedCallback(
    (patch: Partial<ClustersViz>) => {
      setViz(patch);
      setDraft({});
    },
    SLIDER_COMMIT_MS,
    { maxWait: SLIDER_COMMIT_MAX_MS },
  );

  const slide = (patch: Partial<ClustersViz>) => {
    setDraft(patch);
    commitDraft(patch);
  };

  const {
    vizType,
    sizeMetric,
    colorMetric,
    showCount,
    bins,
    sortKey,
    sortDir,
    page,
    query,
    includeSingletons,
    selectedId,
  } = {
    ...decodeClustersSearch(search),
    ...draft,
  };

  const handleSelect = (id: number) => setViz({ selectedId: id });

  const [linked, setLinked] = useState(sizeMetric === colorMetric);

  const handleSizeMetricChange = (m: ClusterMetric) =>
    setViz(linked ? { sizeMetric: m, colorMetric: m } : { sizeMetric: m });

  const sort: SortState<ClusterColumnKey> = { key: sortKey, dir: sortDir };
  const handleSortChange = (s: SortState<ClusterColumnKey>) =>
    setViz({ sortKey: s.key, sortDir: s.dir });
  const handlePageChange = (p: number) => setViz({ page: p });
  const handleQueryChange = (q: string) => setViz({ query: q });

  const feed = useMemo(
    () =>
      includeSingletons
        ? clusters
        : clusters.filter((c) => clusterTxCount(c) > 1),
    [clusters, includeSingletons],
  );

  const visible = useMemo(
    () =>
      vizType === 'table'
        ? []
        : ClusterMetrics.top(feed, sizeMetric, showCount),
    [feed, sizeMetric, showCount, vizType],
  );

  const colorVals = useMemo(
    () => visible.map((c) => ClusterMetrics.value(c, colorMetric)),
    [visible, colorMetric],
  );

  // One scale for both the marks and the legend: they cannot disagree.
  const colorScale = useMemo(
    () => ClusterMetrics.scaleFor(colorMetric, colorVals),
    [colorMetric, colorVals],
  );

  const packed = useMemo(
    () => (vizType === 'circles' ? packLayout(visible, sizeMetric) : []),
    [visible, sizeMetric, vizType],
  );

  const cells = useMemo(
    () => (vizType === 'treemap' ? treemapLayout(visible, sizeMetric) : []),
    [visible, sizeMetric, vizType],
  );

  const histogram = useMemo(
    () =>
      histogramLayout(vizType === 'histogram' ? feed : [], sizeMetric, bins),
    [feed, sizeMetric, bins, vizType],
  );

  // Only computed for the histogram
  const stats = useMemo(
    () => clusterStats(vizType === 'histogram' ? feed : [], sizeMetric),
    [feed, sizeMetric, vizType],
  );

  // Resolved against the whole feed, so a cluster the URL names outside the
  // top-N still fills the panel.
  const selected =
    feed.find((c) => c.id === selectedId) ??
    (vizType === 'table' ? undefined : visible[0]);

  const totalClusters = feed.length;

  const inspectHint = INSPECT_TARGET[vizType];

  return (
    <div
      className="flex flex-1 flex-col bg-bg"
      data-screen-label="Cluster explorer"
    >
      {/* Sub-header */}
      <div className="flex justify-between border-line border-b px-6 py-3">
        <div className="flex items-baseline gap-4">
          <BackLink />
          <span className="flex items-center gap-2 text-xs text-ink tracking-widest">
            CLUSTER GRAPH
          </span>
        </div>
        <div className="text-xs text-dim">
          {source.kind === 'snapshot' && (
            <>
              SNAPSHOT AT{' '}
              <span className="text-ink">{TimeFormat.at(source.at)}</span>
              {source.status === 'loading' && ' · LOADING'}
              {source.status === 'error' && (
                <span className="text-alert"> · FAILED TO LOAD</span>
              )}{' '}
              <button
                type="button"
                className="text-slate hover:text-orange"
                onClick={source.onGoLive}
              >
                [GO LIVE]
              </button>
              {' · '}
            </>
          )}
          {vizType === 'histogram' || vizType === 'table' ? (
            <>
              SHOWING ALL{' '}
              <span className="text-ink">
                {NumberFormat.grouped(totalClusters)}
              </span>{' '}
              CLUSTERS
            </>
          ) : (
            <>
              SHOWING <span className="text-ink">{visible.length}</span> OF{' '}
              <span className="text-ink">
                {NumberFormat.grouped(totalClusters)}
              </span>{' '}
              CLUSTERS
            </>
          )}
          {source.kind === 'live' && source.controls.paused && (
            <span className="text-alert"> · PAUSED</span>
          )}
          {inspectHint && ` · CLICK A ${inspectHint} TO INSPECT`}
        </div>
      </div>

      {/* Controls */}
      <ClusterControls
        vizType={vizType}
        onVizTypeChange={(v) => setViz({ vizType: v })}
        sizeMetric={sizeMetric}
        onSizeMetricChange={handleSizeMetricChange}
        colorMetric={colorMetric}
        onColorMetricChange={(m) => setViz({ colorMetric: m })}
        showCount={showCount}
        onShowCountChange={(n) => slide({ showCount: n })}
        bins={bins}
        onBinsChange={(n) => slide({ bins: n })}
        liveFeed={source.kind === 'live' ? source.controls : null}
        linked={linked}
        onLinkedChange={setLinked}
        includeSingletons={includeSingletons}
        onIncludeSingletonsChange={(v) => setViz({ includeSingletons: v })}
      />

      {/* Body */}
      <div className="grid grid-cols-[repeat(auto-fit,minmax(360px,1fr))]">
        <div className="border-line border-r px-6 py-5">
          {vizType === 'table' ? (
            <ClustersTable
              clusters={feed}
              lastUpdates={lastUpdates}
              sort={sort}
              onSortChange={handleSortChange}
              page={page}
              onPageChange={handlePageChange}
              query={query}
              onQueryChange={handleQueryChange}
              selectedId={selectedId}
              onSelect={handleSelect}
              searchTxids={source.kind === 'live'}
            />
          ) : (
            <>
              <div className="h-140">
                <ClusterCanvas
                  vizType={vizType}
                  packed={packed}
                  cells={cells}
                  histogramLayout={histogram}
                  sizeMetric={sizeMetric}
                  colorMetric={colorMetric}
                  colorScale={colorScale}
                  lastUpdates={lastUpdates}
                  selectedId={selected?.id ?? null}
                  onSelect={handleSelect}
                />
              </div>
              {vizType !== 'histogram' && (
                <ClusterLegend
                  vizType={vizType}
                  colorMetric={colorMetric}
                  colorVals={colorVals}
                  colorScale={colorScale}
                />
              )}
            </>
          )}
        </div>

        <div
          className="px-6 py-5"
          data-screen-label={
            vizType === 'histogram'
              ? 'Cluster distribution panel'
              : 'Selected cluster panel'
          }
        >
          {vizType === 'histogram' ? (
            <ClusterStatsPanel stats={stats} metric={sizeMetric} />
          ) : source.kind === 'snapshot' && selected ? (
            // Keyed so a new selection never shows the previous cluster while it loads.
            <SnapshotSelectedPanel
              key={selected.id}
              at={source.at}
              clusterId={selected.id}
            />
          ) : (
            <SelectedClusterPanel
              cluster={selected}
              emptyLabel={
                vizType === 'table' ? 'select a row to inspect' : undefined
              }
            />
          )}
        </div>
      </div>
    </div>
  );
}
