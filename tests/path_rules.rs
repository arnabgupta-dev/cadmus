//! Time limits and compression set per path prefix.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use cadmus::{App, AuthConfig};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

async fn slow() -> &'static str {
    tokio::time::sleep(Duration::from_millis(400)).await;
    "done"
}

/// Enough text for the compression to bother with.
async fn big() -> String {
    "all work and no play ".repeat(200)
}

async fn app() -> Router {
    let db = common::database().await;
    let routes = Router::new()
        .route("/slow", get(slow))
        .route("/api/v1/slow", get(slow))
        .route("/api/v1/ws/slow", get(slow))
        .route("/api/v10/slow", get(slow))
        .route("/api/shop/big", get(big))
        .route("/api/v1/stream/big", get(big))
        .route("/v1/big", get(big))
        .route("/plain/big", get(big));
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .routes(routes)
        .request_timeout(Some(Duration::from_millis(100)))
        .path_timeout("/api/v1", Some(Duration::from_secs(5)))
        .path_timeout("/api/v1/ws", None)
        .path_compression("/api/v1/stream", false)
        .path_compression("/v1", true)
        .path_compression("/admin", true);
    app.migrate().await.unwrap();
    app.router().unwrap()
}

async fn status(app: &Router, path: &str) -> StatusCode {
    app.clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

async fn encoding(app: &Router, path: &str) -> Option<String> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        response.status().is_success() || response.status().is_redirection(),
        "{path}: {}",
        response.status()
    );
    response
        .headers()
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap().to_owned())
}

#[tokio::test]
async fn paths_get_their_own_time_limits() {
    let app = app().await;
    assert_eq!(status(&app, "/slow").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status(&app, "/api/v1/slow").await, StatusCode::OK);
    assert_eq!(
        status(&app, "/api/v1/ws/slow").await,
        StatusCode::OK,
        "no limit"
    );
    // Whole segments only: `/api/v1` does not cover `/api/v10`.
    assert_eq!(
        status(&app, "/api/v10/slow").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn paths_turn_compression_on_or_off() {
    let app = app().await;
    assert_eq!(
        encoding(&app, "/api/shop/big").await.as_deref(),
        Some("gzip")
    );
    assert_eq!(
        encoding(&app, "/api/v1/stream/big").await,
        None,
        "turned off"
    );
    assert_eq!(
        encoding(&app, "/v1/big").await.as_deref(),
        Some("gzip"),
        "turned on"
    );
    assert_eq!(
        encoding(&app, "/plain/big").await,
        None,
        "outside the API, as before"
    );
    // Never the admin, whatever the rules say.
    assert_eq!(encoding(&app, "/admin/login").await, None);
}
