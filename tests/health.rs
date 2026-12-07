//! The health endpoint (`App::health`): the database and the app's own checks, never
//! limited, and nowhere it could be confused with the admin or the API.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::settings::RateLimitSettings;
use cadmus::{AdminError, App, AuthConfig, Rate};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

async fn get(router: &Router, path: &str) -> (StatusCode, Option<String>, Value) {
    let request = Request::get(path)
        .header("x-forwarded-for", "203.0.113.9")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cache = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        cache,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn app() -> App {
    let db = common::database().await;
    let auth = AuthConfig::new(SECRET)
        .unwrap()
        .client_ip_header("X-Forwarded-For")
        .unwrap();
    let app = App::new(db, auth).rate_limit(RateLimitSettings {
        anonymous: Rate::per_minute(2),
        ..Default::default()
    });
    app.migrate().await.unwrap();
    app
}

#[tokio::test]
async fn the_endpoint_checks_the_database_and_is_never_limited() {
    let router = app().await.health("/health").router().unwrap();
    for _ in 0..5 {
        let (status, cache, body) = get(&router, "/health").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["checks"]["database"], "ok");
        assert_eq!(cache.as_deref(), Some("no-store"));
    }
    // Everything else is still limited.
    let statuses: Vec<StatusCode> =
        futures_util::future::join_all((0..3).map(|_| get(&router, "/api/auth/me")))
            .await
            .into_iter()
            .map(|(status, ..)| status)
            .collect();
    assert!(
        statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn a_failing_check_of_the_apps_own_makes_it_unhealthy() {
    let router = app()
        .await
        .health("/health")
        .health_check("cache", || async { Ok(()) })
        .health_check("payments", || async {
            Err(AdminError::Config(
                "payments.example.com: connection refused".into(),
            ))
        })
        .router()
        .unwrap();
    let (status, _, body) = get(&router, "/health").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "down");
    assert_eq!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["cache"], "ok");
    assert_eq!(body["checks"]["payments"], "down");
    assert!(
        !body.to_string().contains("connection refused"),
        "errors are logged, not shown: {body}"
    );
}

#[tokio::test]
async fn the_path_must_be_outside_the_admin_and_the_api() {
    for path in ["/api/health", "/admin/health", "health"] {
        assert!(app().await.health(path).router().is_err(), "{path}");
    }
}
