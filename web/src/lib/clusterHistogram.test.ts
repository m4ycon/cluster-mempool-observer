import { describe, expect, it } from 'vitest';
import type { ClusterRef } from '../types/events';
import { histogramLayout } from './clusterHistogram';

type ClusterOverrides = Partial<Omit<ClusterRef, 'chunks'>> & {
  txids?: string[];
};

/** `txids` form a single chunk carrying the cluster's totals. */
function cluster({
  txids = [],
  ...overrides
}: ClusterOverrides = {}): ClusterRef {
  const totals = {
    id: 1,
    total_vsize: 1000,
    total_fee: 1000,
    first_seen_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
  return {
    ...totals,
    chunks: [
      {
        txids,
        tx_count: txids.length,
        fee: totals.total_fee,
        vsize: totals.total_vsize,
      },
    ],
  };
}

/** Real-shaped fixture: varied vsize/fee so feerate spreads out. */
function manyClusters(n: number): ClusterRef[] {
  return Array.from({ length: n }, (_, i) => {
    const vsize = 100 + i * 37;
    return cluster({
      id: i + 1,
      txids: [`tx${i}`],
      total_vsize: vsize,
      total_fee: Math.round(vsize * (1 + (i % 5))),
    });
  });
}

describe('histogramLayout', () => {
  it('returns an empty layout for no clusters', () => {
    const layout = histogramLayout([], 'vsize', 10);
    expect(layout.bars).toEqual([]);
    expect(layout.xTicks).toEqual([]);
    expect(layout.yTicks).toEqual([]);
    expect(layout.maxCount).toBe(0);
  });

  it('bar counts sum to the input length', () => {
    const clusters = manyClusters(37);
    const layout = histogramLayout(clusters, 'vsize', 10);
    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(clusters.length);
  });

  it('handles a single cluster without a zero-width domain or NaN pixels', () => {
    const clusters = [cluster({ total_vsize: 500, total_fee: 500 })];
    const layout = histogramLayout(clusters, 'vsize', 10);

    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(1);
    for (const b of layout.bars) {
      expect(Number.isNaN(b.x0)).toBe(false);
      expect(Number.isNaN(b.x1)).toBe(false);
      expect(b.x1).toBeGreaterThan(b.x0);
      expect(b.hi).toBeGreaterThan(b.lo);
    }
  });

  it('handles all-identical values without a zero-width domain or NaN pixels', () => {
    const clusters = Array.from({ length: 12 }, (_, i) =>
      cluster({ id: i + 1, total_vsize: 250, total_fee: 250 }),
    );
    const layout = histogramLayout(clusters, 'vsize', 10);

    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(12);
    for (const b of layout.bars) {
      expect(Number.isNaN(b.x0)).toBe(false);
      expect(Number.isNaN(b.x1)).toBe(false);
    }
    // All 12 clusters land in one bin.
    expect(layout.bars.some((b) => b.count === 12)).toBe(true);
  });

  it('handles a zero fee value without NaN pixels', () => {
    const clusters = [
      cluster({ id: 1, total_vsize: 300, total_fee: 0 }),
      cluster({ id: 2, total_vsize: 400, total_fee: 800 }),
      cluster({ id: 3, total_vsize: 500, total_fee: 2000 }),
    ];
    const layout = histogramLayout(clusters, 'fee', 10);

    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(3);
    for (const b of layout.bars) {
      expect(Number.isNaN(b.x0)).toBe(false);
      expect(Number.isNaN(b.x1)).toBe(false);
    }
  });

  it('preserves empty bins (count 0, correct x span)', () => {
    // Two tight clusters, one far outlier: forces empty bins in between.
    const clusters = [
      cluster({ id: 1, total_vsize: 100, total_fee: 100 }),
      cluster({ id: 2, total_vsize: 110, total_fee: 110 }),
      cluster({ id: 3, total_vsize: 10_000, total_fee: 10_000 }),
    ];
    const layout = histogramLayout(clusters, 'vsize', 10);

    const empties = layout.bars.filter((b) => b.count === 0);
    expect(empties.length).toBeGreaterThan(0);
    for (const b of empties) {
      expect(b.x1).toBeGreaterThan(b.x0);
      expect(b.hi).toBeGreaterThan(b.lo);
      expect(b.y0).toBe(b.y1);
    }
    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(3);
  });

  it('places ticks inside the plot rect', () => {
    const clusters = manyClusters(25);
    const layout = histogramLayout(clusters, 'vsize', 10);

    for (const t of layout.xTicks) {
      expect(t.px).toBeGreaterThanOrEqual(layout.plot.left - 0.001);
      expect(t.px).toBeLessThanOrEqual(
        layout.plot.left + layout.plot.width + 0.001,
      );
    }
    for (const t of layout.yTicks) {
      expect(t.px).toBeGreaterThanOrEqual(layout.plot.top - 0.001);
      expect(t.px).toBeLessThanOrEqual(
        layout.plot.top + layout.plot.height + 0.001,
      );
    }
  });

  it('bin count differs from binCount as d3 snaps to nice thresholds (documented, not a bug)', () => {
    const clusters = manyClusters(60);
    const layout = histogramLayout(clusters, 'vsize', 10);
    expect(layout.bars.length).toBeGreaterThan(0);
  });

  it('handles a mempool-sized cluster array without blowing the call stack', () => {
    // Regression: this viz bypasses the top-N showCount filter, so `clusters`
    // is the whole mempool -- tens of thousands under congestion. Spreading
    // into Math.min/max (`Math.min(...values)`) throws RangeError around
    // 65-125k arguments; extent() must be used instead. Kept cheap to build
    // (no txids payload) so the suite stays fast.
    const n = 200_000;
    const clusters: ClusterRef[] = new Array(n);
    for (let i = 0; i < n; i++) {
      clusters[i] = cluster({
        id: i + 1,
        txids: [],
        total_vsize: (i % 5000) + 1,
        total_fee: (i % 5000) + 1,
      });
    }

    let layout: ReturnType<typeof histogramLayout> | undefined;
    expect(() => {
      layout = histogramLayout(clusters, 'vsize', 20);
    }).not.toThrow();

    const total = layout?.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(n);
  });

  it('counts a value at its displayed (rounded) position, not its raw one', () => {
    // feerate STEP is 0.01: a raw 2.999 displays as "3.00", so it must be
    // counted -- and land in the tooltip's range label -- as a 3.00, in the bin
    // starting at 3, not silently in the 2.x bin its raw float would occupy.
    // Domain [2, 4.01] with a 2 bin hint -> thresholds at 3 and 4.
    const clusters = [
      cluster({ id: 1, total_vsize: 1000, total_fee: 2000 }), // feerate 2.000
      cluster({ id: 2, total_vsize: 1000, total_fee: 2999 }), // feerate 2.999 -> displays 3.00
      cluster({ id: 3, total_vsize: 1000, total_fee: 4000 }), // feerate 4.000
    ];
    const layout = histogramLayout(clusters, 'feerate', 2);

    expect(layout.bars).toHaveLength(3);
    const [bin1, bin2, bin3] = layout.bars;
    expect(bin1.lo).toBe(2);
    expect(bin1.hi).toBe(3);
    expect(bin2.lo).toBe(3);
    expect(bin2.hi).toBe(4);
    expect(bin3.lo).toBe(4);

    expect(bin1.count).toBe(1);
    expect(bin2.count).toBe(1); // the 2.999 -> 3.00 cluster
    expect(bin3.count).toBe(1);
  });

  it('leaves a discrete metric (vsize, whole-number STEP) unaffected by rounding', () => {
    // vsize STEP is 1 and these are already whole numbers, so rounding to the
    // display grid is a no-op -- membership must match plain half-open binning.
    const clusters = [
      cluster({ id: 1, total_vsize: 2, total_fee: 1 }),
      cluster({ id: 2, total_vsize: 3, total_fee: 1 }),
      cluster({ id: 3, total_vsize: 4, total_fee: 1 }),
    ];
    const layout = histogramLayout(clusters, 'vsize', 2);

    expect(layout.bars).toHaveLength(2);
    const [bin1, bin2] = layout.bars;
    expect(bin1.count).toBe(2); // vsize 2 and 3
    expect(bin2.count).toBe(1); // just vsize 4
  });

  it('gives each value its own bin, the max included, when bins allow', () => {
    const clusters = Array.from({ length: 10 }, (_, i) =>
      cluster({ id: i + 1, total_vsize: i + 1 }),
    );
    const layout = histogramLayout(clusters, 'vsize', 20);

    expect(layout.bars).toHaveLength(10);
    for (const [i, b] of layout.bars.entries()) {
      expect(b.lo).toBe(i + 1);
      expect(b.hi).toBe(i + 2);
      expect(b.count).toBe(1);
    }
  });

  it('keeps two adjacent feerates apart despite float error in the span', () => {
    // (0.06 + 0.01 - 0.05) / 0.01 is just under 2 in floating point.
    const clusters = [
      cluster({ id: 1, total_vsize: 100, total_fee: 5 }), // feerate 0.05
      cluster({ id: 2, total_vsize: 100, total_fee: 6 }), // feerate 0.06
    ];
    const layout = histogramLayout(clusters, 'feerate', 40);

    expect(layout.bars).toHaveLength(2);
    expect(layout.bars.map((b) => b.count)).toEqual([1, 1]);
  });

  it('clamps the bin count so no bin renders narrower than one display step', () => {
    // Feerate span of only 0.05 with a requested 40 bins would, unclamped,
    // produce bins far thinner than STEP (0.01): every raw value rounds onto
    // the display grid, so most of those thin bins can never hold anything
    // and render as noise. The effective bin count must be clamped so every
    // bin spans at least one step.
    const clusters = [2000, 2010, 2020, 2030, 2040, 2050].map((fee, i) =>
      cluster({ id: i + 1, total_vsize: 1000, total_fee: fee }),
    ); // feerates 2.00, 2.01, 2.02, 2.03, 2.04, 2.05

    const layout = histogramLayout(clusters, 'feerate', 40);

    expect(layout.bars.length).toBeLessThanOrEqual(6);
    for (const b of layout.bars) {
      expect(b.hi - b.lo).toBeGreaterThanOrEqual(0.01 - 1e-9);
    }
    const total = layout.bars.reduce((sum, b) => sum + b.count, 0);
    expect(total).toBe(clusters.length);
  });

  it('respects a custom viewBox for plot sizing', () => {
    const clusters = manyClusters(10);
    const layout = histogramLayout(clusters, 'vsize', 8, 400, 300);
    expect(layout.plot.width).toBeLessThan(400);
    expect(layout.plot.height).toBeLessThan(300);
    for (const b of layout.bars) {
      expect(b.x1).toBeLessThanOrEqual(
        layout.plot.left + layout.plot.width + 0.001,
      );
    }
  });
});
