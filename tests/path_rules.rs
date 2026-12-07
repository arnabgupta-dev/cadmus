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

/// Bodies of a route that takes them whole, and of one that reads them as a stream (as a
/// proxy does) and says how much it got.
async fn body_app() -> Router {
    use axum::body::Bytes;
    use axum::routing::post;
    use futures_util::StreamExt;

    async fn whole(body: Bytes) -> String {
        body.len().to_string()
    }
    async fn streamed(body: Body) -> (StatusCode, String) {
        let mut stream = body.into_data_stream();
        let mut got = 0;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => got += bytes.len(),
                Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, got.to_string()),
            }
        }
        (StatusCode::OK, got.to_string())
    }
    let db = common::database().await;
    let routes = Router::new()
        .route("/api/shop/whole", post(whole))
        .route("/api/shop/streamed", post(streamed))
        .route("/api/files/whole", post(whole))
        .route("/big/whole", post(whole))
        .route("/plain/whole", post(whole));
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .routes(routes)
        .path_body_limit("/api", Some(10))
        .path_body_limit("/api/files", Some(3 * 1024 * 1024))
        .path_body_limit("/big", None);
    app.migrate().await.unwrap();
    app.router().unwrap()
}

/// Sends `size` bytes to `path`, with their length declared or as a stream of unknown length.
async fn send_body(app: &Router, path: &str, size: usize, declared: bool) -> (StatusCode, String) {
    use http_body_util::BodyExt;
    let mut request = Request::post(path);
    let body = if declared {
        request = request.header(header::CONTENT_LENGTH, size);
        Body::from(vec![b'x'; size])
    } else {
        let chunks = vec![b'x'; size]
            .chunks(4)
            .map(|chunk| Ok::<_, std::convert::Infallible>(chunk.to_vec()))
            .collect::<Vec<_>>();
        Body::from_stream(futures_util::stream::iter(chunks))
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn paths_get_their_own_body_limits() {
    let app = body_app().await;
    assert_eq!(
        send_body(&app, "/api/shop/whole", 10, true).await,
        (StatusCode::OK, "10".to_owned())
    );
    // Declared too large: refused before it is read, in the API's error format.
    let (status, body) = send_body(&app, "/api/shop/whole", 11, true).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{body}"));
    assert_eq!(json["error"]["code"], "too_large", "{body}");
    // Not declared: cut off when it goes past the limit (the extractor answers).
    assert_eq!(
        send_body(&app, "/api/shop/whole", 11, false).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let (status, got) = send_body(&app, "/api/shop/streamed", 40, false).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(got.parse::<usize>().unwrap() <= 10, "read {got} bytes");
    assert_eq!(
        send_body(&app, "/api/shop/streamed", 8, false).await,
        (StatusCode::OK, "8".to_owned())
    );

    // A longer prefix allows more, beyond the 2 MiB extractors allow by default.
    let size = 2 * 1024 * 1024 + 512 * 1024;
    assert_eq!(
        send_body(&app, "/api/files/whole", size, true).await,
        (StatusCode::OK, size.to_string())
    );
    assert_eq!(
        send_body(&app, "/api/files/whole", 3 * 1024 * 1024 + 1, false)
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // No limit at all.
    assert_eq!(
        send_body(&app, "/big/whole", size, false).await,
        (StatusCode::OK, size.to_string())
    );
    // A path without a rule keeps the extractors' 2 MiB.
    assert_eq!(
        send_body(&app, "/plain/whole", size, true).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
