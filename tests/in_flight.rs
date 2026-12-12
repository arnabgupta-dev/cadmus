//! Limits on requests in flight at once (`RateKey::concurrent`), held until the answer has
//! been sent, and the counters in Redis shared by several copies of the server.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use cadmus::{App, AuthConfig, Rate, RateKey, RateLimitStore};
use http_body_util::BodyExt;
use tokio::sync::{Semaphore, mpsc};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// What the routes wait on: `/slow` answers once given a permit, and `/stream` sends its
/// headers at once and its body once given a permit.
#[derive(Clone)]
struct Gate {
    open: Arc<Semaphore>,
    entered: mpsc::UnboundedSender<()>,
}

/// An app whose customers (the part of `X-API-Key` before the dot) may each have two
/// requests in flight, or what `limit` says.
async fn app(
    limit: u32,
    configure: impl FnOnce(App) -> App,
) -> (Router, Arc<Semaphore>, mpsc::UnboundedReceiver<()>) {
    let open = Arc::new(Semaphore::new(0));
    let (entered, arrived) = mpsc::unbounded_channel();
    let gate = Gate {
        open: Arc::clone(&open),
        entered,
    };
    let slow = gate.clone();
    let stream = gate.clone();
    let routes = Router::new()
        .route(
            "/api/shop/slow",
            get(move || {
                let gate = slow.clone();
                async move {
                    gate.entered.send(()).unwrap();
                    gate.open.acquire().await.unwrap().forget();
                    "done"
                }
            }),
        )
        .route(
            "/api/shop/stream",
            get(move || {
                let gate = stream.clone();
                async move {
                    gate.entered.send(()).unwrap();
                    let body = futures_util::stream::once(async move {
                        gate.open.acquire().await.unwrap().forget();
                        Ok::<_, Infallible>("the end")
                    });
                    Response::new(Body::from_stream(body))
                }
            }),
        )
        .route("/api/shop/quick", get(|| async { "quick" }));
    let db = common::database().await;
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .routes(routes)
        .rate_limit_by(move |request| async move {
            let key = request.headers.get("x-api-key")?.to_str().ok()?;
            let (customer, _) = key.split_once('.')?;
            Some(
                RateKey::new(format!("customer:{customer}"))
                    .rate(Rate::per_minute(1000))
                    .concurrent(limit),
            )
        });
    let app = configure(app);
    app.migrate().await.unwrap();
    (app.router().unwrap(), open, arrived)
}

fn get_as(path: &str, key: &str) -> Request<Body> {
    Request::get(path)
        .header("x-api-key", key)
        .body(Body::empty())
        .unwrap()
}

async fn status(app: &Router, path: &str, key: &str) -> StatusCode {
    app.clone()
        .oneshot(get_as(path, key))
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_customer_has_at_most_its_limit_in_flight() {
    let (app, open, mut arrived) = app(2, |app| app).await;
    let first = tokio::spawn(app.clone().oneshot(get_as("/api/shop/slow", "acme.one")));
    let second = tokio::spawn(app.clone().oneshot(get_as("/api/shop/slow", "acme.two")));
    arrived.recv().await.unwrap();
    arrived.recv().await.unwrap();

    // A third, with any of the customer's keys, is refused at once.
    let refused = app
        .clone()
        .oneshot(get_as("/api/shop/quick", "acme.three"))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["retry-after"], "1");
    let body = refused.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "too_many_concurrent_requests");

    // Another customer is not held back.
    assert_eq!(
        status(&app, "/api/shop/quick", "globex.one").await,
        StatusCode::OK
    );

    // Once one has been answered, there is room for one more.
    open.add_permits(1);
    let done = first.await.unwrap().unwrap();
    assert_eq!(done.status(), StatusCode::OK);
    done.into_body().collect().await.unwrap();
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::OK
    );
    open.add_permits(1);
    second.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_streamed_answer_holds_its_place_until_it_ends() {
    let (app, open, mut arrived) = app(1, |app| app).await;
    let streaming = app
        .clone()
        .oneshot(get_as("/api/shop/stream", "acme.one"))
        .await
        .unwrap();
    arrived.recv().await.unwrap();
    assert_eq!(streaming.status(), StatusCode::OK, "the headers are sent");
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::TOO_MANY_REQUESTS,
        "the body is still being sent"
    );
    open.add_permits(1);
    let body = streaming.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"the end");
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_client_that_goes_away_gives_its_place_back() {
    let (app, _open, mut arrived) = app(1, |app| app).await;
    let waiting = tokio::spawn(app.clone().oneshot(get_as("/api/shop/slow", "acme.one")));
    arrived.recv().await.unwrap();
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The connection drops, and the request's future with it.
    waiting.abort();
    let _ = waiting.await;
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::OK
    );

    // A streamed answer whose client stops reading.
    let streaming = app
        .clone()
        .oneshot(get_as("/api/shop/stream", "acme.one"))
        .await
        .unwrap();
    arrived.recv().await.unwrap();
    drop(streaming);
    assert_eq!(
        status(&app, "/api/shop/quick", "acme.one").await,
        StatusCode::OK
    );
}

/// A store that is down: the limit of requests in flight follows `rate_limit_store_down`
/// like the allowance does.
struct Down;

#[async_trait::async_trait]
impl RateLimitStore for Down {
    async fn hit(&self, _key: &str, rate: Rate) -> Result<cadmus::Decision, cadmus::AdminError> {
        Ok(cadmus::Decision {
            allowed: true,
            limit: rate.count(),
            remaining: rate.count(),
            reset_secs: 0,
            retry_after_secs: 0,
        })
    }
    // `enter` is not implemented: the default fails.
}

#[tokio::test]
async fn a_store_that_cannot_count_them_is_treated_as_down() {
    let (memory, open, mut arrived) = app(1, |app| {
        app.rate_limit_store(Down)
            .rate_limit_store_down(cadmus::StoreDown::Memory)
    })
    .await;
    let first = tokio::spawn(memory.clone().oneshot(get_as("/api/shop/slow", "acme.one")));
    arrived.recv().await.unwrap();
    assert_eq!(
        status(&memory, "/api/shop/quick", "acme.one").await,
        StatusCode::TOO_MANY_REQUESTS,
        "counted in memory meanwhile"
    );
    open.add_permits(1);
    first.await.unwrap().unwrap();
    assert_eq!(
        status(&memory, "/api/shop/quick", "acme.one").await,
        StatusCode::OK
    );

    let (allowing, _open, _arrived) = app(1, |app| app.rate_limit_store(Down)).await;
    assert_eq!(
        status(&allowing, "/api/shop/quick", "acme.one").await,
        StatusCode::OK,
        "let through by default"
    );
}

#[cfg(feature = "redis")]
mod redis {
    use super::*;
    use cadmus::{LoginAttemptStore, RedisLoginStore, RedisRateLimitStore};
    use std::time::Duration;

    fn url() -> Option<String> {
        let url = std::env::var("TEST_REDIS_URL").ok();
        if url.is_none() {
            eprintln!("TEST_REDIS_URL is not set; skipped");
        }
        url
    }

    fn prefix(name: &str) -> String {
        format!("test-{}-{name}-{}:", std::process::id(), rand_suffix())
    }

    fn rand_suffix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }

    fn store(url: &str, prefix: &str) -> RedisRateLimitStore {
        RedisRateLimitStore::new(url, Duration::from_secs(2))
            .unwrap()
            .prefix(prefix)
    }

    #[tokio::test]
    async fn allowances_behave_as_in_memory() {
        let Some(url) = url() else { return };
        let store = store(&url, &prefix("hit"));
        let rate = Rate::per_minute(3);
        for left in [2, 1, 0] {
            let decision = store.hit("a", rate).await.unwrap();
            assert!(decision.allowed);
            assert_eq!(decision.remaining, left);
            assert_eq!(decision.limit, 3);
        }
        let refused = store.hit("a", rate).await.unwrap();
        assert!(!refused.allowed);
        assert!((19..=20).contains(&refused.retry_after_secs), "{refused:?}");
        assert!((59..=60).contains(&refused.reset_secs), "{refused:?}");
        assert!(store.hit("b", rate).await.unwrap().allowed);
        assert!(!store.hit("a", Rate::per_minute(0)).await.unwrap().allowed);

        // Refills evenly: 10 a second is one every 100 ms.
        let fast = Rate::per_second(10);
        for _ in 0..10 {
            assert!(store.hit("f", fast).await.unwrap().allowed);
        }
        assert!(!store.hit("f", fast).await.unwrap().allowed);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(store.hit("f", fast).await.unwrap().allowed);
    }

    #[tokio::test]
    async fn two_copies_count_together() {
        let Some(url) = url() else { return };
        let prefix = prefix("copies");
        let (one, open, mut arrived) =
            app(1, |app| app.rate_limit_store(store(&url, &prefix))).await;
        let (two, _open, _arrived) = app(1, |app| app.rate_limit_store(store(&url, &prefix))).await;

        let held = tokio::spawn(one.clone().oneshot(get_as("/api/shop/slow", "acme.one")));
        arrived.recv().await.unwrap();
        assert_eq!(
            status(&two, "/api/shop/quick", "acme.two").await,
            StatusCode::TOO_MANY_REQUESTS,
            "the other copy knows of the request in flight"
        );
        open.add_permits(1);
        held.await
            .unwrap()
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();
        // Given back in the background: within a moment.
        let mut answered = StatusCode::TOO_MANY_REQUESTS;
        for _ in 0..50 {
            answered = status(&two, "/api/shop/quick", "acme.two").await;
            if answered == StatusCode::OK {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(answered, StatusCode::OK);
    }

    #[tokio::test]
    async fn places_of_a_server_that_stopped_come_free() {
        let Some(url) = url() else { return };
        let store = store(&url, &prefix("lease"));
        // A whole second, renewed at 600 ms: each step has 400 ms to spare on a busy machine.
        let lease = Duration::from_millis(1000);
        assert!(store.enter("k", "first", 1, lease).await.unwrap());
        assert!(!store.enter("k", "second", 1, lease).await.unwrap());
        // Renewed, it is still held after its first lease would have ended.
        tokio::time::sleep(Duration::from_millis(600)).await;
        store.renew("k", "first", lease).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!store.enter("k", "second", 1, lease).await.unwrap());
        // Never given back, it comes free when its lease ends.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(store.enter("k", "second", 1, lease).await.unwrap());
        store.leave("k", "second").await.unwrap();
        assert!(store.enter("k", "third", 1, lease).await.unwrap());
    }

    #[tokio::test]
    async fn login_attempts_are_counted_in_windows() {
        let Some(url) = url() else { return };
        let store = RedisLoginStore::new(&url, Duration::from_secs(2))
            .unwrap()
            .prefix(prefix("login"));
        let window = Duration::from_secs(60);
        assert_eq!(store.add("account:ann", window).await.unwrap().0, 1);
        let (attempts, left) = store.add("account:ann", window).await.unwrap();
        assert_eq!(attempts, 2);
        assert!((59..=60).contains(&left), "{left}");
        store.take_back("account:ann").await.unwrap();
        assert_eq!(store.add("account:ann", window).await.unwrap().0, 2);
        store.forget("account:ann").await.unwrap();
        assert_eq!(store.add("account:ann", window).await.unwrap().0, 1);
        // Never below none.
        store.take_back("address:x").await.unwrap();
        assert_eq!(store.add("address:x", window).await.unwrap().0, 1);

        // A window ends.
        let short = Duration::from_secs(1);
        store.add("account:bo", short).await.unwrap();
        store.add("account:bo", short).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(store.add("account:bo", short).await.unwrap().0, 1);
    }

    #[tokio::test]
    async fn logins_are_limited_across_copies() {
        let Some(url) = url() else { return };
        let prefix = prefix("logins");
        let db = common::database().await;
        let mut routers = Vec::new();
        for _ in 0..2 {
            let app = App::new(
                db.clone(),
                AuthConfig::new(SECRET).unwrap().login_limit(2, 60),
            )
            .login_attempt_store(
                RedisLoginStore::new(&url, Duration::from_secs(2))
                    .unwrap()
                    .prefix(prefix.clone()),
            );
            app.migrate().await.unwrap();
            routers.push(app.router().unwrap());
        }
        common::create_staff(&db, "ann", "a-long-password").await;
        let attempt = |router: &Router| {
            router.clone().oneshot(
                Request::post("/api/auth/token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"username": "ann", "password": "wrong-password"}"#,
                    ))
                    .unwrap(),
            )
        };
        assert_eq!(
            attempt(&routers[0]).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            attempt(&routers[1]).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            attempt(&routers[0]).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS,
            "the two copies counted together"
        );
    }
}
