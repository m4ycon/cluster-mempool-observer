use api::infra::router;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use shared::metrics::MetricsConfig;
use testkit::deps::inert_deps;
use testkit::metrics::{assert_no_series, assert_series, capture};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

/// The real router, over inert dependencies.
fn app() -> Router {
    let state = inert_deps().app_state();
    router::build(state)
}

async fn call(app: &Router, path: &str) -> StatusCode {
    let request = Request::builder().uri(path).body(Body::empty()).unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

#[test]
fn every_alerted_counter_is_published_at_zero() {
    let rendered = capture(async { api::infra::metrics::publish_alerted_counters() });

    for series in [
        r#"block_sync_failures_total{source="node"} 0"#,
        r#"block_sync_failures_total{source="db"} 0"#,
        r#"block_apply_drain_total{outcome="idle"} 0"#,
        r#"block_apply_drain_total{outcome="waited"} 0"#,
        r#"block_apply_drain_total{outcome="timed_out"} 0"#,
        r#"cluster_confirm_mined_errors_total{stage="lookup"} 0"#,
        r#"cluster_confirm_mined_errors_total{stage="load"} 0"#,
        r#"cluster_confirm_mined_errors_total{stage="trim"} 0"#,
        r#"cluster_confirm_mined_errors_total{stage="confirm"} 0"#,
        "block_gate_expired_total 0",
        r#"mempool_backfill_repaired_total{direction="added"} 0"#,
        r#"mempool_backfill_repaired_total{direction="removed"} 0"#,
        "mempool_stream_gaps_total 0",
    ] {
        assert_series(&rendered, series);
    }
}

#[test]
fn plain_http_routes_get_a_latency_histogram() {
    let rendered = capture(async {
        let app = app();
        assert_eq!(call(&app, "/health").await, StatusCode::OK);
        assert_eq!(call(&app, "/mempool/txids").await, StatusCode::OK);
    });

    assert_series(
        &rendered,
        r#"axum_http_requests_total{method="GET",status="200",endpoint="/health"} 1"#,
    );
    assert_series(
        &rendered,
        r#"axum_http_requests_total{method="GET",status="200",endpoint="/mempool/txids"} 1"#,
    );
    assert!(
        rendered.contains("axum_http_requests_duration_seconds"),
        "no request histogram emitted:\n{rendered}"
    );
}

/// Websocket routes are excluded from the layer: their request duration is the
/// client's session length, which would swamp the buckets while saying nothing
/// about server latency.
///
/// The status assertions matter -- they prove the routes were reached and
/// ignored. Without them, an ignore pattern that stopped matching would look
/// identical to a route that was never called.
#[test]
fn websocket_routes_are_excluded() {
    let ws_routes = ["/ws"];

    let rendered = capture(async {
        let app = app();
        for path in ws_routes {
            assert_eq!(call(&app, path).await, StatusCode::BAD_REQUEST, "{path}");
        }
    });

    // Nothing was recorded at all: these were the only requests made.
    assert_no_series(&rendered, "axum_http_requests_total");
    for path in ws_routes {
        assert!(
            !rendered.contains(path),
            "expected {path} to be ignored:\n{rendered}"
        );
    }
}

#[test]
fn unmatched_paths_collapse_into_one_series() {
    let rendered = capture(async {
        let app = app();
        for path in ["/does-not-exist-abc123", "/nope-xyz789", "/admin.php"] {
            assert_eq!(call(&app, path).await, StatusCode::NOT_FOUND, "{path}");
        }
    });

    assert_series(
        &rendered,
        r#"axum_http_requests_total{method="GET",status="404",endpoint="unmatched"} 3"#,
    );
    for path in ["does-not-exist-abc123", "nope-xyz789", "admin.php"] {
        assert!(
            !rendered.contains(path),
            "raw URI leaked into a label:\n{rendered}"
        );
    }
}

/// Scrapes the real listener: the other tests render a recorder testkit builds,
/// so they cannot see how production configures its own.
#[tokio::test]
async fn scrape_endpoint_serves_request_durations_as_buckets() {
    let bind = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    api::infra::metrics::serve(&MetricsConfig {
        enabled: true,
        bind: bind.clone(),
    })
    .await;
    assert_eq!(call(&app(), "/health").await, StatusCode::OK);

    let mut stream = TcpStream::connect(&bind).await.unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();

    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.contains(
            r#"axum_http_requests_duration_seconds_bucket{method="GET",status="200",endpoint="/health",le="+Inf"}"#
        ),
        "{response}"
    );
}
