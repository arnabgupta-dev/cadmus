//! The cache: `Cache` in handlers, `get_or_set`, routes kept with `.cached(..)`, and a store
//! that fails (the site keeps working).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::{Json, Router};
use cadmus::routing::{ApiRoutes, get};
use cadmus::{AdminError, ApiResult, App, AuthConfig, Cache, CacheStore, CurrentUser, MemoryCache};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

#[derive(Clone, Default)]
struct Counter(Arc<AtomicU32>);

impl Counter {
    fn next(&self) -> u32 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn count(&self) -> u32 {
        self.0.load(Ordering::SeqCst)
    }
}

async fn report(cache: Cache, State(counter): State<Counter>) -> ApiResult<Json<Value>> {
    let value: u32 = cache
        .get_or_set("report", Duration::from_secs(60), || async {
            Ok::<_, AdminError>(counter.next())
        })
        .await?;
    Ok(Json(json!({ "made": value })))
}

async fn page(State(counter): State<Counter>) -> Json<Value> {
    Json(json!({ "made": counter.next() }))
}

/// A store that is always down.
struct Down;

#[async_trait::async_trait]
impl CacheStore for Down {
    async fn get(&self, _: &str) -> Result<Option<Vec<u8>>, AdminError> {
        Err(AdminError::Config("down".into()))
    }
    async fn set(&self, _: &str, _: Vec<u8>, _: Duration) -> Result<(), AdminError> {
        Err(AdminError::Config("down".into()))
    }
    async fn delete(&self, _: &str) -> Result<(), AdminError> {
        Err(AdminError::Config("down".into()))
    }
}

async fn router(store: impl CacheStore) -> (Router, Counter, Cache) {
    let db = common::database().await;
    let counter = Counter::default();
    let routes = ApiRoutes::new()
        .route("/api/report", get(report))
        .route("/api/page", get(page).cached(Duration::from_secs(60)))
        .route("/api/fresh", get(page));
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .cache_store(store, "test:")
        .api_routes(routes.with_state(counter.clone()));
    app.migrate().await.unwrap();
    let cache = app.cache();
    (app.router().unwrap(), counter, cache)
}

async fn fetch(router: &Router, path: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::get(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn values_are_worked_out_once_and_kept() {
    let (app, counter, cache) = router(MemoryCache::default()).await;
    for _ in 0..3 {
        let (status, reply) = fetch(&app, "/api/report", None).await;
        assert_eq!((status, reply), (StatusCode::OK, json!({ "made": 1 })));
    }
    assert_eq!(counter.count(), 1);

    // Forgotten after a change, the next request works it out again.
    cache.delete("report").await;
    let (_, reply) = fetch(&app, "/api/report", None).await;
    assert_eq!(reply, json!({ "made": 2 }));

    // Values of any serde type, from outside a request too.
    cache
        .set("pair", &("a".to_owned(), 7), Duration::from_secs(5))
        .await;
    assert_eq!(
        cache.get::<(String, i32)>("pair").await,
        Some(("a".into(), 7))
    );
    assert_eq!(
        cache.get::<i32>("pair").await,
        None,
        "the wrong type is a miss"
    );
}

#[tokio::test]
async fn cached_routes_answer_again_per_login() {
    let (app, counter, _) = router(MemoryCache::default()).await;
    let (_, first) = fetch(&app, "/api/page", None).await;
    let (_, again) = fetch(&app, "/api/page", None).await;
    assert_eq!((first, again), (json!({ "made": 1 }), json!({ "made": 1 })));

    // Another query, another login: entries of their own.
    let (_, other) = fetch(&app, "/api/page?x=1", None).await;
    assert_eq!(other, json!({ "made": 2 }));
    let (_, alice) = fetch(&app, "/api/page", Some("session=alice")).await;
    let (_, bob) = fetch(&app, "/api/page", Some("session=bob")).await;
    let (_, alice_again) = fetch(&app, "/api/page", Some("session=alice")).await;
    assert_eq!(
        (alice, bob, alice_again),
        (
            json!({ "made": 3 }),
            json!({ "made": 4 }),
            json!({ "made": 3 })
        )
    );

    // Routes without it run every time.
    fetch(&app, "/api/fresh", None).await;
    fetch(&app, "/api/fresh", None).await;
    assert_eq!(counter.count(), 6);
}

async fn me(user: Option<CurrentUser>, State(counter): State<Counter>) -> Json<Value> {
    Json(json!({
        "user": user.as_ref().map(CurrentUser::username),
        "superuser": user.as_ref().is_some_and(CurrentUser::is_superuser),
        "made": counter.next(),
    }))
}

async fn tenant(
    headers: axum::http::HeaderMap,
    State(counter): State<Counter>,
) -> impl IntoResponse {
    let tenant = headers
        .get("x-tenant")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    (
        [(header::VARY, "X-Tenant")],
        Json(json!({ "tenant": tenant, "made": counter.next() })),
    )
}

async fn send(router: &Router, request: Request<Body>) -> Value {
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn get_with(path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::get(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).unwrap()
}

async fn set_account(db: &sea_orm::DatabaseConnection, active: bool, superuser: bool) {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    let account = cadmus::user::Entity::find()
        .filter(cadmus::user::Column::Username.eq("root"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut account: cadmus::user::ActiveModel = account.into();
    account.is_active = Set(active);
    account.is_superuser = Set(superuser);
    account.update(db).await.unwrap();
}

#[tokio::test]
async fn an_answer_kept_for_one_caller_is_never_given_to_another() {
    let db = common::database().await;
    let counter = Counter::default();
    let routes = ApiRoutes::new().route("/api/me", get(me).cached(Duration::from_secs(60)));
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .api_routes(routes.with_state(counter.clone()));
    app.migrate().await.unwrap();
    let app = app.router().unwrap();
    cadmus::create_superuser(&db, "root", "a long enough password")
        .await
        .unwrap();
    let key = cadmus::new_api_key(&db, "root", "script", None, false)
        .await
        .unwrap();
    let as_root = [("x-api-key", key.as_str())];

    let first = send(&app, get_with("/api/me", &as_root)).await;
    assert_eq!(
        first,
        json!({ "user": "root", "superuser": true, "made": 1 })
    );
    assert_eq!(
        send(&app, get_with("/api/me", &as_root)).await,
        first,
        "kept"
    );

    // Nobody, a made-up key and a made-up token are not shown root's answer.
    for headers in [
        vec![],
        vec![("x-api-key", "cad_madeup")],
        vec![("authorization", "Bearer not-a-token")],
    ] {
        let reply = send(&app, get_with("/api/me", &headers)).await;
        assert_eq!(reply["user"], Value::Null, "{headers:?}");
    }

    // Fewer permissions: the kept answer is not given again.
    set_account(&db, true, false).await;
    let reply = send(&app, get_with("/api/me", &as_root)).await;
    assert_eq!(
        (reply["user"].clone(), reply["superuser"].clone()),
        (json!("root"), json!(false))
    );

    // An account that may no longer log in is nobody, even with its key.
    set_account(&db, false, true).await;
    let reply = send(&app, get_with("/api/me", &as_root)).await;
    assert_eq!(reply["user"], Value::Null);
}

#[tokio::test]
async fn public_routes_share_one_entry_and_check_no_login() {
    let db = common::database().await;
    let counter = Counter::default();
    let routes = ApiRoutes::new()
        .route(
            "/api/prices",
            get(page).cached_public(Duration::from_secs(60)),
        )
        .route(
            "/api/sneaky",
            get(me).cached_public(Duration::from_secs(60)),
        );
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .api_routes(routes.with_state(counter.clone()));
    app.migrate().await.unwrap();
    let app = app.router().unwrap();

    for headers in [
        vec![],
        vec![("authorization", "Bearer whatever")],
        vec![("cookie", "session=alice; theme=dark")],
        vec![("x-api-key", "cad_madeup")],
    ] {
        let reply = send(&app, get_with("/api/prices", &headers)).await;
        assert_eq!(reply, json!({ "made": 1 }), "{headers:?}");
    }

    // A route cached for everyone that reads who asks after all: nothing is kept.
    let one = send(&app, get_with("/api/sneaky", &[])).await;
    let two = send(&app, get_with("/api/sneaky", &[])).await;
    assert_ne!(one["made"], two["made"]);
}

#[tokio::test]
async fn answers_differ_by_the_headers_they_name_in_vary() {
    let db = common::database().await;
    let counter = Counter::default();
    // A route of `App::routes`, with the layer added by hand.
    let routes = Router::new().route(
        "/api/tenant",
        axum::routing::get(tenant)
            .layer(cadmus::cache::CacheLayer::public(Duration::from_secs(60))),
    );
    let app =
        App::new(db, AuthConfig::new(SECRET).unwrap()).routes(routes.with_state(counter.clone()));
    app.migrate().await.unwrap();
    let app = app.router().unwrap();

    let a = send(&app, get_with("/api/tenant", &[("x-tenant", "a")])).await;
    let a_again = send(&app, get_with("/api/tenant", &[("x-tenant", "a")])).await;
    assert_eq!(a, a_again);
    let b = send(&app, get_with("/api/tenant", &[("x-tenant", "b")])).await;
    assert_eq!(b["tenant"], "b", "not tenant a's answer");
}

#[tokio::test]
async fn a_store_that_is_down_is_a_miss_not_an_error() {
    let (app, counter, _) = router(Down).await;
    for n in 1..=2 {
        let (status, reply) = fetch(&app, "/api/report", None).await;
        assert_eq!((status, reply), (StatusCode::OK, json!({ "made": n })));
    }
    let (status, _) = fetch(&app, "/api/page", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(counter.count(), 3);
}

/// Against a real server when `TEST_REDIS_URL` is set (e.g. `redis://127.0.0.1:56379`).
#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_keeps_values_for_every_copy() {
    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        eprintln!("TEST_REDIS_URL is not set; skipped");
        return;
    };
    let prefix = format!("test-{}:", std::process::id());
    let one = Cache::new(
        cadmus::RedisCache::new(&url, Duration::from_secs(2)).unwrap(),
        &prefix,
    );
    let two = Cache::new(
        cadmus::RedisCache::new(&url, Duration::from_secs(2)).unwrap(),
        &prefix,
    );
    one.set("shared", &json!({ "n": 1 }), Duration::from_secs(60))
        .await;
    assert_eq!(two.get::<Value>("shared").await, Some(json!({ "n": 1 })));
    two.delete("shared").await;
    assert_eq!(one.get::<Value>("shared").await, None);

    // Bytes that are not text, as whole answers of routes are kept, read back the same.
    let store = cadmus::RedisCache::new(&url, Duration::from_secs(2)).unwrap();
    let bytes = vec![0_u8, 159, 146, 150, 255, b'c', b'd', b'r'];
    let key = format!("{prefix}bytes");
    store
        .set(&key, bytes.clone(), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(store.get(&key).await.unwrap(), Some(bytes));
    store.delete(&key).await.unwrap();

    one.set("short", &1, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(two.get::<i32>("short").await, None, "expired");

    // Nobody listening: each command gives up within the timeout, and it is a miss.
    let nowhere = Cache::new(
        cadmus::RedisCache::new("redis://127.0.0.1:1", Duration::from_millis(300)).unwrap(),
        &prefix,
    );
    let started = std::time::Instant::now();
    assert_eq!(nowhere.get::<i32>("x").await, None);
    let made: Result<i32, AdminError> = nowhere
        .get_or_set("x", Duration::from_secs(1), || async { Ok(5) })
        .await;
    assert_eq!(made.unwrap(), 5);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}
