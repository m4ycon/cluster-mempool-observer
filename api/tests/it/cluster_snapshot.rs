#![cfg(feature = "db_integration_tests")]

use api::db::models::NewCluster;
use api::db::{ClusterVersionUpdate, Repos};
use api::infra::router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use shared::models::ClusterChunk;
use shared::snapshot::ActiveCluster;
use testkit::deps::deps;
use testkit::fixtures::fixed_time;
use testkit::postgres::isolated_pool;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;

fn chunk(txids: &[&str], fee_sats: u64, weight: u64) -> ClusterChunk {
    ClusterChunk {
        txids: txids.iter().map(|txid| txid.to_string()).collect(),
        fee_sats,
        weight,
    }
}

fn secs(n: i64) -> OffsetDateTime {
    fixed_time() + Duration::seconds(n)
}

async fn insert(repos: &Repos, first_seen_at: OffsetDateTime, chunks: Vec<ClusterChunk>) -> i64 {
    repos
        .cluster_membership
        .insert_with_members(&NewCluster {
            chunks,
            first_seen_at,
        })
        .await
        .expect("insert")
        .id
}

async fn replace(repos: &Repos, cluster_id: i64, chunks: &[ClusterChunk], at: OffsetDateTime) {
    repos
        .cluster_membership
        .replace_chunks(ClusterVersionUpdate {
            cluster_id,
            chunks,
            created_at: at,
        })
        .await
        .expect("new version");
}

async fn evict(repos: &Repos, cluster_id: i64, at: OffsetDateTime) {
    repos
        .cluster_membership
        .mark_evicted(&[(cluster_id, at)])
        .await
        .expect("evict");
}

async fn active_at(repos: &Repos, at: OffsetDateTime) -> Vec<ActiveCluster> {
    let mut clusters = repos.cluster.find_active_at(at).await.expect("query");
    clusters.sort_by_key(|cluster| cluster.id);
    clusters
}

fn ids(clusters: &[ActiveCluster]) -> Vec<i64> {
    clusters.iter().map(|cluster| cluster.id).collect()
}

#[tokio::test]
async fn a_cluster_comes_back_as_the_version_then_current_with_that_versions_totals() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool);
    let v1 = vec![chunk(&["a"], 300, 400), chunk(&["b", "c"], 100, 800)];
    let id = insert(&repos, secs(-60), v1.clone()).await;
    replace(&repos, id, &[chunk(&["a"], 300, 400)], secs(10)).await;

    assert_eq!(
        active_at(&repos, secs(0)).await,
        vec![ActiveCluster {
            id,
            chunks: v1,
            total_weight: 1200,
            total_fee: 400,
            first_seen_at: secs(-60),
        }],
        "the cluster row already holds the newer totals"
    );
    let at_switch = active_at(&repos, secs(10)).await;
    assert_eq!(at_switch[0].chunks, vec![chunk(&["a"], 300, 400)]);
    assert_eq!(
        (at_switch[0].total_weight, at_switch[0].total_fee),
        (400, 300),
        "a version written exactly at the instant already holds"
    );
}

#[tokio::test]
async fn only_clusters_seen_by_the_instant_and_not_yet_closed_are_in_it() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool);
    let open = insert(&repos, secs(-60), vec![chunk(&["a"], 100, 400)]).await;
    let closed_after = insert(&repos, secs(-60), vec![chunk(&["b"], 100, 400)]).await;
    let closed_before = insert(&repos, secs(-60), vec![chunk(&["c"], 100, 400)]).await;
    let closed_exactly = insert(&repos, secs(-60), vec![chunk(&["d"], 100, 400)]).await;
    let seen_exactly = insert(&repos, secs(0), vec![chunk(&["e"], 100, 400)]).await;
    insert(&repos, secs(1), vec![chunk(&["f"], 100, 400)]).await;
    evict(&repos, closed_after, secs(1)).await;
    evict(&repos, closed_before, secs(-1)).await;
    evict(&repos, closed_exactly, secs(0)).await;

    assert_eq!(
        ids(&active_at(&repos, secs(0)).await),
        vec![open, closed_after, seen_exactly]
    );
}

async fn get(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let request = Request::builder().uri(path).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).expect("format")
}

#[tokio::test]
async fn the_route_answers_with_cluster_refs() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool.clone());
    let id = insert(
        &repos,
        secs(-60),
        vec![chunk(&["a"], 300, 400), chunk(&["b"], 100, 800)],
    )
    .await;
    let app = router::build(deps(pool).app_state());

    let (status, body) = get(&app, &format!("/clusters?at={}", rfc3339(secs(0)))).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!([{
            "id": id,
            "chunks": [
                { "txids": ["a"], "fee": 300, "vsize": 100 },
                { "txids": ["b"], "fee": 100, "vsize": 200 },
            ],
            "total_vsize": 300,
            "total_fee": 400,
            "first_seen_at": rfc3339(secs(-60)),
        }])
    );
}

#[tokio::test]
async fn the_route_rejects_a_missing_or_future_instant() {
    let pool = isolated_pool().await;
    let app = router::build(deps(pool).app_state());
    let future = OffsetDateTime::now_utc() + Duration::hours(1);

    for path in [
        "/clusters".to_string(),
        "/clusters?at=yesterday".to_string(),
        format!("/clusters?at={}", rfc3339(future)),
    ] {
        let (status, _) = get(&app, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
}
