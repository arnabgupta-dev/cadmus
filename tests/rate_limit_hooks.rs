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

/// An address's allowance is counted before the app's own function is asked who is calling,
/// and every limit a request counts against must allow it.
#[tokio::test]
async fn an_address_limit_comes_first_and_limits_stack() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let db = common::database().await;
    let auth = AuthConfig::new(SECRET)
        .unwrap()
        .client_ip_header("X-Forwarded-For")
        .unwrap();
    let routes = Router::new().route("/api/shop/ping", get(|| async { "pong" }));
    let app = App::new(db, auth)
        .routes(routes)
        .rate_limit_per_address(Rate::per_minute(4))
        .rate_limit_by(move |request| {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                let key = request.headers.get("x-api-key")?.to_str().ok()?.to_owned();
                let (customer, _) = key.split_once('.')?;
                // The customer's plan allows 4 a minute, and each key 2 of them.
                Some(
                    RateKey::new(format!("customer:{customer}"))
                        .rate(Rate::per_minute(4))
                        .also(format!("key:{key}"), Rate::per_minute(2)),
                )
            }
        });
    app.migrate().await.unwrap();
    let app = app.router().unwrap();
    let ping = |key: &str, address: &str| {
        app.clone().oneshot(
            Request::get("/api/shop/ping")
                .header("x-api-key", key)
                .header("x-forwarded-for", address)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let status = |response: Result<axum::response::Response, _>| {
        let response: axum::response::Response = response.unwrap();
        response.status()
    };

    // The key's own limit: two, though the plan has room for more. The refused third still
    // counts against the plan, which was checked first.
    assert_eq!(status(ping("acme.one", "10.0.0.1").await), StatusCode::OK);
    assert_eq!(status(ping("acme.one", "10.0.0.1").await), StatusCode::OK);
    assert_eq!(
        status(ping("acme.one", "10.0.0.1").await),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another key of the customer: the plan's fourth.
    assert_eq!(status(ping("acme.two", "10.0.0.1").await), StatusCode::OK);
    // The plan is used up, whatever key.
    assert_eq!(
        status(ping("acme.three", "10.0.0.2").await),
        StatusCode::TOO_MANY_REQUESTS
    );
    // The first address has used its four: refused before the function is even asked.
    let before = asked.load(Ordering::SeqCst);
    assert_eq!(
        status(ping("globex.one", "10.0.0.1").await),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(asked.load(Ordering::SeqCst), before, "no lookup was made");
    // Another address, another customer: let through.
    assert_eq!(status(ping("globex.one", "10.0.0.3").await), StatusCode::OK);
}
