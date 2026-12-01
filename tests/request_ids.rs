//! Request ids: sent back, kept from a caller that gives a plain one, available to handlers,
//! and on every log line of the request.

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::get;
use cadmus::{App, AuthConfig, RequestId};
use http_body_util::BodyExt;
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

async fn app() -> Router {
    let db = common::database().await;
    let routes = Router::new().route(
        "/v1/echo",
        get(|id: RequestId| async move {
            tracing::info!("handling the echo");
            id.to_string()
        }),
    );
    let app = App::new(db, AuthConfig::new(SECRET).unwrap()).routes(routes);
    app.migrate().await.unwrap();
    app.router().unwrap()
}

async fn echo(app: &Router, given: Option<&str>) -> (String, String) {
    let mut request = Request::get("/v1/echo");
    if let Some(given) = given {
        request = request.header("x-request-id", given);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let header = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (header, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Collects what the logger writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn every_request_has_an_id_that_handlers_and_logs_share() {
    let logs = Captured::default();
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .json()
        .with_current_span(true)
        .with_writer(move || writer.clone())
        .init();
    let app = app().await;

    // A new id, sent back and given to the handler.
    let (header, body) = echo(&app, None).await;
    assert_eq!(header.len(), 32, "{header}");
    assert_eq!(body, header);
    let (other, _) = echo(&app, None).await;
    assert_ne!(other, header, "each request has its own");

    // A caller's plain id is kept; anything else is replaced.
    let (kept, body) = echo(&app, Some("trace-42.a:b_c")).await;
    assert_eq!(
        (kept.as_str(), body.as_str()),
        ("trace-42.a:b_c", "trace-42.a:b_c")
    );
    let long = "x".repeat(200);
    for bad in ["has space", "<script>", long.as_str()] {
        let (replaced, _) = echo(&app, Some(bad)).await;
        assert_ne!(replaced, bad);
        assert_eq!(replaced.len(), 32);
    }

    // The handler's line and the access log line both carry the id.
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("trace-42.a:b_c"))
        .collect();
    assert!(
        lines.iter().any(|l| l.contains("handling the echo")),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("\"message\":\"request\"") && l.contains("/v1/echo")),
        "{text}"
    );
}

#[tokio::test]
async fn browsers_on_other_origins_may_read_the_id() {
    let db = common::database().await;
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .cors_origins(["https://app.example.com"])
        .unwrap();
    app.migrate().await.unwrap();
    let response = app
        .router()
        .unwrap()
        .oneshot(
            Request::get("/api/auth/me")
                .header(header::ORIGIN, "https://app.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let exposed = response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(exposed.contains("x-request-id"), "{exposed}");
}
