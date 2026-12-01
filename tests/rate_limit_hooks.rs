//! Rate limits counted the app's own way (`rate_limit_by`), with header names of its own, and
//! what happens while the counter store is down.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use cadmus::{AdminError, App, AuthConfig, Decision, Rate, RateKey, RateLimitStore, StoreDown};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// A shared store whose server is down.
struct Down;

#[async_trait::async_trait]
impl RateLimitStore for Down {
    async fn hit(&self, _key: &str, _rate: Rate) -> Result<Decision, AdminError> {
        Err(AdminError::Config("connection refused".into()))
    }
}

/// Each customer may make 3 requests a minute, whichever of its keys it uses. The key is
/// `<customer>.<secret>` in `X-API-Key`.
async fn app(configure: impl FnOnce(App) -> App) -> Router {
    let db = common::database().await;
    let routes = Router::new().route("/api/shop/ping", get(|| async { "pong" }));
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .routes(routes)
        .rate_limit_by(|request| async move {
            let key = request.headers.get("x-api-key")?.to_str().ok()?;
            let (customer, _) = key.split_once('.')?;
            Some(RateKey::new(format!("customer:{customer}")).rate(Rate::per_minute(3)))
        });
    let app = configure(app);
    app.migrate().await.unwrap();
    app.router().unwrap()
}

async fn ping(app: &Router, key: &str) -> (StatusCode, Option<String>) {
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/shop/ping")
                .header("x-api-key", key)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let limit = response
        .headers()
        .get("x-ratelimit-limit")
        .map(|v| v.to_str().unwrap().to_owned());
    (response.status(), limit)
}

#[tokio::test]
async fn all_keys_of_a_customer_share_its_allowance() {
    let app = app(|app| {
        app.rate_limit_headers(
            "X-RateLimit-Limit",
            "X-RateLimit-Remaining",
            "X-RateLimit-Reset",
        )
        .unwrap()
    })
    .await;
    for key in ["acme.one", "acme.two", "acme.one"] {
        let (status, limit) = ping(&app, key).await;
        assert_eq!(status, StatusCode::OK, "{key}");
        assert_eq!(
            limit.as_deref(),
            Some("3"),
            "the headers have the names given"
        );
    }
    let (status, _) = ping(&app, "acme.three").await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "a fourth key does not help"
    );
    // Another customer has an allowance of its own.
    let (status, _) = ping(&app, "globex.one").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn while_the_store_is_down_requests_pass_count_in_memory_or_are_refused() {
    let allow = app(|app| app.rate_limit_store(Down)).await;
    for _ in 0..5 {
        assert_eq!(ping(&allow, "acme.one").await.0, StatusCode::OK);
    }

    let memory = app(|app| {
        app.rate_limit_store(Down)
            .rate_limit_store_down(StoreDown::Memory)
    })
    .await;
    for _ in 0..3 {
        assert_eq!(ping(&memory, "acme.one").await.0, StatusCode::OK);
    }
    assert_eq!(
        ping(&memory, "acme.one").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );

    let refuse = app(|app| {
        app.rate_limit_store(Down)
            .rate_limit_store_down(StoreDown::Refuse)
    })
    .await;
    assert_eq!(
        ping(&refuse, "acme.one").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn header_names_are_checked() {
    let error = tokio::runtime::Runtime::new().unwrap().block_on(async {
        App::new(common::database().await, AuthConfig::new(SECRET).unwrap())
            .rate_limit_headers("Bad Name", "x", "y")
            .err()
            .unwrap()
            .to_string()
    });
    assert!(error.contains("Bad Name"), "{error}");
}
