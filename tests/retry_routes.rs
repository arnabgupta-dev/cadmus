//! Routes tried again when the database fails them for a moment (`RetryLayer`,
//! `ApiMethod::retry`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use cadmus::retry::{Retry, RetryLayer};
use cadmus::routing::{ApiRoutes, get, put};
use cadmus::{AdminError, ApiResult, App, AuthConfig};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn dropped() -> AdminError {
    AdminError::Db(sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
        "connection reset by peer".into(),
    )))
}

/// Fails the first `failures` calls with a dropped connection.
#[derive(Clone)]
struct Flaky {
    calls: Arc<AtomicU32>,
    failures: u32,
}

impl Flaky {
    fn call(&self) -> Result<u32, AdminError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n <= self.failures {
            Err(dropped())
        } else {
            Ok(n)
        }
    }
}

async fn read(State(flaky): State<Flaky>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "calls": flaky.call()? })))
}

async fn save(State(flaky): State<Flaky>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let calls = flaky.call()?;
    Ok(Json(json!({ "calls": calls, "body": body })))
}

async fn refused(State(flaky): State<Flaky>) -> ApiResult<Json<Value>> {
    flaky.calls.fetch_add(1, Ordering::SeqCst);
    Err(AdminError::Config("not a failure of the moment".into()).into())
}

fn quick() -> Retry {
    Retry::new().attempts(3).fixed(Duration::from_millis(1))
}

async fn router(failures: u32) -> (Router, Arc<AtomicU32>) {
    let db = common::database().await;
    let calls = Arc::new(AtomicU32::new(0));
    let flaky = Flaky {
        calls: Arc::clone(&calls),
        failures,
    };
    let documented = ApiRoutes::new()
        .route("/api/read", get(read).retry(quick()))
        .route("/api/save", put(save).retry(quick()))
        .route("/api/refused", get(refused).retry(quick()))
        .route("/api/plain", get(read));
    let own = Router::new()
        .route("/api/create", post(save))
        .route(
            "/api/create-retried",
            post(save).layer(RetryLayer::new(quick()).any_method()),
        )
        .route(
            "/api/post-default",
            post(save).layer(RetryLayer::new(quick())),
        );
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .api_routes(documented.with_state(flaky.clone()))
        .routes(own.with_state(flaky));
    app.migrate().await.unwrap();
    (app.router().unwrap(), calls)
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_route_is_tried_again_until_it_works_within_the_attempts() {
    let (app, calls) = router(2).await;
    let (status, reply) = send(&app, "GET", "/api/read", None).await;
    assert_eq!((status, reply["calls"].as_u64()), (StatusCode::OK, Some(3)));

    // The body is sent again with each attempt.
    let (app, _) = router(1).await;
    let (status, reply) = send(&app, "PUT", "/api/save", Some(json!({ "n": 7 }))).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply, json!({ "calls": 2, "body": { "n": 7 } }));

    // Out of attempts: the last failure is the answer.
    let (app, calls_too_many) = router(10).await;
    let (status, _) = send(&app, "GET", "/api/read", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls_too_many.load(Ordering::SeqCst), 3);
    let _ = calls;
}

#[tokio::test]
async fn only_failures_of_the_moment_on_repeatable_methods_are_retried() {
    let (app, calls) = router(1).await;
    let (status, _) = send(&app, "GET", "/api/refused", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "other errors are not retried"
    );

    let (app, calls) = router(1).await;
    let (status, _) = send(&app, "GET", "/api/plain", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "without the layer");

    let (app, calls) = router(1).await;
    let (status, _) = send(&app, "POST", "/api/post-default", Some(json!({}))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "POST needs any_method");

    let (app, calls) = router(1).await;
    let (status, _) = send(&app, "POST", "/api/create-retried", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let _ = send(&app, "POST", "/api/create", Some(json!({}))).await;
}

#[test]
fn database_failures_of_the_moment_are_recognised() {
    assert!(dropped().is_transient());
    let says = |text: &str| {
        AdminError::Db(sea_orm::DbErr::Exec(sea_orm::RuntimeErr::Internal(
            text.into(),
        )))
        .is_transient()
    };
    assert!(says(
        "error returned from database: deadlock detected (40P01)"
    ));
    assert!(says("could not serialize access due to concurrent update"));
    assert!(says("1213 (40001): Deadlock found when trying to get lock"));
    assert!(says("database is locked"));
    assert!(!says("duplicate key value violates unique constraint"));
    assert!(!AdminError::NotFound("x".into()).is_transient());
}
