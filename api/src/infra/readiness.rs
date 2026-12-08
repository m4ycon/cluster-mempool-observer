use crate::infra::state::AppState;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use shared::api::{HealthReport, NodeReport, StartupPhase};
use shared::models::GetBlockchainInfoModel;
use std::sync::{Arc, RwLock};

/// Startup progress, shared between the bootstrap task and the http handlers.
#[derive(Clone)]
pub struct Readiness {
    inner: Arc<RwLock<Inner>>,
}

#[derive(Debug, Clone)]
struct Inner {
    phase: StartupPhase,
    node: NodeReport,
}

impl Default for Readiness {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(Inner {
                phase: StartupPhase::WaitingForNode,
                node: NodeReport::default(),
            })),
        }
    }
}

impl Readiness {
    /// Records a successful `getblockchaininfo`.
    pub fn record_node(&self, info: &GetBlockchainInfoModel) {
        self.write(|inner| {
            inner.node = NodeReport {
                reachable: true,
                error: None,
                blocks: Some(info.blocks),
                headers: Some(info.headers),
                verification_progress: Some(info.verification_progress),
                initial_block_download: Some(info.initial_block_download),
                mempool_loaded: None,
            };
        });
    }

    /// Records a successful `getmempoolinfo`, on top of the last `record_node`.
    pub fn record_mempool_loaded(&self, loaded: bool) {
        self.write(|inner| inner.node.mempool_loaded = Some(loaded));
    }

    /// Records a node that could not be reached.
    pub fn record_node_error(&self, error: impl std::fmt::Display) {
        self.write(|inner| {
            inner.node = NodeReport {
                reachable: false,
                error: Some(error.to_string()),
                ..NodeReport::default()
            };
        });
    }

    pub fn set_phase(&self, phase: StartupPhase) {
        self.write(|inner| inner.phase = phase);
    }

    pub fn is_ready(&self) -> bool {
        self.read(|inner| inner.phase) == StartupPhase::Ready
    }

    pub fn report(&self) -> HealthReport {
        let inner = self.read(|inner| inner.clone());
        HealthReport {
            ready: inner.phase == StartupPhase::Ready,
            phase: inner.phase,
            node: inner.node,
        }
    }

    fn write(&self, f: impl FnOnce(&mut Inner)) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
    }

    fn read<T>(&self, f: impl FnOnce(&Inner) -> T) -> T {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }
}

/// Middleware that rejects data routes until bootstrap has finished.
pub async fn require_ready(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if state.readiness.is_ready() {
        return next.run(request).await;
    }

    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", "10")],
        axum::Json(state.readiness.report()),
    )
        .into_response()
}
