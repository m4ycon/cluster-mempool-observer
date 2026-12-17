use crate::db::pool::DbPool;
use crate::error::BlockSyncError;
use crate::infra::block_gate::BLOCK_GATE_EXPIRED_TOTAL;
use crate::infra::lifecycle::{BLOCK_APPLY_DRAIN_TOTAL, BlockDrain};
use crate::services::block::BLOCK_SYNC_FAILURES_TOTAL;
use crate::services::cluster::{CLUSTER_CONFIRM_MINED_ERRORS_TOTAL, CONFIRM_MINED_ERROR_STAGES};
use axum::{Router, routing::get};
use axum_prometheus::{EndpointLabel, PrometheusMetricLayer, PrometheusMetricLayerBuilder};
use metrics_exporter_prometheus::PrometheusHandle;
use observer::watchers::mempool::{
    MEMPOOL_BACKFILL_DIRECTIONS, MEMPOOL_BACKFILL_REPAIRED_TOTAL, MEMPOOL_STREAM_GAPS_TOTAL,
};
use shared::metrics::{MetricsConfig, init_metrics};
use shared::pubsub::PubSub;
use std::path::PathBuf;
use std::time::Duration;

/// How often histogram samples are drained into their aggregated form.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

/// How often gauges read from live state are refreshed.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// How often the storage sizes are re-measured.
const STORAGE_SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

/// The websocket route, excluded from the HTTP layer.
///
/// This connection is long-lived, so its "request duration" is really the
/// client's session length -- it would swamp the histogram and say nothing
/// about server latency. Per-message handling is measured in the pipeline
/// instead. `axum_http_requests_pending` would likewise just count open
/// sockets.
const WEBSOCKET_ROUTES: &[&str] = &["/ws"];

/// Per-route request histograms, keyed by matched path rather than raw URI so
/// path params cannot inflate label cardinality.
pub fn http_layer() -> PrometheusMetricLayer<'static> {
    PrometheusMetricLayerBuilder::new()
        .with_ignore_patterns(WEBSOCKET_ROUTES)
        .with_endpoint_label_type(EndpointLabel::MatchedPathWithFallbackFn(collapse_unmatched))
        .build()
}

/// Label for a request that matched no route.
fn collapse_unmatched(_uri: &str) -> String {
    "unmatched".to_string()
}

/// Refreshes the gauges that have no natural push point.
pub fn spawn_samplers(pool: DbPool, pubsub: PubSub) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
        loop {
            ticker.tick().await;
            crate::db::instrument::sample_pool(&pool);
            crate::infra::process::sample();
            pubsub.sample();
        }
    });
}

/// Refreshes the size gauges for the data directories and the database.
pub fn spawn_storage_sampler(pool: DbPool, data_dir: PathBuf) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(STORAGE_SAMPLE_INTERVAL);
        loop {
            ticker.tick().await;

            let root = data_dir.clone();
            let walked = tokio::task::spawn_blocking(move || crate::infra::disk::sample(&root));
            if let Err(e) = walked.await {
                tracing::warn!("data directory sampler stopped: {e}");
            }

            crate::db::instrument::sample_database_size(&pool).await;
        }
    });
}

/// Installs the process-wide recorder and serves `/metrics` on its own listener.
pub async fn serve(cfg: &MetricsConfig) {
    if !cfg.enabled {
        tracing::info!("metrics disabled");
        return;
    }

    let handle = match init_metrics() {
        Ok(handle) => handle,
        Err(e) => {
            tracing::error!("failed to install metrics recorder: {e}");
            return;
        }
    };

    let listener = match tokio::net::TcpListener::bind(&cfg.bind).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("failed to bind metrics listener on {}: {e}", cfg.bind);
            return;
        }
    };

    tokio::spawn(run_upkeep(handle.clone()));
    publish_alerted_counters();

    let router = Router::new().route(
        "/metrics",
        get(move || {
            let handle = handle.clone();
            async move { handle.render() }
        }),
    );

    tracing::info!("metrics listening on {}", cfg.bind);

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::error!("metrics server error: {e}");
        }
    });
}

/// Publishes, at zero, every counter a Grafana alert or its panel reads.
///
/// The alerts fire on `increase()`, which cannot see a counter's first
/// increment when the series did not exist before it: absent-then-1 reads as
/// no change. Incrementing by zero never resets a value already counted.
pub fn publish_alerted_counters() {
    for source in BlockSyncError::SOURCE_LABELS {
        metrics::counter!(BLOCK_SYNC_FAILURES_TOTAL, "source" => source).increment(0);
    }
    for drain in BlockDrain::ALL {
        metrics::counter!(BLOCK_APPLY_DRAIN_TOTAL, "outcome" => drain.label()).increment(0);
    }
    for stage in CONFIRM_MINED_ERROR_STAGES {
        metrics::counter!(CLUSTER_CONFIRM_MINED_ERRORS_TOTAL, "stage" => stage).increment(0);
    }
    metrics::counter!(BLOCK_GATE_EXPIRED_TOTAL).increment(0);
    for direction in MEMPOOL_BACKFILL_DIRECTIONS {
        metrics::counter!(MEMPOOL_BACKFILL_REPAIRED_TOTAL, "direction" => direction).increment(0);
    }
    metrics::counter!(MEMPOOL_STREAM_GAPS_TOTAL).increment(0);
}

/// Nothing drains the recorder on its own once the crate's built-in exporter
/// is compiled out, so unaggregated samples pile up until this runs.
async fn run_upkeep(handle: PrometheusHandle) {
    let mut ticker = tokio::time::interval(UPKEEP_INTERVAL);
    loop {
        ticker.tick().await;
        handle.run_upkeep();
    }
}
