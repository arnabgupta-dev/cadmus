//! The health endpoint ([`crate::App::health`]): whether a load balancer or an orchestrator
//! should send this server requests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::error::AdminError;

/// A check of the app's own, from [`crate::App::health_check`].
pub(crate) type CheckFn = Arc<dyn Fn() -> BoxFuture<'static, Result<(), AdminError>> + Send + Sync>;

/// How long each check may take before it counts as failed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// What the endpoint checks.
pub(crate) struct Health {
    pub(crate) db: sea_orm::DatabaseConnection,
    /// Set once the server has been told to stop.
    pub(crate) stopping: Arc<AtomicBool>,
    pub(crate) checks: Vec<(String, CheckFn)>,
}

/// Runs `check` within the time limit: `None` if it passed, else what to say.
async fn outcome<F>(name: &str, check: F) -> Option<&'static str>
where
    F: Future<Output = Result<(), AdminError>>,
{
    match tokio::time::timeout(CHECK_TIMEOUT, check).await {
        Ok(Ok(())) => None,
        Ok(Err(error)) => {
            tracing::warn!(check = name, %error, "health check failed");
            Some("down")
        }
        Err(_) => {
            tracing::warn!(check = name, "health check took longer than 2 seconds");
            Some("timed out")
        }
    }
}

/// `GET <path>`: `200` with `{"status": "ok", "checks": {...}}` when the database and every
/// check of the app's answer, else `503`; `503` with `{"status": "stopping"}` once the
/// server has been told to stop. Errors are logged, never shown.
pub(crate) async fn serve(State(health): State<Arc<Health>>) -> Response {
    let no_store = [(CACHE_CONTROL, "no-store")];
    if health.stopping.load(Ordering::Relaxed) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            no_store,
            Json(json!({ "status": "stopping" })),
        )
            .into_response();
    }
    let database = outcome("database", async {
        health.db.ping().await.map_err(AdminError::from)
    });
    let own = futures_util::future::join_all(
        health
            .checks
            .iter()
            .map(|(name, check)| async move { (name.as_str(), outcome(name, check()).await) }),
    );
    let (database, own) = tokio::join!(database, own);
    let mut checks = Map::new();
    let mut healthy = true;
    for (name, failed) in std::iter::once(("database", database)).chain(own) {
        healthy &= failed.is_none();
        checks.insert(name.to_owned(), Value::from(failed.unwrap_or("ok")));
    }
    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({ "status": if healthy { "ok" } else { "down" }, "checks": checks });
    let mut response = (status, no_store, Json(body)).into_response();
    if healthy {
        // Asked every few seconds: not worth a line in the log each time it is fine.
        response.extensions_mut().insert(crate::server::Quiet);
    }
    response
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn answer(health: Health) -> (StatusCode, Value) {
        let response = serve(State(Arc::new(health))).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn a_server_told_to_stop_says_so_before_checking_anything() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let healthy = Health {
            db: db.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
            checks: Vec::new(),
        };
        assert_eq!(answer(healthy).await.0, StatusCode::OK);
        let stopping = Health {
            db,
            stopping: Arc::new(AtomicBool::new(true)),
            checks: Vec::new(),
        };
        let (status, body) = answer(stopping).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "stopping");
    }
}
