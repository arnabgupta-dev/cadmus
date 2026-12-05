//! A cache: values kept for a while so they need not be worked out again, in this process's
//! memory or in Redis (shared by every copy of the server).
//!
//! The cache never takes the site down: when its store fails (Redis is unreachable, a value
//! no longer reads), the failure is logged and treated as a miss, so the value is worked out
//! as if nothing had been kept.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::response::IntoResponse;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::AdminError;

/// Where cached values are kept. [`MemoryCache`] is the default; [`RedisCache`] (with the
/// `redis` feature) shares them between copies of the server. Implement it for another
/// store and pass it to [`crate::App::cache_store`].
#[async_trait]
pub trait CacheStore: Send + Sync + 'static {
    /// The value under `key`, if there is one that has not expired.
    ///
    /// # Errors
    /// A failure of the store; Cadmus treats it as a miss.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AdminError>;

    /// Keeps `value` under `key` for `ttl`.
    ///
    /// # Errors
    /// A failure of the store; Cadmus logs it.
    async fn set(&self, key: &str, value: Vec<u8>, ttl: Duration) -> Result<(), AdminError>;

    /// Forgets the value under `key`.
    ///
    /// # Errors
    /// A failure of the store; Cadmus logs it.
    async fn delete(&self, key: &str) -> Result<(), AdminError>;
}

/// Values in this process's memory: the default [`CacheStore`]. Each copy of the server
/// keeps its own, and a restart clears them. At most `capacity` values are kept (10,000 by
/// default); beyond that, expired ones are dropped first, then those closest to expiring.
pub struct MemoryCache {
    capacity: usize,
    entries: Mutex<HashMap<String, (Instant, Vec<u8>)>>,
}

impl Default for MemoryCache {
    fn default() -> Self {
        Self::new(10_000)
    }
}

impl std::fmt::Debug for MemoryCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryCache")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl MemoryCache {
    /// An empty cache keeping at most `capacity` values.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Instant, Vec<u8>)>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl CacheStore for MemoryCache {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AdminError> {
        let mut entries = self.lock();
        match entries.get(key) {
            Some((until, value)) if *until > Instant::now() => Ok(Some(value.clone())),
            Some(_) => {
                entries.remove(key);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn set(&self, key: &str, value: Vec<u8>, ttl: Duration) -> Result<(), AdminError> {
        let now = Instant::now();
        let mut entries = self.lock();
        if entries.len() >= self.capacity && !entries.contains_key(key) {
            entries.retain(|_, (until, _)| *until > now);
            if entries.len() >= self.capacity {
                // Drop the quarter closest to expiring.
                let mut ends: Vec<Instant> = entries.values().map(|(until, _)| *until).collect();
                let cut = (self.capacity / 4).max(1).min(ends.len() - 1);
                ends.select_nth_unstable(cut);
                let before = ends[cut];
                entries.retain(|_, (until, _)| *until > before);
            }
        }
        entries.insert(key.to_owned(), (now + ttl, value));
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), AdminError> {
        self.lock().remove(key);
        Ok(())
    }
}

/// Values in Redis (or Valkey), shared by every copy of the server. Made from
/// `cache.url = "redis://..."` (`rediss://` for TLS), or with [`RedisCache::new`].
///
/// It connects in the background and reconnects by itself; while Redis cannot be reached,
/// each command gives up after `timeout` (a second by default) and counts as a miss.
#[cfg(feature = "redis")]
pub struct RedisCache {
    client: fred::clients::Client,
}

#[cfg(feature = "redis")]
impl std::fmt::Debug for RedisCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedisCache")
    }
}

#[cfg(feature = "redis")]
impl RedisCache {
    /// Connects to the server at `url` (`redis://[user:password@]host[:port][/db]`, or
    /// `rediss://` for TLS), giving up on each command after `timeout`.
    ///
    /// Must be called within a Tokio runtime.
    ///
    /// # Errors
    /// [`AdminError::Config`] if the address does not read.
    pub fn new(url: &str, timeout: Duration) -> Result<Self, AdminError> {
        use fred::prelude::*;
        let config = Config::from_url(url)
            .map_err(|e| AdminError::Config(format!("cache.url does not read: {e}")))?;
        let client = Builder::from_config(config)
            .with_performance_config(|perf| perf.default_command_timeout = timeout)
            .with_connection_config(|conn| {
                conn.connection_timeout = timeout;
                conn.internal_command_timeout = timeout;
                conn.max_command_attempts = 1;
            })
            .set_policy(ReconnectPolicy::new_exponential(0, 100, 30_000, 2))
            .build()
            .map_err(|e| AdminError::Config(format!("cache.url: {e}")))?;
        // In the background: the first commands wait for it, within their timeout.
        drop(client.connect());
        Ok(Self { client })
    }
}

#[cfg(feature = "redis")]
fn redis_error(error: fred::error::Error) -> AdminError {
    AdminError::custom(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "cache_unavailable",
        format!("redis: {error}"),
    )
}

#[cfg(feature = "redis")]
#[async_trait]
impl CacheStore for RedisCache {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AdminError> {
        use fred::interfaces::KeysInterface;
        self.client
            .get::<Option<Vec<u8>>, _>(key)
            .await
            .map_err(redis_error)
    }

    async fn set(&self, key: &str, value: Vec<u8>, ttl: Duration) -> Result<(), AdminError> {
        use fred::interfaces::KeysInterface;
        let millis = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX).max(1);
        self.client
            .set::<(), _, _>(
                key,
                value,
                Some(fred::types::Expiration::PX(millis)),
                None,
                false,
            )
            .await
            .map_err(redis_error)
    }

    async fn delete(&self, key: &str) -> Result<(), AdminError> {
        use fred::interfaces::KeysInterface;
        self.client
            .del::<i64, _>(key)
            .await
            .map(|_| ())
            .map_err(redis_error)
    }
}

/// The app's cache: get one in a handler by taking `Cache` as an argument, or from
/// [`crate::App::cache`] for jobs and tasks. Values are kept as JSON, under keys starting
/// with the cache's prefix (`cache.prefix`, `cadmus:` by default), so several apps can share
/// one Redis.
///
/// ```ignore
/// async fn prices(cache: Cache, State(db): State<DatabaseConnection>) -> ApiResult<Json<Prices>> {
///     let prices = cache
///         .get_or_set("prices", Duration::from_secs(60), || prices::load(&db))
///         .await?;
///     Ok(Json(prices))
/// }
/// ```
#[derive(Clone)]
pub struct Cache {
    store: Arc<dyn CacheStore>,
    prefix: Arc<str>,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl Cache {
    /// A cache over `store`, its keys starting with `prefix`.
    #[must_use]
    pub fn new(store: impl CacheStore, prefix: &str) -> Self {
        Self::shared(Arc::new(store), prefix)
    }

    pub(crate) fn shared(store: Arc<dyn CacheStore>, prefix: &str) -> Self {
        Self {
            store,
            prefix: prefix.into(),
        }
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    /// The value kept under `key`, if there is one and it reads as a `T`. A failure of the
    /// store is logged and answers `None`.
    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let bytes = match self.store.get(&self.key(key)).await {
            Ok(bytes) => bytes?,
            Err(error) => {
                tracing::warn!(%error, key, "the cache could not be read; working it out");
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(%error, key, "a cached value no longer reads; working it out");
                None
            }
        }
    }

    /// Keeps `value` under `key` for `ttl`. A failure of the store is logged.
    pub async fn set<T: Serialize + ?Sized>(&self, key: &str, value: &T, ttl: Duration) {
        let bytes = match serde_json::to_vec(value) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, key, "a value could not be cached");
                return;
            }
        };
        if let Err(error) = self.store.set(&self.key(key), bytes, ttl).await {
            tracing::warn!(%error, key, "the cache could not be written");
        }
    }

    /// Forgets the value under `key`, as after a change that makes it wrong. A failure of
    /// the store is logged.
    pub async fn delete(&self, key: &str) {
        if let Err(error) = self.store.delete(&self.key(key)).await {
            tracing::warn!(%error, key, "the cache could not be cleared");
        }
    }

    /// The value under `key`; if there is none, works it out with `compute`, keeps it for
    /// `ttl` and returns it. An error of `compute` is returned and nothing is kept.
    ///
    /// # Errors
    /// `compute`'s error.
    pub async fn get_or_set<T, E, F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        compute: F,
    ) -> Result<T, E>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        if let Some(value) = self.get(key).await {
            return Ok(value);
        }
        let value = compute().await?;
        self.set(key, &value, ttl).await;
        Ok(value)
    }

    /// Raw bytes, for the route cache.
    pub(crate) async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        match self.store.get(&self.key(key)).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, "the cache could not be read");
                None
            }
        }
    }

    pub(crate) async fn set_bytes(&self, key: &str, bytes: Vec<u8>, ttl: Duration) {
        if let Err(error) = self.store.set(&self.key(key), bytes, ttl).await {
            tracing::warn!(%error, "the cache could not be written");
        }
    }
}

/// Keeps a route's answers to `GET` for a while, and answers again from the cache: add it to
/// a route as any layer, or with [`crate::routing::ApiMethod::cached`].
///
/// - Answers are kept per address (path and query) and per login: a request carrying an
///   `Authorization` header or cookies has entries of its own, so nobody is shown what was
///   worked out for someone else. The `Accept` and `Accept-Language` headers count too.
/// - Only `200` answers are kept, of at most 1 MiB, of known length, without a
///   `Set-Cookie`, and not marked `Cache-Control: no-store`.
/// - When the cache's store fails, the route runs as if there were no cache.
///
/// ```ignore
/// use std::time::Duration;
/// use cadmus::cache::CacheLayer;
///
/// let routes = Router::new().route(
///     "/prices",
///     get(prices).layer(CacheLayer::new(Duration::from_secs(60))),
/// );
/// ```
#[derive(Clone, Debug)]
pub struct CacheLayer {
    ttl: Duration,
    max_body: usize,
}

impl CacheLayer {
    /// Keeps answers for `ttl`.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            max_body: 1024 * 1024,
        }
    }

    /// The largest answer kept (default 1 MiB).
    #[must_use]
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }
}

impl<S> tower::Layer<S> for CacheLayer {
    type Service = CacheService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CacheService {
            inner,
            layer: self.clone(),
        }
    }
}

/// The service [`CacheLayer`] wraps a route in.
#[derive(Clone, Debug)]
pub struct CacheService<S> {
    inner: S,
    layer: CacheLayer,
}

/// An answer as kept.
#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    headers: Vec<(String, String)>,
    body: String,
}

/// The key of a request's answer: the address, the headers the answer may depend on, and a
/// digest of its credentials.
fn route_key(parts: &axum::http::request::Parts) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let headers = &parts.headers;
    let text = |name: axum::http::HeaderName| {
        headers
            .get_all(name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut hash = Sha256::new();
    for name in [
        axum::http::header::AUTHORIZATION,
        axum::http::header::COOKIE,
        axum::http::header::ACCEPT,
        axum::http::header::ACCEPT_LANGUAGE,
    ] {
        hash.update(text(name).as_bytes());
        hash.update([0]);
    }
    let mut key = format!("route:{}:", parts.uri);
    for byte in &hash.finalize()[..16] {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

impl<S> tower::Service<axum::extract::Request> for CacheService<S>
where
    S: tower::Service<
            axum::extract::Request,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = axum::response::Response;
    type Error = std::convert::Infallible;
    type Future = std::pin::Pin<
        Box<dyn Future<Output = Result<axum::response::Response, std::convert::Infallible>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: axum::extract::Request) -> Self::Future {
        use axum::body::{Body, HttpBody};
        use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
        use base64::Engine;

        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let layer = self.layer.clone();
        Box::pin(async move {
            let cache = request.extensions().get::<Cache>().cloned();
            let (Some(cache), true) = (cache, request.method() == Method::GET) else {
                return inner.call(request).await;
            };
            let (parts, body) = request.into_parts();
            let key = route_key(&parts);
            if let Some(bytes) = cache.get_bytes(&key).await
                && let Ok(stored) = serde_json::from_slice::<Stored>(&bytes)
                && let Ok(body) = base64::engine::general_purpose::STANDARD.decode(&stored.body)
            {
                let mut response = axum::response::Response::new(Body::from(body));
                for (name, value) in stored.headers {
                    if let (Ok(name), Ok(value)) =
                        (HeaderName::try_from(name), HeaderValue::try_from(value))
                    {
                        response.headers_mut().append(name, value);
                    }
                }
                return Ok(response);
            }
            let response = inner
                .call(axum::extract::Request::from_parts(parts, body))
                .await?;
            let keep = response.status() == StatusCode::OK
                && !response.headers().contains_key(header::SET_COOKIE)
                && !response
                    .headers()
                    .get_all(header::CACHE_CONTROL)
                    .iter()
                    .any(|v| v.to_str().is_ok_and(|v| v.contains("no-store")))
                && response
                    .body()
                    .size_hint()
                    .exact()
                    .is_some_and(|n| n <= layer.max_body as u64);
            if !keep {
                return Ok(response);
            }
            let (parts, body) = response.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, layer.max_body).await else {
                return Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            };
            let headers: Option<Vec<(String, String)>> = parts
                .headers
                .iter()
                .map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
                .collect();
            if let Some(headers) = headers {
                let stored = Stored {
                    headers,
                    body: base64::engine::general_purpose::STANDARD.encode(&bytes),
                };
                if let Ok(json) = serde_json::to_vec(&stored) {
                    cache.set_bytes(&key, json, layer.ttl).await;
                }
            }
            Ok(axum::response::Response::from_parts(
                parts,
                Body::from(bytes),
            ))
        })
    }
}

/// The cache for `url`: `memory://` (or nothing) for this process's memory, `redis://` or
/// `rediss://` for Redis.
pub(crate) fn from_url(url: Option<&str>, prefix: &str) -> Result<Cache, AdminError> {
    let url = url.map(str::trim).filter(|url| !url.is_empty());
    match url {
        None | Some("memory://") => Ok(Cache::new(MemoryCache::default(), prefix)),
        Some(url) if url.starts_with("redis://") || url.starts_with("rediss://") => {
            #[cfg(feature = "redis")]
            {
                Ok(Cache::new(
                    RedisCache::new(url, Duration::from_secs(1))?,
                    prefix,
                ))
            }
            #[cfg(not(feature = "redis"))]
            {
                Err(AdminError::Config(
                    "cache.url is a Redis address, but Cadmus was built without the `redis` \
                     feature; add it in Cargo.toml (`cadmus add redis`)"
                        .into(),
                ))
            }
        }
        Some(other) => Err(AdminError::Config(format!(
            "cache.url `{}` is not memory:// or redis://",
            other.split('@').next_back().unwrap_or_default()
        ))),
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Cache {
    type Rejection = crate::ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Self>().cloned().ok_or_else(|| {
            AdminError::Config(
                "Cache only works in routes given to App::routes or App::api_routes".into(),
            )
            .into()
        })
    }
}

impl crate::routing::ApiInput for Cache {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn values_expire_and_the_oldest_make_room() {
        let cache = MemoryCache::new(4);
        // No sleeping: a value kept for no time has expired as soon as it is read.
        cache
            .set("a", b"1".to_vec(), Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(cache.get("a").await.unwrap(), Some(b"1".to_vec()));
        cache.set("a", b"2".to_vec(), Duration::ZERO).await.unwrap();
        assert_eq!(cache.get("a").await.unwrap(), None);
        assert!(
            cache.lock().is_empty(),
            "an expired value is dropped when read"
        );

        for (n, key) in ["b", "c", "d", "e"].iter().enumerate() {
            let ttl = Duration::from_secs(10 + n as u64);
            cache.set(key, vec![0], ttl).await.unwrap();
        }
        cache
            .set("f", vec![0], Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(
            cache.get("b").await.unwrap(),
            None,
            "closest to expiring went"
        );
        assert!(cache.get("f").await.unwrap().is_some());
        assert!(cache.lock().len() <= 4);
    }

    #[test]
    fn addresses_pick_the_store() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        assert!(from_url(None, "x:").is_ok());
        assert!(from_url(Some("memory://"), "x:").is_ok());
        let error = from_url(Some("memcached://user:secret@host"), "x:").unwrap_err();
        assert!(!error.to_string().contains("secret"), "{error}");
    }
}
