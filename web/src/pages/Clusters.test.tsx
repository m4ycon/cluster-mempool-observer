import {
  createMemoryHistory,
  createRouter,
  RouterProvider,
} from '@tanstack/react-router';
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import type { Mock } from 'vitest';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { WebRoutes } from '../lib/routes';
import { routeTree } from '../router';
import { lookupResponse, requestedTxids, tx } from '../test/transactions';
import type {
  ClusterDeltaEvent,
  ClusterRef,
  ClusterSnapshotEvent,
} from '../types/events';
import { SLIDER_COMMIT_MS } from './Clusters';

const SEEN_BASE = Date.parse('2026-01-01T00:00:00.000Z');
function seenAt(minutes: number): Pick<ClusterRef, 'first_seen_at'> {
  return {
    first_seen_at: new Date(SEEN_BASE + minutes * 60_000).toISOString(),
  };
}

// Five distinct total_vsize/total_fee combinations, so sizeMetric and
// colorMetric genuinely produce different values and the colour scale has
// something to tier.
const clusters: ClusterRef[] = [
  {
    id: 1,
    chunks: [{ txids: ['a1'], tx_count: 1, fee: 500, vsize: 100 }],
    total_vsize: 100,
    total_fee: 500,
    ...seenAt(1),
  },
  {
    id: 2,
    chunks: [{ txids: ['a2'], tx_count: 1, fee: 3000, vsize: 300 }],
    total_vsize: 300,
    total_fee: 3000,
    ...seenAt(2),
  },
  {
    id: 3,
    chunks: [{ txids: ['a3'], tx_count: 1, fee: 12000, vsize: 600 }],
    total_vsize: 600,
    total_fee: 12000,
    ...seenAt(3),
  },
  {
    id: 4,
    chunks: [{ txids: ['a4'], tx_count: 1, fee: 45000, vsize: 900 }],
    total_vsize: 900,
    total_fee: 45000,
    ...seenAt(4),
  },
  {
    id: 5,
    chunks: [{ txids: ['a5'], tx_count: 1, fee: 96000, vsize: 1200 }],
    total_vsize: 1200,
    total_fee: 96000,
    ...seenAt(5),
  },
];

let deltaHandler: ((event: ClusterDeltaEvent) => void) | null = null;

vi.mock('../ws/useSubscription', () => ({
  useSubscription: (
    subject: string,
    onEvent: (event: ClusterDeltaEvent) => void,
  ) => {
    if (subject === 'cluster.delta') deltaHandler = onEvent;
  },
}));

/** Plays one cluster delta through the page's feed. */
function sendDelta(upserted: ClusterRef[], removed: number[] = []) {
  const event: ClusterDeltaEvent = {
    upserted,
    removed: removed.map((id) => BigInt(id)),
  };
  act(() => deltaHandler?.(event));
}

// RootLayout wraps every route and reads the shared socket; the header it
// feeds is not what these tests are about.
vi.mock('../hooks/useChainTip', () => ({
  useChainTip: () => null,
}));

vi.mock('../ws/useWsReadyState', () => ({
  useWsReadyState: () => 1,
}));

vi.mock('../hooks/useBuildSha', () => ({
  useBuildSha: () => undefined,
}));

// Selecting a cluster fetches its transactions via SelectedClusterPanel's
// cache; a generic empty-found stub keeps that quiet.
beforeEach(() => {
  deltaHandler = null;
  vi.stubGlobal(
    'fetch',
    vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      statusText: 'OK',
      json: () => Promise.resolve({ found: [], missing: [] }),
    } as Response),
  );
});

// A failed fake-timer test must not leave them installed for the next one.
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

// A Slider's <label> wraps both the input and a span showing the current
// value, so its accessible name is e.g. "SHOW40" -- match on the prefix.
const SHOW_SLIDER = /^SHOW/;
const BINS_SLIDER = /^BINS/;

/**
 * Renders the real route tree at `url`, so the page reads its viz config
 * through the route's own validateSearch rather than through a stub.
 */
async function renderClusters(url: string = WebRoutes.clusters) {
  const router = createRouter({
    routeTree,
    history: createMemoryHistory({ initialEntries: [url] }),
  });
  const utils = render(<RouterProvider router={router} />);
  await screen.findByText('CLUSTER GRAPH');
  sendDelta(clusters);
  await act(async () => {});
  return { ...utils, router };
}

/** Renders the page and switches to the table viz, waiting for its rows. */
async function renderClustersTable() {
  const user = userEvent.setup();
  const utils = await renderClusters();
  await user.click(screen.getByText('TABLE'));
  await screen.findByText('#1');
  return { user, ...utils };
}

/**
 * The size/colour/bins/show controls live behind the filter popover, which
 * closes on any outside click (e.g. a viz-tab switch) -- so a test opens it
 * fresh right before touching one of those controls.
 */
async function openFilters(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole('button', { name: 'Toggle filters' }));
}

describe('Clusters page regression: the linked toggle must survive a viz switch', () => {
  it('keeps the legend tiering by the newly linked metric after treemap -> histogram -> treemap', async () => {
    const user = userEvent.setup();
    await renderClusters();

    // Start on treemap: linked defaults to true, a single merged
    // SIZE/COLOR BY select, both metrics default to 'feerate' (unit s/vB).
    await user.click(screen.getByText('TREEMAP'));
    await openFilters(user);
    expect(await screen.findByLabelText('SIZE/COLOR BY')).toBeInTheDocument();
    expect(screen.getByTestId('cluster-legend').textContent).toContain('s/vB');

    // Switch to histogram -- this closes the filter popover and unmounts
    // MetricSelects -- and rebind the only metric it exposes (BIN BY, which
    // drives sizeMetric) to TOTAL FEE.
    await user.click(screen.getByText('HISTOGRAM'));
    await openFilters(user);
    await user.selectOptions(await screen.findByLabelText('BIN BY'), 'fee');

    // Back to treemap: MetricSelects remounts. It shows the merged control,
    // meaning linked is (still) true, so the invariant it advertises --
    // sizeMetric === colorMetric -- must hold: the legend must now tier by
    // 'fee' (sats), not the stale 'feerate' (s/vB) from before the round
    // trip. The merged select's own value can't tell them apart -- it's
    // bound to sizeMetric either way -- so the legend, which is driven by
    // colorMetric alone, is what's actually sensitive to this bug.
    await user.click(screen.getByText('TREEMAP'));
    await openFilters(user);

    expect(await screen.findByLabelText('SIZE/COLOR BY')).toBeInTheDocument();
    const legend = screen.getByTestId('cluster-legend').textContent ?? '';
    expect(legend).toContain('sats');
    expect(legend).not.toContain('s/vB');
  });
});

describe('Clusters page: histogram swaps the right-hand panel for a distribution summary', () => {
  it('shows the stats panel (not the selected-cluster panel) on histogram, and restores it after switching back', async () => {
    const user = userEvent.setup();
    const { container } = await renderClusters();

    const panelLabel = () =>
      container
        .querySelector('[data-screen-label$="panel"]')
        ?.getAttribute('data-screen-label');

    // Circles: the per-cluster panel is showing (the TXID list only exists there).
    expect(panelLabel()).toBe('Selected cluster panel');
    expect(screen.getByText('TXID')).toBeInTheDocument();

    await user.click(screen.getByText('HISTOGRAM'));

    // Histogram: no clicked cluster to describe, so the distribution summary
    // takes over instead -- this is the whole point of this panel swap.
    await waitFor(() =>
      expect(panelLabel()).toBe('Cluster distribution panel'),
    );
    expect(screen.queryByText('TXID')).not.toBeInTheDocument();
    expect(screen.getByText('5 CLUSTERS')).toBeInTheDocument();
    // A stats-only label: "TOTAL VSIZE" would also match the BIN BY option.
    expect(screen.getByText('MEDIAN FEE-RATE')).toBeInTheDocument();

    await user.click(screen.getByText('CIRCLES'));

    // Back to circles: the selected-cluster panel is restored.
    await waitFor(() => expect(panelLabel()).toBe('Selected cluster panel'));
    expect(screen.getByText('TXID')).toBeInTheDocument();
    expect(screen.queryByText('5 CLUSTERS')).not.toBeInTheDocument();
  });
});

describe('Clusters page: the URL restores the viz config', () => {
  it('opens on the viz, metrics and bin count the search params name', async () => {
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?v=h&s=f&b=12`);
    await openFilters(user);

    expect(screen.getByLabelText('BIN BY')).toHaveValue('fee');
    expect(screen.getByLabelText(BINS_SLIDER)).toHaveValue('12');
  });

  it('reads a split size/colour pair back as unlinked', async () => {
    // No `linked` param: two different metrics is what an unlinked pair looks
    // like, so the page must reopen with the two separate selects.
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?s=f&c=t`);
    await openFilters(user);

    expect(screen.getByLabelText('SIZE BY')).toHaveValue('fee');
    expect(screen.getByLabelText('COLOR BY')).toHaveValue('txs');
    expect(screen.queryByLabelText('SIZE/COLOR BY')).not.toBeInTheDocument();
  });

  it('reads a matching size/colour pair back as linked', async () => {
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?s=v&c=v`);
    await openFilters(user);

    expect(screen.getByLabelText('SIZE/COLOR BY')).toHaveValue('vsize');
    expect(screen.queryByLabelText('COLOR BY')).not.toBeInTheDocument();
  });

  it('heals a mangled URL instead of rendering a broken view', async () => {
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?v=zzz&s=nope&n=9999`);
    await openFilters(user);

    // Unknown codes fall back to the defaults; out-of-range numbers clamp.
    expect(screen.getByLabelText('SIZE/COLOR BY')).toHaveValue('feerate');
    expect(screen.getByLabelText(SHOW_SLIDER)).toHaveValue('250');
  });
});

describe('Clusters page: config changes are written to the URL', () => {
  it('records a viz switch, and keeps it pinned on the way back to the default', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();

    await user.click(screen.getByText('TREEMAP'));
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ v: 't' }),
    );

    // Back to circles, today's default -- still written out, so the link keeps
    // showing circles even if the default moves later.
    await user.click(screen.getByText('CIRCLES'));
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ v: 'c' }),
    );
  });

  it('writes only the params the user touched', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();

    await user.click(screen.getByText('TREEMAP'));
    await waitFor(() =>
      expect(router.state.location.search).toEqual({ v: 't' }),
    );

    await openFilters(user);
    fireEvent.change(screen.getByLabelText(SHOW_SLIDER), {
      target: { value: '60' },
    });
    await waitFor(() =>
      expect(router.state.location.search).toEqual({ v: 't', n: 60 }),
    );
  });

  it('writes a linked metric change as one size+colour pair', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();
    await openFilters(user);

    await user.selectOptions(screen.getByLabelText('SIZE/COLOR BY'), 'vsize');

    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ s: 'v', c: 'v' }),
    );
  });

  it('writes only the size metric once the pair is unlinked', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();
    await openFilters(user);

    await user.click(
      screen.getByLabelText('Size and colour by separate metrics'),
    );
    await user.selectOptions(await screen.findByLabelText('SIZE BY'), 'vsize');

    await waitFor(() =>
      expect(router.state.location.search).toEqual({ s: 'v' }),
    );
    expect(screen.getByLabelText('COLOR BY')).toHaveValue('feerate');
  });

  it('records a slider move without stacking a history entry per step', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();
    await openFilters(user);
    const before = router.history.length;

    const slider = screen.getByLabelText(SHOW_SLIDER);
    fireEvent.change(slider, { target: { value: '60' } });
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ n: 60 }),
    );

    fireEvent.change(slider, { target: { value: '61' } });
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ n: 61 }),
    );

    expect(router.history.length).toBe(before);
  });

  it('writes one URL update for a whole drag, not one per step', async () => {
    const user = userEvent.setup();
    const { router } = await renderClusters();
    await openFilters(user);
    const slider = screen.getByLabelText(SHOW_SLIDER);

    vi.useFakeTimers();

    for (const value of ['41', '48', '55', '60']) {
      fireEvent.change(slider, { target: { value } });
    }

    // Mid-drag: the slider already shows the new value, the URL is untouched.
    expect(slider).toHaveValue('60');
    expect(router.state.location.searchStr).toBe('');

    act(() => vi.advanceTimersByTime(SLIDER_COMMIT_MS));
    vi.useRealTimers();

    // Only the value the drag ended on reaches the URL.
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ n: 60 }),
    );
  });
});

describe('Clusters page: the header help button follows the active viz', () => {
  // jsdom doesn't implement the native <dialog> API, so showModal()/close()
  // are no-ops there; stub them the same way Dialog.test.tsx does.
  beforeEach(() => {
    HTMLDialogElement.prototype.showModal = function (this: HTMLDialogElement) {
      this.setAttribute('open', '');
    };
    HTMLDialogElement.prototype.close = function (this: HTMLDialogElement) {
      this.removeAttribute('open');
      this.dispatchEvent(new Event('close'));
    };
  });

  it('opens the topic matching each viz type, not a fixed one', async () => {
    const user = userEvent.setup();
    await renderClusters();

    // Only the selected viz carries a "?"; the others show nothing to click.
    expect(
      screen.queryByRole('button', { name: 'Help: Treemap' }),
    ).not.toBeInTheDocument();

    await user.click(
      screen.getByRole('button', { name: 'Help: Cluster graph' }),
    );
    expect(
      screen.getByRole('dialog', { name: 'Cluster graph' }),
    ).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Close dialog' }));

    await user.click(screen.getByText('TREEMAP'));
    await user.click(screen.getByRole('button', { name: 'Help: Treemap' }));
    expect(screen.getByRole('dialog', { name: 'Treemap' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Close dialog' }));

    await user.click(screen.getByText('HISTOGRAM'));
    await user.click(
      screen.getByRole('button', { name: 'Help: Cluster distribution' }),
    );
    expect(
      screen.getByRole('dialog', { name: 'Cluster distribution' }),
    ).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Close dialog' }));

    await user.click(screen.getByText('TABLE'));
    await user.click(
      screen.getByRole('button', { name: 'Help: Cluster table' }),
    );
    expect(
      screen.getByRole('dialog', { name: 'Cluster table' }),
    ).toBeInTheDocument();
  });
});

describe('Clusters page: table viz', () => {
  it('renders a row for every cluster in the feed', async () => {
    await renderClustersTable();

    for (const c of clusters) {
      expect(screen.getByText(`#${c.id}`)).toBeInTheDocument();
    }
  });

  it('re-sorts on a header click and pins the sort into the URL', async () => {
    const { user, router } = await renderClustersTable();

    await user.click(screen.getByText('ID'));

    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ k: 'i', d: 'd' }),
    );
  });

  it('sorts by first seen, newest first, and pins the column into the URL', async () => {
    const { user, router } = await renderClustersTable();

    await user.click(screen.getByText('FIRST SEEN'));

    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ k: 's', d: 'd' }),
    );
    expect(rowIds()).toEqual(['#5', '#4', '#3', '#2', '#1']);
  });

  it('filters down to the cluster owning a txid fragment', async () => {
    const { user } = await renderClustersTable();

    await user.type(screen.getByLabelText('Search'), 'a3');

    await waitFor(() => {
      expect(screen.getByText('#3')).toBeInTheDocument();
      expect(screen.queryByText('#1')).not.toBeInTheDocument();
    });
  });

  it('resets the page param when the sort or the query changes', async () => {
    const { user, router } = await renderClustersTable();

    await user.click(screen.getByText('ID'));
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ k: 'i', p: 1 }),
    );

    await user.type(screen.getByLabelText('Search'), 'a2');
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({
        q: 'a2',
        p: 1,
      }),
    );
  });

  it('shows the clicked row in the selected panel', async () => {
    const { user } = await renderClustersTable();

    expect(screen.getByText('select a row to inspect')).toBeInTheDocument();

    await user.click(screen.getByText('#4'));

    await waitFor(() =>
      expect(screen.getByTestId('txid-row')).toHaveTextContent('a4'),
    );
    expect(
      screen.queryByText('select a row to inspect'),
    ).not.toBeInTheDocument();
  });
});

describe('Clusters page: the selected cluster travels in the URL', () => {
  const expectPanelShows = (txid: string) =>
    waitFor(() =>
      expect(screen.getByTestId('txid-row')).toHaveTextContent(txid),
    );

  it('writes the clicked cluster without stacking a history entry', async () => {
    const { user, router } = await renderClustersTable();
    const before = router.history.length;

    await user.click(screen.getByText('#4'));

    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ i: 4 }),
    );
    expect(router.history.length).toBe(before);
  });

  it('opens on the cluster the URL names', async () => {
    await renderClusters(`${WebRoutes.clusters}?v=b&i=2`);
    await expectPanelShows('a2');
  });

  it('shows a named cluster even when it is outside the top-N', async () => {
    // Ten clusters out-rank #1 on fee rate, so SHOW 10 leaves it out.
    const ranked = Array.from({ length: 10 }, (_, k) => ({
      ...clusters[4],
      id: 100 + k,
      chunks: [{ txids: [`b${k}`], tx_count: 1, fee: 96000, vsize: 1200 }],
    }));
    await renderClusters(`${WebRoutes.clusters}?n=10&i=1`);
    sendDelta(ranked);

    await expectPanelShows('a1');
  });

  it('ignores an id the feed does not have', async () => {
    await renderClusters(`${WebRoutes.clusters}?i=999`);
    // As with no selection: circles fall back to the top cluster.
    await expectPanelShows('a5');
  });

  it('opens the table on an empty panel for an id the feed does not have', async () => {
    await renderClusters(`${WebRoutes.clusters}?v=b&i=999`);
    await screen.findByText('#1');
    expect(screen.getByText('select a row to inspect')).toBeInTheDocument();
  });
});

describe('Clusters page: a `t` in the URL shows the snapshot at that instant', () => {
  const AT = '2026-12-01T12:00:00Z';
  // The list leaves member txids out; the cluster route carries them.
  const detail: ClusterRef = {
    id: 77,
    chunks: [{ txids: ['s1', 's2'], tx_count: 2, fee: 700, vsize: 140 }],
    total_vsize: 140,
    total_fee: 700,
    ...seenAt(-30),
  };
  const snapshot: ClusterRef[] = [
    { ...detail, chunks: [{ tx_count: 2, fee: 700, vsize: 140 }] },
  ];

  function json(ok: boolean, body: unknown): Response {
    return {
      ok,
      status: ok ? 200 : 500,
      statusText: ok ? 'OK' : 'Internal Server Error',
      json: () => Promise.resolve(body),
    } as Response;
  }

  function ndjson(...events: ClusterSnapshotEvent[]): string {
    return events.map((event) => `${JSON.stringify(event)}\n`).join('');
  }

  const wholeSnapshot = ndjson(
    { event: 'total', payload: 1 },
    { event: 'clusters', payload: snapshot },
    { event: 'done' },
  );

  function stubSnapshotFetch(
    list: () => Response = () => new Response(wholeSnapshot),
    detailOk = true,
  ): Mock {
    const fetchMock = vi.fn((url: string) =>
      Promise.resolve(
        url.includes('/clusters?')
          ? list()
          : url.includes('/clusters/77?')
            ? json(detailOk, detail)
            : lookupResponse({ found: [], missing: [] }),
      ),
    );
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  it('asks the api for that instant instead of following the live feed', async () => {
    const fetchMock = stubSnapshotFetch();
    await renderClusters(`${WebRoutes.clusters}?v=b&t=${AT}`);

    await screen.findByText('#77');
    expect(screen.queryByText('#1')).not.toBeInTheDocument();
    expect(fetchMock.mock.calls.map(([url]) => url)).toContainEqual(
      expect.stringContaining(
        `/clusters?at=${encodeURIComponent('2026-12-01T12:00:00.000Z')}`,
      ),
    );
    expect(deltaHandler).toBeNull();
    expect(screen.getByText(/SNAPSHOT AT/)).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: 'Pause live stream' }),
    ).not.toBeInTheDocument();
  });

  it('fetches the selected cluster whole and looks up its txids', async () => {
    const fetchMock = stubSnapshotFetch();
    await renderClusters(`${WebRoutes.clusters}?t=${AT}`);

    await waitFor(() =>
      expect(
        fetchMock.mock.calls
          .map(([url]) => url as string)
          .filter((url) => url.includes('/transactions?'))
          .map(requestedTxids),
      ).toEqual([['s1', 's2']]),
    );
    expect(fetchMock.mock.calls.map(([url]) => url)).toContainEqual(
      expect.stringContaining(
        `/clusters/77?at=${encodeURIComponent('2026-12-01T12:00:00.000Z')}`,
      ),
    );
  });

  it('says so when the selected cluster fails to load', async () => {
    stubSnapshotFetch(undefined, false);
    await renderClusters(`${WebRoutes.clusters}?t=${AT}`);

    expect(
      await screen.findByText('failed to load cluster'),
    ).toBeInTheDocument();
  });

  it('fetches each cluster once, showing no other while it loads', async () => {
    const ids = [77, 78];
    let answer78!: () => void;
    const answering78 = new Promise<void>((resolve) => {
      answer78 = resolve;
    });
    const list = ndjson(
      { event: 'total', payload: ids.length },
      { event: 'clusters', payload: ids.map((id) => ({ ...snapshot[0], id })) },
      { event: 'done' },
    );
    const fetchMock = vi.fn(async (url: string) => {
      if (url.includes('/clusters?')) return new Response(list);
      if (url.includes('/transactions?')) {
        return lookupResponse({
          found: requestedTxids(url).map((txid) => tx(txid)),
          missing: [],
        });
      }
      const id = Number(/clusters\/(\d+)/.exec(url)?.[1]);
      if (id === 78) await answering78;
      return json(true, {
        ...detail,
        id,
        chunks: [{ ...detail.chunks[0], txids: [`${id}a`, `${id}b`] }],
      });
    });
    vi.stubGlobal('fetch', fetchMock);
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?v=b&t=${AT}`);
    const open = async (id: number) =>
      user.click(await screen.findByRole('cell', { name: `#${id}` }));
    const shows = (id: number) =>
      waitFor(() =>
        expect(screen.getAllByTestId('txid-row')[0]).toHaveTextContent(
          `${id}a`,
        ),
      );

    await open(77);
    await shows(77);
    await open(78);
    expect(screen.getByText('loading cluster...')).toBeInTheDocument();
    expect(screen.queryByTestId('txid-row')).not.toBeInTheDocument();
    answer78();
    await shows(78);
    for (const id of ids) {
      await open(id);
      await shows(id);
    }

    const paths = fetchMock.mock.calls.map(([url]) => url);
    expect(paths.filter((url) => url.includes('/clusters/'))).toHaveLength(2);
    expect(
      paths.filter((url) => url.includes('/transactions?')).map(requestedTxids),
    ).toEqual([
      ['77a', '77b'],
      ['78a', '78b'],
    ]);
  });

  it('counts txs from the list and searches the table by id only', async () => {
    stubSnapshotFetch();
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?v=b&t=${AT}`);
    await screen.findByText('#77');

    const row = screen.getByText('#77').closest('tr');
    expect(row).not.toBeNull();
    expect(within(row as HTMLElement).getByText('2')).toBeInTheDocument();
    expect(screen.getByLabelText('Search')).toHaveAttribute(
      'placeholder',
      'search id...',
    );
    await user.type(screen.getByLabelText('Search'), '77');
    expect(screen.getByText('#77')).toBeInTheDocument();
  });

  it('shows how much has arrived, and the clusters only once all have', async () => {
    let body!: ReadableStreamDefaultController<Uint8Array>;
    const send = (text: string) =>
      act(async () => body.enqueue(new TextEncoder().encode(text)));
    stubSnapshotFetch(
      () =>
        new Response(
          new ReadableStream<Uint8Array>({
            start(controller) {
              body = controller;
            },
          }),
        ),
    );
    await renderClusters(`${WebRoutes.clusters}?v=b&t=${AT}`);

    const bar = await screen.findByRole('progressbar');
    expect(bar).not.toHaveAttribute('aria-valuenow');
    expect(screen.getByText('finding clusters...')).toBeInTheDocument();

    await send(
      ndjson(
        { event: 'total', payload: 2 },
        { event: 'clusters', payload: snapshot },
      ),
    );
    expect(await screen.findByText('1 / 2')).toBeInTheDocument();
    expect(bar).toHaveAttribute('aria-valuenow', '1');
    expect(screen.queryByText('#77')).not.toBeInTheDocument();

    await send(
      ndjson(
        { event: 'clusters', payload: [{ ...snapshot[0], id: 78 }] },
        { event: 'done' },
      ),
    );
    await act(async () => body.close());
    expect(await screen.findByText('#77')).toBeInTheDocument();
    expect(screen.getByText('#78')).toBeInTheDocument();
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument();
  });

  it.each([
    ['the request fails', () => new Response(null, { status: 500 })],
    [
      'the list stops before its end',
      () =>
        new Response(
          ndjson(
            { event: 'total', payload: 1 },
            { event: 'clusters', payload: snapshot },
          ),
        ),
    ],
  ])('says so, with no clusters, when %s', async (_case, list) => {
    stubSnapshotFetch(list);
    await renderClusters(`${WebRoutes.clusters}?v=b&t=${AT}`);

    expect(await screen.findByText(/FAILED TO LOAD/)).toBeInTheDocument();
    expect(screen.queryByText('#77')).not.toBeInTheDocument();
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument();
  });

  it('goes back to the live feed and drops `t` from the URL', async () => {
    stubSnapshotFetch();
    const user = userEvent.setup();
    const { router } = await renderClusters(
      `${WebRoutes.clusters}?v=b&t=${AT}`,
    );
    await screen.findByText('#77');

    await user.click(screen.getByRole('button', { name: '[GO LIVE]' }));

    await waitFor(() =>
      expect(router.state.location.search).toEqual({ v: 'b' }),
    );
    sendDelta(clusters);
    await screen.findByText('#1');
    expect(screen.queryByText('#77')).not.toBeInTheDocument();
  });
});

describe('Clusters page: pausing the live feed pins its instant as `t`', () => {
  const PAUSED_AT = '2026-12-14T22:31:07.640Z';

  async function pauseAt(iso: string) {
    const fetchMock = stubTxLookupFetch();
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date(iso));
    const user = userEvent.setup();
    const utils = await openClustersTable();
    await user.click(screen.getByRole('button', { name: 'Pause live stream' }));
    return { ...utils, user, fetchMock };
  }

  it('writes the pause instant and stays on the frozen feed', async () => {
    const { router, fetchMock } = await pauseAt(PAUSED_AT);

    await waitFor(() =>
      expect(router.state.location.search).toEqual({ v: 'b', t: PAUSED_AT }),
    );
    expect(screen.getByText(/PAUSED/)).toBeInTheDocument();
    expect(screen.queryByText(/SNAPSHOT AT/)).not.toBeInTheDocument();
    sendDelta([{ ...clusters[0], id: 9 }]);
    expect(screen.queryByText('#9')).not.toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('drops `t` on resume', async () => {
    const { router, user } = await pauseAt(PAUSED_AT);
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ t: PAUSED_AT }),
    );

    await user.click(
      screen.getByRole('button', { name: 'Resume live stream' }),
    );

    await waitFor(() =>
      expect(router.state.location.search).toEqual({ v: 'b' }),
    );
  });
});

describe('Clusters page: the SINGLETONS toggle', () => {
  const EXCLUDE = { name: 'Exclude singleton clusters' } as const;
  const INCLUDE = { name: 'Include singleton clusters' } as const;

  const expectHeaderCount = (n: number) =>
    expect(
      screen.getByText('SHOWING ALL', { exact: false, selector: 'div' }),
    ).toHaveTextContent(`SHOWING ALL ${n} CLUSTERS`);

  /** The five singleton fixtures plus one cluster that holds two txs. */
  async function renderWithAMultiTxCluster() {
    const utils = await renderClustersTable();
    sendDelta([
      {
        id: 6,
        chunks: [{ txids: ['f1', 'f2'], tx_count: 2, fee: 2000, vsize: 400 }],
        total_vsize: 400,
        total_fee: 2000,
        ...seenAt(6),
      },
    ]);
    await screen.findByText('#6');
    return utils;
  }

  it('includes singletons by default', async () => {
    const { user } = await renderWithAMultiTxCluster();
    await openFilters(user);

    expect(screen.getByRole('button', EXCLUDE)).toHaveAttribute(
      'aria-pressed',
      'true',
    );
    expectHeaderCount(6);
  });

  it('drops single-tx clusters from the table and the header count when off', async () => {
    const { user } = await renderWithAMultiTxCluster();
    await openFilters(user);

    await user.click(screen.getByRole('button', EXCLUDE));

    await waitFor(() => {
      expectHeaderCount(1);
      expect(screen.queryByText('#1')).not.toBeInTheDocument();
    });
    expect(screen.getByText('#6')).toBeInTheDocument();
  });

  it('pins the choice into the URL', async () => {
    const { user, router } = await renderWithAMultiTxCluster();
    await openFilters(user);

    await user.click(screen.getByRole('button', EXCLUDE));
    await waitFor(() =>
      expect(router.state.location.search).toMatchObject({ g: 0 }),
    );
  });

  it('opens with singletons hidden when the URL says so', async () => {
    const user = userEvent.setup();
    await renderClusters(`${WebRoutes.clusters}?v=b&g=0`);
    await openFilters(user);

    expect(await screen.findByRole('button', INCLUDE)).toHaveAttribute(
      'aria-pressed',
      'false',
    );
    // Every fixture is a singleton, so hiding them empties the feed.
    expectHeaderCount(0);
    expect(screen.queryByText('#1')).not.toBeInTheDocument();
  });
});

/** The cluster ids of the table's body rows, in the order they are rendered. */
function rowIds(): string[] {
  return screen
    .getAllByRole('row')
    .slice(1)
    .map((row) => within(row).getByText(/^#\d+$/).textContent ?? '');
}

async function openClustersTable() {
  const user = userEvent.setup();
  const utils = await renderClusters(`${WebRoutes.clusters}?v=b`);
  await screen.findByText('#1');
  return { user, ...utils };
}

/** Every /transactions request so far, as the txid batch each one asked for. */
function requestedBatches(fetchMock: Mock): string[][] {
  return fetchMock.mock.calls.map(([url]) => requestedTxids(url as string));
}

/**
 * Answers each lookup with a complete row per requested txid -- an incomplete
 * one is deliberately retried by the cache, which would confuse "did revisiting
 * a cluster refetch it?".
 */
function stubTxLookupFetch(): Mock {
  const fetchMock = vi.fn((url: string) =>
    Promise.resolve(
      lookupResponse({
        found: requestedTxids(url).map((txid) => tx(txid)),
        missing: [],
      }),
    ),
  );
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

describe('Clusters page: revisiting a cluster reuses its cached transactions', () => {
  it('fetches each cluster once, however often the selection comes back to it', async () => {
    const fetchMock = stubTxLookupFetch();
    const { user } = await openClustersTable();

    // Nothing is selected on arrival, so nothing has been asked for yet.
    expect(fetchMock).not.toHaveBeenCalled();

    await user.click(screen.getByText('#1'));
    await waitFor(() => expect(requestedBatches(fetchMock)).toEqual([['a1']]));

    await user.click(screen.getByText('#2'));
    await waitFor(() =>
      expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2']]),
    );

    await user.click(screen.getByText('#3'));
    await waitFor(() =>
      expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2'], ['a3']]),
    );

    // Back over the same three, twice around: every txid is already cached, so
    // the round trip must cost nothing.
    for (const id of ['#1', '#2', '#3', '#1', '#2', '#3']) {
      await user.click(screen.getByText(id));
    }

    // The panel really is showing #3 again -- the clicks landed, they just
    // didn't fetch.
    await waitFor(() =>
      expect(screen.getByTestId('txid-row')).toHaveTextContent('a3'),
    );
    expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2'], ['a3']]);
  });

  it('fetches only the transaction that arrived while the cluster was away', async () => {
    const fetchMock = stubTxLookupFetch();
    const { user } = await openClustersTable();

    await user.click(screen.getByText('#1'));
    await waitFor(() => expect(requestedBatches(fetchMock)).toEqual([['a1']]));

    await user.click(screen.getByText('#2'));
    await waitFor(() =>
      expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2']]),
    );

    // A cluster delta adds a transaction to #1 while #2 is the selected one.
    sendDelta([
      {
        ...clusters[0],
        chunks: [{ txids: ['a1', 'a1b'], tx_count: 2, fee: 1800, vsize: 320 }],
        total_vsize: 320,
        total_fee: 1800,
      },
    ]);

    // The delta alone changes nothing for the cluster on screen.
    expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2']]);

    await user.click(screen.getByText('#1'));

    // Only the newly arrived txid is asked for; the cached 'a1' is reused.
    await waitFor(() =>
      expect(requestedBatches(fetchMock)).toEqual([['a1'], ['a2'], ['a1b']]),
    );
    await waitFor(() =>
      expect(screen.getAllByTestId('txid-row')).toHaveLength(2),
    );
  });
});

describe('Clusters page: the DAG panel caption is fixed, not page-selectable', () => {
  it('stays on vsize/fee-rate when SIZE/COLOR BY changes', async () => {
    const { user } = await renderClustersTable();
    await user.click(screen.getByText('#1'));

    await user.click(screen.getByText('TREEMAP'));

    const caption =
      'SIZE vsize · COLOR fee-rate · BOX chunk · STRIP chunks in mining order';
    await waitFor(() =>
      expect(
        screen.getByText((_content, el) => el?.textContent === caption),
      ).toBeInTheDocument(),
    );

    await openFilters(user);
    await user.selectOptions(screen.getByLabelText('SIZE/COLOR BY'), 'txs');

    expect(
      screen.getByText((_content, el) => el?.textContent === caption),
    ).toBeInTheDocument();
  });
});
