#![cfg(feature = "db_integration_tests")]

use api::db::models::NewCluster;
use api::db::{ClusterVersionUpdate, Repos};
use api::infra::router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use diesel_async::RunQueryDsl;
use futures::TryStreamExt;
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
    active_batches_at(repos, at).await.1.concat()
}

async fn active_batches_at(repos: &Repos, at: OffsetDateTime) -> (usize, Vec<Vec<ActiveCluster>>) {
    let (total, batches) = repos.cluster.find_active_at(at).await.expect("query");
    (total, batches.try_collect().await.expect("batches"))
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

#[tokio::test]
async fn the_active_clusters_come_in_id_ordered_batches_that_add_up_to_the_total() {
    let pool = isolated_pool().await;
    let mut conn = pool.get().await.expect("connection");
    diesel::sql_query(
        "WITH seeded AS ( \
             INSERT INTO clusters (total_fee, total_weight, first_seen_at, status, version) \
             SELECT 100, 400, to_timestamp(0), 'active', 1 FROM generate_series(1, 1001) \
             RETURNING id) \
         INSERT INTO cluster_chunks \
             (cluster_id, version, position, fee, weight, txids, live, created_at) \
         SELECT id, 1, 0, 100, 400, ARRAY['tx' || id], true, to_timestamp(0) FROM seeded",
    )
    .execute(&mut conn)
    .await
    .expect("seed");
    drop(conn);

    let (total, batches) = active_batches_at(&Repos::new(pool), secs(0)).await;

    assert_eq!(total, 1001);
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![500, 500, 1]
    );
    assert!(ids(&batches.concat()).is_sorted());
}

#[tokio::test]
async fn find_active_by_id_at_agrees_with_find_active_at() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool);
    let open = insert(&repos, secs(-60), vec![chunk(&["a"], 100, 400)]).await;
    let closed_before = insert(&repos, secs(-60), vec![chunk(&["c"], 100, 400)]).await;
    let closed_exactly = insert(&repos, secs(-60), vec![chunk(&["d"], 100, 400)]).await;
    let closed_after = insert(&repos, secs(-60), vec![chunk(&["h"], 100, 400)]).await;
    let seen_exactly = insert(&repos, secs(0), vec![chunk(&["e"], 100, 400)]).await;
    let seen_after = insert(&repos, secs(1), vec![chunk(&["f"], 100, 400)]).await;
    evict(&repos, closed_before, secs(-1)).await;
    evict(&repos, closed_exactly, secs(0)).await;
    evict(&repos, closed_after, secs(1)).await;
    replace(&repos, open, &[chunk(&["a", "g"], 200, 800)], secs(10)).await;

    let list = active_at(&repos, secs(0)).await;
    for id in [
        open,
        closed_before,
        closed_exactly,
        closed_after,
        seen_exactly,
        seen_after,
        i64::MAX,
    ] {
        let one = repos
            .cluster
            .find_active_by_id_at(id, secs(0))
            .await
            .expect("query");
        assert_eq!(
            one.as_ref(),
            list.iter().find(|cluster| cluster.id == id),
            "cluster {id}"
        );
    }
}

async fn get(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let (status, body) = get_text(app, path).await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

async fn get_text(app: &axum::Router, path: &str) -> (StatusCode, String) {
    let request = Request::builder().uri(path).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).expect("utf-8"))
}

async fn get_events(app: &axum::Router, at: OffsetDateTime) -> (StatusCode, Vec<Value>) {
    let (status, body) = get_text(app, &format!("/clusters?at={}", rfc3339(at))).await;
    let events = body
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON event per line"))
        .collect();
    (status, events)
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).expect("format")
}

#[tokio::test]
async fn the_list_route_streams_the_total_then_cluster_refs_without_txids() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool.clone());
    let id = insert(
        &repos,
        secs(-60),
        vec![chunk(&["a"], 300, 400), chunk(&["b", "c"], 100, 800)],
    )
    .await;
    let app = router::build(deps(pool).app_state());

    let (status, events) = get_events(&app, secs(0)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        events,
        vec![
            json!({ "event": "total", "payload": 1 }),
            json!({ "event": "clusters", "payload": [{
                "id": id,
                "chunks": [
                    { "tx_count": 1, "fee": 300, "vsize": 100 },
                    { "tx_count": 2, "fee": 100, "vsize": 200 },
                ],
                "total_vsize": 300,
                "total_fee": 400,
                "first_seen_at": rfc3339(secs(-60)),
            }] }),
            json!({ "event": "done" }),
        ]
    );
}

#[tokio::test]
async fn the_list_route_finishes_when_no_cluster_was_active() {
    let app = router::build(deps(isolated_pool().await).app_state());

    let (status, events) = get_events(&app, secs(0)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        events,
        vec![
            json!({ "event": "total", "payload": 0 }),
            json!({ "event": "done" }),
        ]
    );
}

#[tokio::test]
async fn the_cluster_route_answers_with_its_txids_at_the_version_then_current() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool.clone());
    let id = insert(&repos, secs(-60), vec![chunk(&["a"], 300, 400)]).await;
    replace(&repos, id, &[chunk(&["a", "b"], 400, 800)], secs(10)).await;
    let app = router::build(deps(pool).app_state());

    let (status, body) = get(&app, &format!("/clusters/{id}?at={}", rfc3339(secs(0)))).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "id": id,
            "chunks": [{ "txids": ["a"], "tx_count": 1, "fee": 300, "vsize": 100 }],
            "total_vsize": 100,
            "total_fee": 300,
            "first_seen_at": rfc3339(secs(-60)),
        })
    );
}

#[tokio::test]
async fn the_cluster_route_is_not_found_when_the_cluster_was_not_active() {
    let pool = isolated_pool().await;
    let repos = Repos::new(pool.clone());
    let id = insert(&repos, secs(1), vec![chunk(&["a"], 300, 400)]).await;
    let app = router::build(deps(pool).app_state());

    let (status, _) = get(&app, &format!("/clusters/{id}?at={}", rfc3339(secs(0)))).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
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
        "/clusters/1".to_string(),
        format!("/clusters/1?at={}", rfc3339(future)),
    ] {
        let (status, _) = get(&app, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
}
