//! The cache: `Cache` in handlers, `get_or_set`, routes kept with `.cached(..)`, and a store
//! that fails (the site keeps working).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::{Json, Router};
use cadmus::routing::{ApiRoutes, get};
use cadmus::{AdminError, ApiResult, App, AuthConfig, Cache, CacheStore, MemoryCache};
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
