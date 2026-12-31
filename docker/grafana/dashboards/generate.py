#!/usr/bin/env python3

"""Emits the provisioned Grafana dashboards. One per subsystem.

    python3 docker/grafana/dashboards/generate.py   # from the repo root

The JSON is checked in, but edit here: this owns the gridPos arithmetic.
"""
import json
import os

DS = {"type": "prometheus", "uid": "prometheus"}
OUT_DIR = "docker/grafana/dashboards"

# Tables follow the time picker rather than a hardcoded window.
RANGE = "$__range"

# Averaging window for the CPU rates. Wide enough that one 5s sample landing
# between ticks cannot swing the line.
CPU_WINDOW = "5m"

# `process_*` is the name every process exporter uses, Prometheus's self-scrape
# included -- unscoped, panels draw its Go process alongside the api's.
API_JOB = '{job="mempool-observer"}'


class Dashboard:
    """Accumulates panels, tracking the grid cursor so gridPos stays implicit."""

    def __init__(self, uid, title, description, tag):
        self.uid = uid
        self.title = title
        self.description = description
        self.tag = tag
        self.panels = []
        self.next_id = 1
        self.y = 0

    def pid(self):
        self.next_id += 1
        return self.next_id

    def place(self, panel, x, w, h):
        panel["gridPos"] = {"h": h, "w": w, "x": x, "y": self.y}
        self.panels.append(panel)
        # Advance only once the row is full, so side-by-side panels share a y.
        if x + w >= 24:
            self.y += h

    def row(self, title):
        self.place(
            {
                "id": self.pid(),
                "type": "row",
                "title": title,
                "collapsed": False,
                "panels": [],
            },
            x=0,
            w=24,
            h=1,
        )

    def graph(self, title, queries, unit="short", description="", x=0, w=12, h=8):
        self.place(
            {
                "id": self.pid(),
                "type": "timeseries",
                "title": title,
                "description": description,
                "datasource": DS,
                "fieldConfig": {
                    "defaults": {
                        "unit": unit,
                        "custom": {
                            "lineWidth": 1,
                            "fillOpacity": 8,
                            "showPoints": "never",
                            "axisSoftMin": 0,
                        },
                    },
                    "overrides": [],
                },
                "options": {
                    "legend": {
                        "displayMode": "table",
                        "placement": "bottom",
                        "showLegend": True,
                        "calcs": ["mean", "max"],
                    },
                    "tooltip": {"mode": "multi", "sort": "desc"},
                },
                "targets": [
                    {
                        "datasource": DS,
                        "refId": chr(65 + i),
                        "expr": expr,
                        "legendFormat": legend,
                    }
                    for i, (expr, legend) in enumerate(queries)
                ],
            },
            x,
            w,
            h,
        )

    def rate_graph(self, title, queries, unit="opm", description="", x=0, w=12, h=8):
        """Per-minute rate graph.

        Events here arrive a few times a minute, so per-second rates read as
        0.017. `queries` pass plain per-second rates; the x60 lives here so the
        factor and the unit cannot drift apart.
        """
        self.graph(
            title,
            [(f"60 * ({expr})", legend) for expr, legend in queries],
            unit=unit,
            description=description,
            x=x,
            w=w,
            h=h,
        )

    def stat(
        self,
        title,
        queries,
        unit="short",
        description="",
        x=0,
        w=12,
        h=8,
        thresholds=None,
        instant=False,
    ):
        """`instant` for a total over the time picker's range, where a sparkline
        of rolling totals would mean nothing."""
        defaults = {"unit": unit}
        if thresholds is not None:
            defaults["thresholds"] = thresholds
        self.place(
            {
                "id": self.pid(),
                "type": "stat",
                "title": title,
                "description": description,
                "datasource": DS,
                "fieldConfig": {"defaults": defaults, "overrides": []},
                "options": {
                    "reduceOptions": {
                        "calcs": ["lastNotNull"],
                        "fields": "",
                        "values": False,
                    },
                    "colorMode": "value",
                    "graphMode": "none" if instant else "area",
                    "textMode": "auto",
                },
                "targets": [
                    {
                        "datasource": DS,
                        "refId": chr(65 + i),
                        "expr": expr,
                        "legendFormat": legend,
                        **({"instant": True, "range": False} if instant else {}),
                    }
                    for i, (expr, legend) in enumerate(queries)
                ],
            },
            x,
            w,
            h,
        )

    def table(self, title, sources, slow, description="", h=9):
        """Latency table: a row per operation, a column per statistic.

        `sources` is (metric, display_name, labels), `labels` being a name, a
        tuple, or None. One source keys rows by its own labels; several union
        into an `operation` column. List every label the metric carries or the
        aggregation merges unrelated rows -- see `check_labels`.

        `slow` is the seconds at which these operations are bad, per table
        because 50ms is a slow query and a fine block reconciliation.
        """
        for metric, _, labels in sources:
            check_labels(metric, labels)

        single = len(sources) == 1 and sources[0][2] is not None
        targets = []
        for i, (stat_name, build) in enumerate(STATS):
            if single:
                metric, _, labels = sources[0]
                expr = build(metric, as_list(labels))
            else:
                expr = "\n  or\n".join(
                    as_operation(build(metric, as_list(labels)), name, labels)
                    for metric, name, labels in sources
                )
            if stat_name != "calls":
                # No samples in range means NaN quantiles and a 0/0 mean, which
                # no colour scale can place and so render as healthy. Every NaN
                # comparison is false, `>=` included, so this drops them while
                # keeping a genuine zero.
                expr = f"({expr}) >= 0"
            targets.append(
                {
                    "datasource": DS,
                    "refId": chr(65 + i),
                    "expr": expr,
                    "instant": True,
                    "range": False,
                    "format": "table",
                }
            )

        self.place(
            {
                "id": self.pid(),
                "type": "table",
                "title": title,
                "description": description,
                "datasource": DS,
                "fieldConfig": {
                    "defaults": {
                        "unit": "s",
                        "decimals": 4,
                        "min": 0,
                        # For a stat missing on a row that survives elsewhere.
                        "noValue": "-",
                        # Absolute, not data-derived: a relative scale answers
                        # "which is slowest", never "is this bad".
                        "color": {"mode": "thresholds"},
                        "thresholds": thresholds(slow),
                        "custom": {
                            "align": "auto",
                            "filterable": True,
                            # `basic` fills with the threshold colour;
                            # `gradient` shades within one and blurs the steps.
                            "cellOptions": {"type": "color-background", "mode": "basic"},
                        },
                    },
                    "overrides": [
                        {
                            # Not a duration: shading would read as
                            # "busiest is worst".
                            "matcher": {"id": "byName", "options": "calls"},
                            "properties": [
                                {"id": "unit", "value": "short"},
                                {"id": "decimals", "value": 0},
                                {"id": "color", "value": {"mode": "fixed", "fixedColor": "text"}},
                                {
                                    "id": "custom.cellOptions",
                                    "value": {"type": "auto"},
                                },
                                {
                                    "id": "thresholds",
                                    "value": {
                                        "mode": "absolute",
                                        "steps": [{"color": "text", "value": None}],
                                    },
                                },
                            ],
                        }
                    ],
                },
                "options": {
                    "showHeader": True,
                    # Slowest first: finding it is the reason to open the panel.
                    "sortBy": [{"displayName": "p95", "desc": True}],
                },
                "transformations": [
                    # Before the merge: a differing Time column would split one
                    # operation across rows.
                    {
                        "id": "filterFieldsByName",
                        "options": {"exclude": {"names": ["Time"]}},
                    },
                    {"id": "merge", "options": {}},
                    {
                        "id": "organize",
                        "options": {
                            "renameByName": {
                                f"Value #{chr(65 + i)}": stat_name
                                for i, (stat_name, _) in enumerate(STATS)
                            }
                        },
                    },
                ],
                "targets": targets,
            },
            x=0,
            w=24,
            h=h,
        )

    def write(self):
        doc = {
            "uid": self.uid,
            "title": self.title,
            "description": self.description,
            "tags": ["mempool-observer", self.tag],
            "timezone": "browser",
            "editable": True,
            "schemaVersion": 39,
            "version": 1,
            "refresh": "5m",
            "time": {"from": "now-24h", "to": "now"},
            "graphTooltip": 1,
            # Tag-driven: a new dashboard joins the dropdown by existing.
            "links": [
                {
                    "type": "dashboards",
                    "title": "Dashboards",
                    "tags": ["mempool-observer"],
                    "asDropdown": True,
                    "includeVars": False,
                    "keepTime": True,
                    "icon": "external link",
                }
            ],
            "panels": self.panels,
        }
        path = os.path.join(OUT_DIR, f"{self.uid}.json")
        with open(path, "w") as f:
            json.dump(doc, f, indent=2)
            f.write("\n")
        return path, len(self.panels)


# ------------------------------------------------------------ colour scale


def thresholds(slow):
    """Four steps from one budget: quarter fine, half worth noticing, over red."""
    return {
        "mode": "absolute",
        "steps": [
            {"color": "green", "value": None},
            {"color": "yellow", "value": round(slow * 0.25, 6)},
            {"color": "orange", "value": round(slow * 0.5, 6)},
            {"color": "red", "value": slow},
        ],
    }


# ------------------------------------------------------------ query builders


# Seconds at which an operation is a problem, one tier per class of work.
# Tables group by budget, not subsystem: Grafana thresholds are per column, so
# mixing a pool checkout with a mempool delta leaves the fast one 500x too loose.
FAST = 0.05  # in-memory work and a pool checkout
QUERY = 0.25  # one indexed statement or batched write
REQUEST = 1.0 # an HTTP handler reading a snapshot
PIPELINE = 1.0  # applying one delta or resyncing its clusters
NODE = 2.0  # a round trip to Bitcoin Core
STARTUP = 5.0  # replaying 15 days of deltas, once per process

# Labels each table histogram carries. Grouping by fewer merges unrelated rows:
# `db_query_seconds` by `op` alone folds three repositories' `insert` into one.
METRIC_LABELS = {
    "axum_http_requests_duration_seconds": {"method", "status", "endpoint"},
    "db_query_seconds": {"repo", "op"},
    "db_pool_acquire_seconds": set(),
    "mempool_ledger_flush_seconds": set(),
    "cluster_sync_seconds": {"stage"},
    "cluster_confirm_mined_seconds": {"stage"},
    "cluster_confirm_mined_stage_seconds": {"stage"},
    "cluster_snapshot_build_seconds": set(),
    "home_stats_seconds": set(),
    "bootstrap_stage_seconds": {"stage"},
    "rpc_call_seconds": {"method"},
    "watcher_poll_seconds": {"subject"},
    "zmq_message_handle_seconds": {"subject"},
}

# Folds that are wanted. HTTP latency is per endpoint whatever the verb and
# status; the status breakdown has its own panel.
FOLDED_ON_PURPOSE = {
    "axum_http_requests_duration_seconds": {"method", "status"},
}


def check_labels(metric, labels):
    """Fails the build when a table would silently merge distinct rows."""
    expected = METRIC_LABELS[metric]
    grouped = set(as_list(labels) or [])
    dropped = expected - grouped - FOLDED_ON_PURPOSE.get(metric, set())
    assert not dropped, (
        f"{metric}: table groups by {sorted(grouped) or 'nothing'} but the metric "
        f"carries {sorted(expected)} -- {sorted(dropped)} would be merged away. "
        f"Add them, or declare the fold in FOLDED_ON_PURPOSE."
    )
    assert not grouped - expected, (
        f"{metric}: table groups by {sorted(grouped - expected)}, which the metric "
        f"does not carry"
    )


def as_list(labels):
    """Normalises a label name, tuple of names, or None into a list."""
    if labels is None:
        return None
    return [labels] if isinstance(labels, str) else list(labels)


def quantile_expr(q, metric, by):
    labels = ", ".join((list(by) if by else []) + ["le"])
    return f"histogram_quantile({q}, sum by ({labels}) (rate({metric}_bucket[{RANGE}])))"


def mean_expr(metric, by):
    grouping = f"sum by ({', '.join(by)})" if by else "sum"
    return (
        f"{grouping} (rate({metric}_sum[{RANGE}])) "
        f"/ {grouping} (rate({metric}_count[{RANGE}]))"
    )


def calls_expr(metric, by):
    grouping = f"sum by ({', '.join(by)})" if by else "sum"
    # `increase` extrapolates, so a once-per-start counter yields a fraction near
    # a range edge -- rounded, that showed 0 beside real latency. Ceiling keeps the
    # count from contradicting the quantiles, at the cost of one on busy rows.
    return f"ceil({grouping} (increase({metric}_count[{RANGE}])))"


def as_operation(expr, name, src_labels=None):
    """Relabels a series so unrelated histograms share one table.

    The outer aggregation drops the original label: each group holds one series,
    so the sum is that series' value.
    """
    src_labels = as_list(src_labels)
    if src_labels:
        # Folding several labels into one name would need a label_replace per
        # label and a agreed separator. No metric in a unioned table needs it,
        # so it is rejected rather than half-implemented.
        assert len(src_labels) == 1, (
            f"{name}: unioned tables support one label, got {src_labels}"
        )
        relabelled = (
            f'label_replace({expr}, "operation", "{name} / $1", "{src_labels[0]}", "(.*)")'
        )
    else:
        relabelled = f'label_replace({expr}, "operation", "{name}", "", "")'
    return f"sum by (operation) ({relabelled})"


# Quantiles are interpolated from the shared bucket ladder, so they are only as
# fine as the buckets around them. `avg` is exact by comparison, being
# sum/count -- and hides the tail the quantiles exist to show.
STATS = [
    ("p75", lambda m, by: quantile_expr(0.75, m, by)),
    ("p95", lambda m, by: quantile_expr(0.95, m, by)),
    ("p99", lambda m, by: quantile_expr(0.99, m, by)),
    ("avg", lambda m, by: mean_expr(m, by)),
    ("calls", lambda m, by: calls_expr(m, by)),
]


def p95_graph(metric, by=None, window="5m"):
    labels = ", ".join((list(by) if by else []) + ["le"])
    return f"histogram_quantile(0.95, sum by ({labels}) (rate({metric}_bucket[{window}])))"


# ------------------------------------------------------------------ overview

overview = Dashboard(
    "mempool-overview",
    "Overview",
    "Every timed operation in one place, slowest first. Start here, then open the dashboard for whichever subsystem stands out.",
    "overview",
)
overview.row("Latency summary (p75 / p95 / p99 / avg)")
overview.table(
    f"Fast paths -- budget {FAST * 1000:.0f}ms",
    [
        ("db_pool_acquire_seconds", "db pool acquire", None),
        ("cluster_snapshot_build_seconds", "cluster snapshot build", None),
        ("zmq_message_handle_seconds", "zmq handle", "subject"),
    ],
    slow=FAST,
    description="Work that touches neither the database nor the node, plus the pool checkout itself. All of it should be sub-millisecond, so this is the table with the least slack -- a pool checkout drifting into tens of milliseconds is contention, long before anything else notices.",
    h=7,
)
overview.table(
    f"Database queries -- budget {QUERY * 1000:.0f}ms",
    [("db_query_seconds", "query", ("repo", "op"))],
    slow=QUERY,
    description="Query time only. The pool wait is in the fast-paths table, because a slow query and a starved pool need different fixes.",
    h=13,
)
overview.table(
    f"Mempool ledger flush -- budget {QUERY * 1000:.0f}ms",
    [("mempool_ledger_flush_seconds", "flush", None)],
    slow=QUERY,
    description="The mempool reconciler's write transaction: mempool_deltas rows plus hollow transactions rows, in one commit. Same budget as a database query above, because that is all it is -- unlike the delta-apply number it replaces, it excludes sync_clusters_for's round trip to the node, which now has its own budget in the pipeline-work table below.",
    h=6,
)
overview.table(
    f"HTTP requests -- budget {REQUEST:.0f}s",
    [("axum_http_requests_duration_seconds", "http", "endpoint")],
    slow=REQUEST,
    description="Method and status are folded together on purpose: this is how long the endpoint takes, whatever the outcome. Websocket routes are excluded from the layer, so they never appear here.",
)
overview.table(
    f"Pipeline work -- budget {PIPELINE:.0f}s",
    [
        ("cluster_sync_seconds", "cluster sync", "stage"),
        ("cluster_confirm_mined_seconds", "confirm mined", "stage"),
        ("home_stats_seconds", "home stats", None),
    ],
    slow=PIPELINE,
    description="One round of cluster work. Cluster sync stages are skipped when they have no work, so a missing row means an idle round rather than a broken timer. The mempool ledger's own flush is in the database-queries budget above, not here -- it is a single Postgres transaction, an order of magnitude faster than resyncing clusters over RPC.",
    h=9,
)
overview.table(
    f"Node calls -- budget {NODE:.0f}s",
    [
        ("rpc_call_seconds", "rpc", "method"),
        ("watcher_poll_seconds", "watcher poll", "subject"),
    ],
    slow=NODE,
    description=(
        "RPC rows include failed calls: the time was spent either way. "
        "getmempoolcluster_batch and getrawtransaction+getmempoolentry are "
        "batches of up to 100 txs in one round trip, timed as a whole."
    ),
    h=8,
)
overview.table(
    f"Startup -- budget {STARTUP:.0f}s",
    [("bootstrap_stage_seconds", "bootstrap", "stage")],
    slow=STARTUP,
    description="Runs once per process start and replays 15 days of deltas, so seconds here are expected in a way they are nowhere else. Kept out of the pipeline table for exactly that reason -- sharing its budget would have hidden a slow delta stage.",
    h=7,
)

overview.row("Health")
overview.graph(
    "Scrape health",
    [
        ('up{job="mempool-observer"}', "api target up"),
        (
            '60 * sum(rate(scrape_samples_scraped{job="mempool-observer"}[1m]))',
            "samples per minute",
        ),
    ],
    description="0 on the first line means Prometheus cannot reach the admin port -- check METRICS_BIND is not loopback-only. Requires the prometheus self-scrape job.",
    x=0,
    w=24,
)
overview.rate_graph(
    "Error rates",
    [
        ("sum by (repo, op) (rate(db_query_errors_total[5m]))", "db query {{repo}}/{{op}}"),
        (
            "sum by (repo, op) (rate(db_pool_acquire_errors_total[5m]))",
            "db acquire {{repo}}/{{op}}",
        ),
        ("sum by (method) (rate(rpc_call_errors_total[5m]))", "rpc {{method}}"),
        ("sum by (subject) (rate(watcher_poll_errors_total[5m]))", "poll {{subject}}"),
        ("sum by (subject) (rate(pubsub_lagged_total[5m]))", "lagged {{subject}}"),
    ],
    description="Every error counter in the system. Flat at zero is the expected state.",
    x=0,
)
overview.graph(
    "Bootstrap stage duration (mean)",
    [("bootstrap_stage_seconds_sum / bootstrap_stage_seconds_count", "{{stage}}")],
    unit="s",
    description="Runs once per process start, so a mean over the series is the useful view rather than a rate.",
    x=12,
)

# ---------------------------------------------------------------------- HTTP

http = Dashboard(
    "mempool-http",
    "HTTP",
    "Request latency and volume from the axum-prometheus layer. Websocket routes are excluded: their request duration is the client's session length.",
    "http",
)
http.table(
    f"Request latency, by endpoint -- budget {REQUEST:.0f}s",
    [("axum_http_requests_duration_seconds", "http", "endpoint")],
    slow=REQUEST,
    description="Method and status are folded together on purpose: this is how long the endpoint takes, whatever the outcome.",
)
http.row("Traffic")
http.rate_graph(
    "Request rate by endpoint",
    [("sum by (endpoint) (rate(axum_http_requests_total[1m]))", "{{endpoint}}")],
    unit="cpm",
    x=0,
)
http.graph(
    "Latency p95 by endpoint",
    [(p95_graph("axum_http_requests_duration_seconds", ["endpoint"]), "{{endpoint}}")],
    unit="s",
    x=12,
)
http.rate_graph(
    "Non-2xx responses",
    [
        (
            'sum by (status, endpoint) (rate(axum_http_requests_total{status!~"2.."}[5m]))',
            "{{status}} {{endpoint}}",
        )
    ],
    unit="cpm",
    description='Unrouted paths all land on endpoint="unmatched", so a scanner cannot mint a series per URL.',
    x=0,
)
http.graph(
    "Requests in flight",
    [("sum by (endpoint) (axum_http_requests_pending)", "{{endpoint}}")],
    x=12,
)

# ------------------------------------------------------------------ database

database = Dashboard(
    "mempool-database",
    "Database",
    "Postgres access through api/src/db/instrument.rs. Pool wait and query time are measured separately, because a slow repository call means either the database is slow or every connection is busy -- and those need different fixes.",
    "database",
)
database.table(
    f"Query latency, by repository and operation -- budget {QUERY * 1000:.0f}ms",
    [("db_query_seconds", "query", ("repo", "op"))],
    slow=QUERY,
    h=13,
)
database.table(
    f"Pool checkout -- budget {FAST * 1000:.0f}ms",
    [("db_pool_acquire_seconds", "db pool acquire", None)],
    slow=FAST,
    description="Its own table because its budget is a fifth of a query's: waiting tens of milliseconds for a connection is contention, while the same number in a query is unremarkable. Sharing a threshold would have hidden it.",
    h=6,
)
database.row("Pool")
database.graph(
    "Query p95 by repository and operation",
    [(p95_graph("db_query_seconds", ["repo", "op"]), "{{repo}}/{{op}}")],
    unit="s",
    x=0,
)
database.graph(
    "Pool acquire p95",
    [(p95_graph("db_pool_acquire_seconds"), "acquire")],
    unit="s",
    description="Rising here means the pool is the bottleneck, not the query.",
    x=12,
)
database.graph(
    "Pool occupancy",
    [("db_pool_connections", "{{state}}")],
    description="waiting > 0 means callers are queued behind the pool.",
    x=0,
)
database.rate_graph(
    "Errors",
    [
        ("sum by (repo, op) (rate(db_query_errors_total[5m]))", "query {{repo}}/{{op}}"),
        (
            "sum by (repo, op) (rate(db_pool_acquire_errors_total[5m]))",
            "acquire {{repo}}/{{op}}",
        ),
    ],
    description="Acquire errors are pool exhaustion or an unreachable database -- the clearest backpressure signal there is.",
    x=12,
)

# ------------------------------------------------------------------- mempool

mempool = Dashboard(
    "mempool-pipeline",
    "Mempool pipeline",
    "One reconciler tick: flushing the mempool ledger's journal into mempool_deltas and hollow transactions rows, queueing new txids for backfill, then resyncing their clusters.",
    "mempool",
)
mempool.table(
    f"Ledger flush -- budget {QUERY * 1000:.0f}ms",
    [("mempool_ledger_flush_seconds", "flush", None)],
    slow=QUERY,
    description="The reconciler's write transaction only: mempool_deltas rows plus hollow transactions rows, in one commit. Lighter by an order of magnitude than the delta-apply number this replaces, which also covered sync_clusters_for's round trip to the node -- that cost now shows up in the clusters dashboard's own sync-stage table instead.",
    h=6,
)
mempool.table(
    f"Home stats -- budget {PIPELINE:.0f}s",
    [("home_stats_seconds", "home stats", None)],
    slow=PIPELINE,
    h=6,
)
mempool.row("Throughput")
mempool.stat(
    "Ledger degraded",
    [("mempool_ledger_degraded", "degraded")],
    description="1 when the journal has ever overflowed and lost entries -- the only signal that the ledger's live view has silently drifted from the database. Should always read 0; anything else means reconcile_against still has a gap to close.",
    thresholds={
        "mode": "absolute",
        "steps": [
            {"color": "green", "value": None},
            {"color": "red", "value": 1},
        ],
    },
    x=0,
    w=8,
    h=8,
)
mempool.graph(
    "Ledger flush p95",
    [(p95_graph("mempool_ledger_flush_seconds"), "flush")],
    unit="s",
    x=8,
    w=8,
)
mempool.graph(
    "Ledger pending",
    [("mempool_ledger_pending_len", "pending")],
    description="Journal entries queued but not yet flushed, sampled once per tick. Should hover near zero between ticks; a sustained climb means the reconciler is falling behind or stuck.",
    x=16,
    w=8,
)
mempool.rate_graph(
    "Transaction throughput",
    [
        ("sum by (direction) (rate(mempool_delta_txs_total[1m]))", "{{direction}}"),
        ("rate(mempool_new_txs_total[1m])", "newly fetched"),
    ],
    description="Gap between added and newly fetched is the dedup rate against already-stored txids.",
    x=0,
)
mempool.graph(
    "Home stats p95",
    [(p95_graph("home_stats_seconds"), "current_stats")],
    unit="s",
    x=12,
)
mempool.rate_graph(
    "Backfill throughput",
    [
        ("rate(tx_backfill_enqueued_total[1m])", "enqueued"),
        ("sum by (stage) (rate(tx_backfill_total[1m]))", "enriched, {{stage}}"),
        ("rate(tx_backfill_queue_dropped_total[1m])", "dropped, queue full"),
    ],
    description=(
        "Enqueued counts every tx sent to the node for enrichment: each added tx whose "
        "row is new or still lacks parents, weight or fee, which includes every row "
        "bootstrap wrote. "
        "Enriched is split by stage: raw is the getrawtransaction write (parents and "
        "weight), entry the getmempoolentry one (fee). A tx runs only the stages its row "
        "still owes, so the two need not match. "
        "Enriched trailing enqueued is expected -- the node is pruned, so a tx "
        "that confirms or is evicted before the consumer reaches it can never be "
        "fetched. Dropped should sit at zero; anything else means the queue "
        "capacity is too small for the bootstrap burst."
    ),
    x=0,
    w=24,
)
mempool.row("Block gate")
mempool.graph(
    "Block wait for the in-flight tick p95",
    [(p95_graph("block_gate_wait_seconds", window="1h"), "wait")],
    unit="s",
    description=(
        "How long apply_block waited, after shutting the gate, for a reconciler "
        "tick that had already started. The tick runs to its end, cluster sync "
        "included, so the tail tracks the clusters dashboard's sync stages. A "
        "1h window, since there is one sample per block. There is no ceiling: "
        "past 60s the api logs a warning and keeps waiting."
    ),
    x=0,
)
mempool.graph(
    "Flushes preempted by a block, per hour",
    [("increase(mempool_flush_preempted_total[1h])", "preempted")],
    description=(
        "Flushes rolled back because a block arrived while they were being "
        "written. Their removals were classified before the block's "
        "confirmations landed, so they are retried after it. Not a failure: "
        "expect a few when blocks arrive during a tick. A steady climb with "
        "no blocks behind it would mean the gate is shutting for another reason."
    ),
    x=12,
)

# ------------------------------------------------------------------ clusters

clusters = Dashboard(
    "mempool-clusters",
    "Clusters",
    "Cluster resync rounds, block reconciliation, and the active-cluster snapshot served to new subscribers.",
    "clusters",
)
clusters.table(
    f"Round stages -- budget {PIPELINE:.0f}s",
    [
        ("cluster_sync_seconds", "sync", "stage"),
        ("cluster_confirm_mined_seconds", "confirm mined", "stage"),
        ("cluster_confirm_mined_stage_seconds", "confirm mined reconcile", "stage"),
    ],
    slow=PIPELINE,
    description="The confirm mined reconcile rows split the confirm mined / reconcile row into its stages. Each is one block's total for that stage, recorded only when the block had work for it, so their calls can be fewer than the blocks.",
    h=10,
)
clusters.table(
    f"Snapshot build -- budget {FAST * 1000:.0f}ms",
    [("cluster_snapshot_build_seconds", "snapshot build", None)],
    slow=FAST,
    description="A clone of the active set, in memory, once per new subscriber. Nothing here touches the database, so its budget is far tighter than a resync round's.",
    h=6,
)
clusters.row("Rounds")
clusters.graph(
    "Resync stage p95",
    [(p95_graph("cluster_sync_seconds", ["stage"]), "{{stage}}")],
    unit="s",
    description="Stages with no work are skipped, so a missing line means an idle pipeline rather than a broken timer. The ask stage runs beside the mempool ledger's flush, so the two do not add up.",
    x=0,
)
clusters.graph(
    "Confirm-mined stage p95",
    [(p95_graph("cluster_confirm_mined_seconds", ["stage"]), "{{stage}}")],
    unit="s",
    x=12,
)

# Divided by blocks, not by stage samples: a stage skipped by most blocks would
# otherwise look as expensive per block as it is on the few that ran it.
PER_BLOCK = 'scalar(sum(increase(cluster_confirm_mined_seconds_count{stage="reconcile"}[1h])))'
clusters.graph(
    "Confirm-mined reconcile time per block, by stage",
    [
        (
            f"sum by (stage) (increase(cluster_confirm_mined_stage_seconds_sum[1h])) / {PER_BLOCK}",
            "{{stage}}",
        )
    ],
    unit="s",
    description="Mean seconds each stage adds to a block over the last hour. The stages add up to the reconcile time, which runs with the block gate held, so the mempool pipeline waits for all of it.",
    x=0,
)
clusters.graph(
    "Clusters handled per block",
    [
        (
            f"sum by (kind) (increase(cluster_confirm_mined_clusters_total[1h])) / {PER_BLOCK}",
            "{{kind}}",
        )
    ],
    description="Mean over the last hour. full: the block mined every member, so the cluster is confirmed whole. partial: some members are still pending, so the cluster is trimmed, confirmed, and its pending members resynced against the node.",
    x=12,
)
clusters.rate_graph(
    "Deltas published",
    [("sum by (kind) (rate(cluster_delta_published_total[1m]))", "{{kind}}")],
    description="Only changes that survived the diff against the snapshot.",
    x=0,
)
clusters.stat("Active clusters", [("cluster_active_count", "active")], x=12, w=6)
clusters.graph(
    "Snapshot build p95",
    [(p95_graph("cluster_snapshot_build_seconds"), "per subscriber")],
    unit="s",
    description="Paid once per new websocket subscriber.",
    x=18,
    w=6,
)

# ------------------------------------------------------------------ observer

observer = Dashboard(
    "mempool-observer-ingest",
    "Ingest",
    "Everything that talks to Bitcoin Core: RPC calls, the polling watchers, and the ZMQ block and mempool streams.",
    "ingest",
)
observer.table(
    f"Node calls -- budget {NODE:.0f}s",
    [
        ("rpc_call_seconds", "rpc", "method"),
        ("watcher_poll_seconds", "watcher poll", "subject"),
    ],
    slow=NODE,
    description=(
        "RPC rows include failed calls: the time was spent either way. "
        "getmempoolcluster_batch and getrawtransaction+getmempoolentry are "
        "batches of up to 100 txs in one round trip, timed as a whole."
    ),
    h=8,
)
observer.table(
    f"ZMQ handling -- budget {FAST * 1000:.0f}ms",
    [("zmq_message_handle_seconds", "zmq handle", "subject")],
    slow=FAST,
    description="Decoding a block hash and publishing it, or a mempool event and handing it to the ledger. No network round trip, so it belongs to the fast tier rather than with the RPC calls it used to share a threshold with.",
    h=6,
)
observer.row("RPC")
observer.graph(
    "RPC p95 by method",
    [(p95_graph("rpc_call_seconds", ["method"]), "{{method}}")],
    unit="s",
    x=0,
)
observer.rate_graph(
    "RPC errors",
    [("sum by (method) (rate(rpc_call_errors_total[5m]))", "{{method}}")],
    description="A batch counts each failed request in it under the request's own method, so one batch that fails whole adds as many errors as it had requests.",
    x=12,
)
observer.row("Watchers")
observer.graph(
    "Poll p95 by subject",
    [(p95_graph("watcher_poll_seconds", ["subject"]), "{{subject}}")],
    unit="s",
    x=0,
)
observer.rate_graph(
    "Poll failures",
    [
        ("sum by (subject) (rate(watcher_poll_errors_total[5m]))", "errors {{subject}}"),
        (
            "sum by (subject) (rate(watcher_poll_overruns_total[5m]))",
            "overruns {{subject}}",
        ),
    ],
    description="Overruns mean the poll consumed its whole interval, so the watcher is behind its configured rate. Errors are swallowed by the loop -- without this, a dead node looks like an idle mempool.",
    x=12,
)
observer.row("ZMQ")
observer.rate_graph(
    "Message rate",
    [
        ("sum by (subject) (rate(zmq_messages_total[5m]))", "messages {{subject}}"),
        (
            "sum by (subject, kind) (rate(zmq_errors_total[5m]))",
            "errors {{subject}} {{kind}}",
        ),
        ("sum by (subject) (rate(zmq_reconnects_total[5m]))", "reconnects {{subject}}"),
    ],
    description="Reconnects climbing means the node connection is flapping, which no latency metric would show.",
    x=0,
)
observer.graph(
    "Handle p95",
    [(p95_graph("zmq_message_handle_seconds", ["subject"]), "{{subject}}")],
    unit="s",
    x=12,
)

# ----------------------------------------------------------------- event bus

bus = Dashboard(
    "mempool-bus",
    "Event bus",
    "The in-process broadcast bus in shared/src/pubsub.rs, carrying events from the watchers to the api and out to websocket clients.",
    "bus",
)
bus.graph(
    "Queue depth",
    [("pubsub_queue_depth", "{{subject}}")],
    description="Messages the slowest subscriber has not read. Climbing toward 1024 (CHANNEL_CAPACITY) is the backpressure signal that precedes lagging.",
    x=0,
)
bus.rate_graph(
    "Lagged messages",
    [("sum by (subject) (rate(pubsub_lagged_total[5m]))", "{{subject}}")],
    description="Dropped and never replayed. Anything above zero is data a client did not receive.",
    x=12,
)
bus.rate_graph(
    "Publish rate",
    [("sum by (subject) (rate(pubsub_published_total[1m]))", "{{subject}}")],
    x=0,
)
bus.graph(
    "Subscribers",
    [("pubsub_subscribers", "{{subject}}")],
    description="Live receivers per subject -- the fanout each publish pays for.",
    x=12,
)
bus.rate_graph(
    "Events dropped before the bus",
    [
        (
            "sum by (subject) (rate(event_serialize_errors_total[5m]))",
            "serialize errors {{subject}}",
        )
    ],
    description="Serialization failed, so the event never reached the bus and nothing downstream can report it.",
    x=0,
    w=24,
)


# ----------------------------------------------------------------- resources

resources = Dashboard(
    "mempool-resources",
    "Resources",
    "Two scopes on one dashboard, and the row titles say which is which. The API process rows are this binary alone, sampled from /proc every 5s by api/src/infra/process.rs: nominal cores and bytes, never a percentage of a limit. The observer crate is compiled into this binary, so they cover HTTP serving and ZMQ ingest together -- nothing there can attribute a spike to one or the other. The disk row is the whole stack instead: what every service occupies under data/, walked every 60s by api/src/infra/disk.rs, plus the database size asked of Postgres. Nothing here is per-container.",
    "resources",
)
resources.stat(
    "API process: CPU now",
    [(f"rate(process_cpu_seconds_total{API_JOB}[{CPU_WINDOW}])", "cores")],
    description=f"Cores, not a percentage: 0.42 is 42% of one core, and above 1 the process is using more than a core's worth across its threads. Averaged over {CPU_WINDOW}, so a short spike reads lower here than on the graph below.",
    x=0,
    w=8,
    h=5,
)
resources.stat(
    "API process: memory now",
    [(f"process_resident_memory_bytes{API_JOB}", "resident")],
    unit="bytes",
    description="Physical memory held right now. The peak since start is on the memory graph, and it is the number that matters for sizing a container limit.",
    x=8,
    w=8,
    h=5,
)
resources.stat(
    "All services: storage in use",
    [
        (
            f"sum(data_directory_bytes{API_JOB}) + sum(database_size_bytes{API_JOB} or vector(0))",
            "on disk",
        )
    ],
    unit="bytes",
    description="Every service's data, not the api's -- the only stat up here that is not about the api process. Everything under data/, plus the database. The vector(0) fallback keeps the total readable while the database is unreachable, when it would otherwise disappear rather than fall back to the directories alone.",
    x=16,
    w=8,
    h=5,
)
resources.row("API process: CPU")
resources.graph(
    "CPU cores used",
    [(f"rate(process_cpu_seconds_total{API_JOB}[{CPU_WINDOW}])", "total")],
    description="User plus system time. Derived from a cumulative gauge rather than a counter, because CPU seconds are fractional and metrics::Counter is u64-only. A restart drops the total to zero, which rate() reads as the counter reset it is.",
    x=0,
)
resources.graph(
    "CPU cores by mode",
    [
        (f"rate(process_cpu_user_seconds_total{API_JOB}[{CPU_WINDOW}])", "user"),
        (f"rate(process_cpu_system_seconds_total{API_JOB}[{CPU_WINDOW}])", "system"),
    ],
    description="User is the process running its own code: cluster maths, serialization, diffing. System is the kernel working on its behalf, which is almost entirely syscalls -- socket reads and writes, disk, page faults. They sum to the graph on the left, and they split because they have different fixes: user time is the algorithm, system time is the I/O around it.",
    x=12,
)
resources.row("API process: memory")
resources.graph(
    "Resident memory",
    [
        (f"process_resident_memory_bytes{API_JOB}", "resident"),
        (f"process_resident_memory_peak_bytes{API_JOB}", "peak"),
    ],
    unit="bytes",
    description="Peak is the high-water mark since start and never falls, so it keeps the spike a 5s sample would otherwise miss -- which is the spike that gets a container OOM-killed. A gap opening below it is memory that was returned.",
    x=0,
)
resources.graph(
    "Virtual memory",
    [(f"process_virtual_memory_bytes{API_JOB}", "virtual")],
    unit="bytes",
    description="Address space mapped, not memory used. Large and flat is normal for a Rust process: the allocator reserves far more than it ever touches, so this moving while resident does not is not a leak.",
    x=12,
)
resources.row("API process: runtime")
resources.graph(
    "Threads",
    [(f"process_threads{API_JOB}", "threads")],
    description="Tokio's worker pool, its blocking pool, and the metrics and watcher tasks. Flat is the expected shape; a climb means blocking work is being spawned faster than it retires.",
    x=0,
)
resources.stat(
    "Uptime",
    [(f"time() - process_start_time_seconds{API_JOB}", "uptime")],
    unit="s",
    description="Derived from process_start_time_seconds, which is constant per process -- so a sawtooth here is the api restarting, the one thing a resource graph cannot otherwise explain.",
    x=12,
)

resources.row("All services: disk")
resources.graph(
    "Data directory size",
    [
        (f"data_directory_bytes{API_JOB}", "{{dir}}"),
        (f"database_size_bytes{API_JOB}", "postgres"),
    ],
    unit="bytes",
    description="Block usage, the way du counts it, not the sum of file lengths -- what fills a disk is blocks. postgres is the odd one out: its directory is 0700 and owned by the postgres user, so the api cannot walk it and asks the server for pg_database_size instead. That number excludes WAL and server logs, which live in the same directory, so it reads a little under what du would say.",
    x=0,
)
resources.graph(
    "Growth",
    [
        (f"deriv(data_directory_bytes{API_JOB}[6h])", "{{dir}}"),
        (f"deriv(database_size_bytes{API_JOB}[6h])", "postgres"),
    ],
    unit="binBps",
    description="Bytes per second, fitted over 6h so retention cycles and compaction do not read as growth. This is the panel that answers when the disk runs out: multiply by 86400 for a day. A line that goes flat is a directory that stopped being written to, which for prometheus or postgres is usually worse news than growth.",
    x=12,
)


# ----------------------------------------------------------------- integrity

integrity = Dashboard(
    "mempool-integrity",
    "Integrity",
    "The fixed data-integrity bugs, split by what a number means. Fix failed: symptoms that must stay at zero, and what the Grafana alerts in docker/grafana/provisioning/alerting watch. Fix at work: how often a fix had to step in, which is the fix working, not failing. Context: neither, but needed to read the other two.",
    "integrity",
)

ZERO_IS_GOOD = {
    "mode": "absolute",
    "steps": [{"color": "green", "value": None}, {"color": "red", "value": 1}],
}
NEUTRAL = {"mode": "absolute", "steps": [{"color": "text", "value": None}]}


def over_range(selector):
    # Rounded: increase() extrapolates to the window edges, so one event can
    # read as 1.2.
    return f"round(sum(increase({selector}[{RANGE}])))"


def stat_row(stats, thresholds):
    w = 24 // len(stats)
    for i, (title, expr, description) in enumerate(stats):
        integrity.stat(
            title,
            [(expr, "")],
            description=description,
            thresholds=thresholds,
            instant=True,
            x=i * w,
            w=w,
            h=4,
        )


integrity.row("Fix failed -- each should read 0, and alerts when it does not")
stat_row(
    [
        (
            "#15 Block write failures",
            over_range('block_sync_failures_total{source="db"}'),
            "Catch-up passes the database refused over the range: a deadlock, a timeout, or Postgres being down. The block is retried, so no data is lost, but the cause of #15 is back.",
        ),
        (
            "#15 #8 Confirm-mined errors",
            over_range("cluster_confirm_mined_errors_total"),
            "Errors that closing a block's clusters logged and carried on past. The clusters stay active until a flush closes them, counted in Clusters closed by a flush.",
        ),
        (
            "#8 Stale member floor (6h)",
            "min_over_time(cluster_stale_member_count[6h])",
            "Lowest count, over the last 6h, of active-cluster members already gone from the mempool. Every block pushes the raw count up while its clusters close, so only a floor above zero means a cluster was left open, past the flush rescue too.",
        ),
        (
            "Gate ceiling expirations",
            over_range("block_gate_expired_total"),
            "Blocks that held the block gate past its 300s ceiling, letting mempool flushes run alongside the block again: the protection behind #7 and #15 gave way. The ceiling counts from the block's arrival, its wait for an in-flight tick included.",
        ),
        (
            "#8 Shutdown drain timeouts",
            over_range('block_apply_drain_total{outcome="timed_out"}'),
            "Shutdowns that gave up on an in-flight block after 280s, cutting it short: the shutdown drain (5c) was not enough. A flush closes its clusters later.",
        ),
    ],
    ZERO_IS_GOOD,
)
integrity.stat(
    "#16 Missing heights",
    [("block_missing_heights", "")],
    description="Heights absent between the lowest and highest block stored, as of the last catch-up, which never goes back for them. 968061 is a known hole, left unrepaired on purpose, so the baseline is 1. Growth is the failure, and what the alert fires on.",
    thresholds=NEUTRAL,
    instant=True,
    x=20,
    w=4,
    h=4,
)
integrity.graph(
    "#15 Block write failures, per 5m",
    [('sum(increase(block_sync_failures_total{source="db"}[5m]))', "db")],
    x=0,
    w=8,
)
integrity.graph(
    "#15 #8 Confirm-mined errors, by stage, per 5m",
    [("sum by (stage) (increase(cluster_confirm_mined_errors_total[5m]))", "{{stage}}")],
    description="lookup: finding the active clusters of the mined txs. load: reading them. trim: shrinking a partly mined cluster to its mined members. confirm: marking it confirmed.",
    x=8,
    w=8,
)
integrity.graph(
    "#16 Missing heights",
    [("block_missing_heights", "missing")],
    description="A step up is a block that never reached the database.",
    x=16,
    w=8,
)
integrity.graph(
    "#8 Stale members",
    [
        ("min_over_time(cluster_stale_member_count[6h])", "6h floor"),
        ("cluster_stale_member_count", "raw"),
    ],
    description="The raw count spikes on every block while its clusters close; the floor is what matters.",
    x=0,
)
integrity.graph(
    "Gate expirations and drain timeouts, per hour",
    [
        ("sum(increase(block_gate_expired_total[1h]))", "gate ceiling expired"),
        ('sum(increase(block_apply_drain_total{outcome="timed_out"}[1h]))', "drain timed out"),
    ],
    x=12,
)

integrity.row("Fix at work -- how often a fix stepped in, not a failure")
stat_row(
    [
        (
            "#8 Shutdowns that waited on a block",
            over_range('block_apply_drain_total{outcome="waited"}'),
            "Shutdowns that found a block in flight and waited for it to land. Each one is a deploy the shutdown drain (5c) saved from cutting a block short.",
        ),
        (
            "#16 Heights backfilled",
            over_range("block_backfilled_total"),
            "Heights applied by a catch-up that started more than one block behind the tip. Expected after a restart or downtime; outside those, a lost block notification. Each is a block #16 would have lost.",
        ),
        (
            "#8 Clusters closed by a flush",
            over_range("cluster_closed_by_flush_total"),
            "Clusters a flush closed because the block that mined them did not. Read it against the causes: after a drain timeout, a confirm-mined error or a crash, it is the expected rescue. With none of those around, confirm_mined missed clusters on its own, which is defect A of #8 back, hidden by the rescue.",
        ),
        (
            "#15 Flushes preempted by a block",
            over_range("mempool_flush_preempted_total"),
            "Flushes rolled back because a block arrived mid-flush, so the block wrote alone and the flush retried next tick. Expect a few whenever blocks land during a tick.",
        ),
    ],
    NEUTRAL,
)
integrity.graph(
    "#8 Shutdown drains, by outcome, per hour",
    [("sum by (outcome) (increase(block_apply_drain_total[1h]))", "{{outcome}}")],
    description="idle: no block in flight, the usual case, saying nothing about the fix. waited: a block was in flight and landed first. timed_out: it did not land within 280s, a failure also counted above.",
    x=0,
)
integrity.graph(
    "#16 Heights backfilled, per hour",
    [("sum(increase(block_backfilled_total[1h]))", "backfilled")],
    x=12,
)
integrity.graph(
    "#8 Clusters closed by a flush, per hour",
    [("sum(increase(cluster_closed_by_flush_total[1h]))", "closed")],
    description="Line it up with Shutdown drains and Confirm-mined errors: closures with neither nearby mean confirm_mined missed clusters on its own.",
    x=0,
)
integrity.graph(
    "#15 Flushes preempted by a block, per hour",
    [("sum(increase(mempool_flush_preempted_total[1h]))", "preempted")],
    x=12,
)
integrity.graph(
    "#22 Mempool events the stream missed, per 10m",
    [
        (
            "sum by (direction) (increase(mempool_backfill_repaired_total[10m]))",
            "{{direction}} by a snapshot",
        ),
        ("sum(increase(mempool_stream_gaps_total[10m]))", "gaps in the stream"),
    ],
    description="Txs a getrawmempool snapshot had to add or remove because ZMQ never said so. A few are noise. Around 3,800 txs arrive in 10 minutes, so over 1,000 added means the stream is dead or dying, and it alerts. With no gaps beside it, the node stopped publishing: Core drops a ZMQ publisher for good after one failed send, with the socket still up, and only a node restart brings it back.",
    x=0,
    w=24,
)

integrity.row("Context -- neither a failure nor a fix")
integrity.graph(
    "Node failures, per 5m",
    [
        ("sum by (subject) (increase(watcher_poll_errors_total[5m]))", "poll {{subject}}"),
        ('sum(increase(block_sync_failures_total{source="node"}[5m]))', "catch-up"),
    ],
    description="The node not answering. Expected while it restarts; the watchers poll every few seconds whether or not a block arrives, so their failures are the node-down signal, alerting after 10 minutes without a break. Catch-up only asks the node when a block arrives.",
    x=0,
)
integrity.graph(
    "Blocks that waited on a tick, per hour",
    [
        (
            f'sum(increase(block_gate_wait_seconds_count[1h])) - sum(increase(block_gate_wait_seconds_bucket{{le="{le}"}}[1h]))',
            f"over {label}",
        )
        for le, label in [("25.0", "25s"), ("50.0", "50s")]
    ],
    description="Blocks whose gate waited on an in-flight tick. A long wait eats into the 300s ceiling, which also has to cover the block's own apply.",
    x=12,
)

for dashboard in (overview, http, database, mempool, clusters, observer, bus, resources, integrity):
    path, count = dashboard.write()
    print(f"{path}: {count} panels")
