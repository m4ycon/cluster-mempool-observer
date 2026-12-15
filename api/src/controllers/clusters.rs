use crate::error::ApiError;
use crate::infra::state::{AppClusterService, AppRouter};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::routing::get;
use serde::Deserialize;
use shared::events::ClusterRef;
use time::OffsetDateTime;

pub trait ClustersControllerRouter {
    fn add_cluster_routes(self) -> Self;
}

impl ClustersControllerRouter for AppRouter {
    fn add_cluster_routes(self) -> Self {
        self.route("/clusters", get(clusters))
            .route("/clusters/{id}", get(cluster))
    }
}

#[derive(Debug, Deserialize)]
struct SnapshotQuery {
    #[serde(with = "time::serde::rfc3339")]
    at: OffsetDateTime,
}

/// The clusters active at `at`, as the database recorded them.
async fn clusters(
    State(service): State<AppClusterService>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<Vec<ClusterRef>>, ApiError> {
    Ok(Json(service.snapshot_at(query.at).await?))
}

/// Cluster `id` as it stood at `at`, with its member txids.
async fn cluster(
    State(service): State<AppClusterService>,
    Path(id): Path<i64>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<ClusterRef>, ApiError> {
    Ok(Json(service.cluster_at(id, query.at).await?))
}
