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
/// default), taking at most [`MemoryCache::max_bytes`] together (64 MiB by default); beyond
/// that, expired ones are dropped first, then those closest to expiring. A value larger than
/// that is not kept.
pub struct MemoryCache {
    capacity: usize,
    max_bytes: usize,
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    values: HashMap<String, (Instant, Vec<u8>)>,
    /// The size of the keys and values kept.
    bytes: usize,
}

impl Entries {
    fn remove(&mut self, key: &str) {
        if let Some((_, value)) = self.values.remove(key) {
            self.bytes -= key.len() + value.len();
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&Instant) -> bool) {
        let mut bytes = self.bytes;
        self.values.retain(|key, (until, value)| {
            let kept = keep(until);
            if !kept {
                bytes -= key.len() + value.len();
            }
            kept
        });
        self.bytes = bytes;
    }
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
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl MemoryCache {
    /// An empty cache keeping at most `capacity` values.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_bytes: 64 * 1024 * 1024,
            entries: Mutex::new(Entries::default()),
        }
    }

    /// The most memory the keys and values may take together (default 64 MiB).
    #[must_use]
    pub fn max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes.max(1);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl CacheStore for MemoryCache {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AdminError> {
        let mut entries = self.lock();
        match entries.values.get(key) {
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
        let size = key.len() + value.len();
        let mut entries = self.lock();
        entries.remove(key);
        if size > self.max_bytes {
            return Ok(());
        }
        let full = |entries: &Entries| {
            entries.values.len() >= self.capacity || entries.bytes + size > self.max_bytes
        };
        if full(&entries) {
            entries.retain(|until| *until > now);
        }
        if full(&entries) {
            // Make room for a while: down to three quarters of the values, or seven eighths
            // of the memory, dropping those closest to expiring first.
            let mut ends: Vec<(Instant, String)> = entries
                .values
                .iter()
                .map(|(key, (until, _))| (*until, key.clone()))
                .collect();
            ends.sort_unstable();
            let count = self.capacity - self.capacity / 4;
            let bytes = (self.max_bytes - self.max_bytes / 8).saturating_sub(size);
            for (_, key) in ends {
                if entries.values.len() < count.max(1) && entries.bytes <= bytes {
                    break;
                }
                entries.remove(&key);
            }
        }
        entries.bytes += size;
        entries.values.insert(key.to_owned(), (now + ttl, value));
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
        Ok(Self {
            client: redis_client(url, timeout, "cache.url")?,
        })
    }
}

/// A client for the Redis server at `url`, connecting in the background and reconnecting by
/// itself, each command giving up after `timeout`. `setting` names where the address came
/// from, for errors.
#[cfg(feature = "redis")]
pub(crate) fn redis_client(
    url: &str,
    timeout: Duration,
    setting: &str,
) -> Result<fred::clients::Client, AdminError> {
    use fred::prelude::*;
    let config = Config::from_url(url)
        .map_err(|e| AdminError::Config(format!("{setting} does not read: {e}")))?;
    let client = Builder::from_config(config)
        .with_performance_config(|perf| perf.default_command_timeout = timeout)
        .with_connection_config(|conn| {
            conn.connection_timeout = timeout;
            conn.internal_command_timeout = timeout;
            conn.max_command_attempts = 1;
        })
        .set_policy(ReconnectPolicy::new_exponential(0, 100, 30_000, 2))
        .build()
        .map_err(|e| AdminError::Config(format!("{setting}: {e}")))?;
    // In the background: the first commands wait for it, within their timeout.
    drop(client.connect());
    Ok(client)
}

#[cfg(feature = "redis")]
pub(crate) fn redis_error(error: fred::error::Error) -> AdminError {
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
        crate::client_spans::redis("GET", self.client.get::<Option<Vec<u8>>, _>(key))
            .await
            .map_err(redis_error)
    }

    async fn set(&self, key: &str, value: Vec<u8>, ttl: Duration) -> Result<(), AdminError> {
        use fred::interfaces::KeysInterface;
        let millis = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX).max(1);
        let set = self.client.set::<(), _, _>(
            key,
            value,
            Some(fred::types::Expiration::PX(millis)),
            None,
            false,
        );
        crate::client_spans::redis("SET", set)
            .await
            .map_err(redis_error)
    }

    async fn delete(&self, key: &str) -> Result<(), AdminError> {
        use fred::interfaces::KeysInterface;
        crate::client_spans::redis("DEL", self.client.del::<i64, _>(key))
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
/// - With [`CacheLayer::new`], answers are kept per address (host, path and query) and per
///   caller. Who sent the request is checked before the cache is: an account has entries of
///   its own, which change when its permissions do, and a token that was logged out, a
///   revoked API key or an account that may no longer log in is answered as nobody. A request
///   without credentials checks no login at all. Credentials themselves (`Authorization`,
///   `X-API-Key`, cookies) count too, so each login has its own entries.
/// - With [`CacheLayer::public`], for answers that are the same for everyone: credentials are
///   not looked at, no login is checked, and everyone is answered from the same entry. If
///   the handler reads who sent the request after all (takes [`crate::CurrentUser`]), its
///   answers are not kept, and a warning says so.
/// - Either way the `Accept` and `Accept-Language` headers count, and so do the headers an
///   answer names in `Vary` (`Vary: *` is not kept).
/// - Only `200` answers are kept, of at most 1 MiB, of known length, without a
///   `Set-Cookie`, and not marked `Cache-Control: no-store` (nor `private`, for a public
///   route).
/// - When the cache's store fails, the route runs as if there were no cache.
///
/// ```ignore
/// use std::time::Duration;
/// use cadmus::cache::CacheLayer;
///
/// let routes = Router::new()
///     .route("/prices", get(prices).layer(CacheLayer::public(Duration::from_secs(60))))
///     .route("/my/orders", get(orders).layer(CacheLayer::new(Duration::from_secs(10))));
/// ```
#[derive(Clone, Debug)]
pub struct CacheLayer {
    ttl: Duration,
    max_body: usize,
    public: bool,
    /// Whether the warning about a public route that reads the caller was given.
    warned: Arc<std::sync::atomic::AtomicBool>,
}

impl CacheLayer {
    /// Keeps answers for `ttl`, per caller.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            max_body: 1024 * 1024,
            public: false,
            warned: Arc::default(),
        }
    }

    /// Keeps answers for `ttl`, the same for everyone: for routes that do not depend on who
    /// asks. No login is checked before answering from the cache.
    #[must_use]
    pub fn public(ttl: Duration) -> Self {
        Self {
            public: true,
            ..Self::new(ttl)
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

/// What is kept of an answer besides its body.
#[derive(serde::Serialize, serde::Deserialize)]
struct Meta {
    headers: Vec<(String, String)>,
    /// The request headers the answer named in `Vary`, with their values then.
    vary: Vec<(String, String)>,
}

/// The start of a kept answer, before the length of its [`Meta`], the meta and the body.
const STORED: &[u8; 4] = b"cdr1";

fn encode(meta: &Meta, body: &[u8]) -> Option<Vec<u8>> {
    let meta = serde_json::to_vec(meta).ok()?;
    let length = u32::try_from(meta.len()).ok()?;
    let mut bytes = Vec::with_capacity(8 + meta.len() + body.len());
    bytes.extend_from_slice(STORED);
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&meta);
    bytes.extend_from_slice(body);
    Some(bytes)
}

fn decode(mut bytes: Vec<u8>) -> Option<(Meta, Vec<u8>)> {
    let rest = bytes.strip_prefix(STORED)?;
    let length = usize::try_from(u32::from_be_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
    let meta = serde_json::from_slice(rest.get(4..4 + length)?).ok()?;
    let start = STORED.len() + 4 + length;
    Some((meta, bytes.split_off(start)))
}

/// Every value of a header, as one text.
fn header_text(headers: &axum::http::HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The headers an answer names in `Vary`, lower-case; `None` for `Vary: *`.
fn vary_names(headers: &axum::http::HeaderMap) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for value in headers.get_all(axum::http::header::VARY) {
        for name in String::from_utf8_lossy(value.as_bytes()).split(',') {
            let name = name.trim().to_ascii_lowercase();
            if name == "*" {
                return None;
            }
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Some(names)
}

/// Who a key is for.
enum Keyed<'a> {
    /// Everyone: nothing of the caller counts.
    Everyone,
    /// The caller: their credentials, and the account they belong to (`None`: nobody).
    Caller(Option<&'a str>),
}

/// The key of a request's answer: a digest of the address as the client sent it (host, path
/// and query, before any nesting took a prefix off), the headers the answer may depend on,
/// and who it is for.
fn route_key(parts: &axum::http::request::Parts, keyed: &Keyed<'_>) -> String {
    use axum::http::header;
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut hash = Sha256::new();
    let mut add = |text: &str| {
        hash.update(text.as_bytes());
        hash.update([0]);
    };
    let uri = parts
        .extensions
        .get::<axum::extract::OriginalUri>()
        .map_or(&parts.uri, |original| &original.0);
    let host = uri
        .authority()
        .map(|a| a.as_str().to_owned())
        .unwrap_or_else(|| header_text(&parts.headers, header::HOST.as_str()));
    add(&host);
    add(uri.path_and_query().map_or("/", |p| p.as_str()));
    for name in [header::ACCEPT, header::ACCEPT_LANGUAGE] {
        add(&header_text(&parts.headers, name.as_str()));
    }
    match keyed {
        Keyed::Everyone => add("everyone"),
        Keyed::Caller(account) => {
            for name in ["authorization", "x-api-key", "cookie"] {
                add(&header_text(&parts.headers, name));
            }
            match account {
                Some(account) => {
                    add("account");
                    add(account);
                }
                None => add("nobody"),
            }
        }
    }
    let mut key = "route:".to_owned();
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
        use std::sync::atomic::Ordering;

        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let layer = self.layer.clone();
        Box::pin(async move {
            let cache = request.extensions().get::<Cache>().cloned();
            let (Some(cache), true) = (cache, request.method() == Method::GET) else {
                return inner.call(request).await;
            };
            let (mut parts, body) = request.into_parts();
            let read = crate::auth::CallerRead::default();
            let key = if layer.public {
                parts.extensions.insert(read.clone());
                route_key(&parts, &Keyed::Everyone)
            } else {
                match crate::auth::caller_for_cache(&mut parts).await {
                    Ok(account) => route_key(&parts, &Keyed::Caller(account.as_deref())),
                    // Who sent it cannot be told: the route answers it as if uncached.
                    Err(error) => {
                        tracing::debug!(%error, "not answering from the cache");
                        return inner
                            .call(axum::extract::Request::from_parts(parts, body))
                            .await;
                    }
                }
            };
            if let Some(bytes) = cache.get_bytes(&key).await
                && let Some((meta, body)) = decode(bytes)
                && meta
                    .vary
                    .iter()
                    .all(|(name, value)| header_text(&parts.headers, name) == *value)
            {
                let mut response = axum::response::Response::new(Body::from(body));
                for (name, value) in meta.headers {
                    if let (Ok(name), Ok(value)) =
                        (HeaderName::try_from(name), HeaderValue::try_from(value))
                    {
                        response.headers_mut().append(name, value);
                    }
                }
                return Ok(response);
            }
            let request_headers = parts.headers.clone();
            let response = inner
                .call(axum::extract::Request::from_parts(parts, body))
                .await?;
            let control = header_text(response.headers(), header::CACHE_CONTROL.as_str());
            let vary = vary_names(response.headers());
            let keep = response.status() == StatusCode::OK
                && !response.headers().contains_key(header::SET_COOKIE)
                && !control.contains("no-store")
                && !(layer.public && control.contains("private"))
                && vary.is_some()
                && response
                    .body()
                    .size_hint()
                    .exact()
                    .is_some_and(|n| n <= layer.max_body as u64);
            if !keep {
                return Ok(response);
            }
            if read.0.load(Ordering::Relaxed) {
                if !layer.warned.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "a route cached for everyone reads who sent the request (it takes \
                         CurrentUser); its answers are not kept. Cache it per caller instead"
                    );
                }
                return Ok(response);
            }
            let (response_parts, body) = response.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, layer.max_body).await else {
                return Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            };
            let headers: Option<Vec<(String, String)>> = response_parts
                .headers
                .iter()
                .map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
                .collect();
            if let Some(headers) = headers {
                let vary = vary
                    .unwrap_or_default()
                    .into_iter()
                    .map(|name| {
                        let value = header_text(&request_headers, &name);
                        (name, value)
                    })
                    .collect();
                if let Some(stored) = encode(&Meta { headers, vary }, &bytes) {
                    cache.set_bytes(&key, stored, layer.ttl).await;
                }
            }
            Ok(axum::response::Response::from_parts(
                response_parts,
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
            cache.lock().values.is_empty(),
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
        assert!(cache.lock().values.len() <= 4);
    }

    #[tokio::test]
    async fn memory_is_bounded_by_size_too() {
        let cache = MemoryCache::new(1_000).max_bytes(1_000);
        let hour = Duration::from_secs(3600);
        for n in 0..10_u64 {
            let ttl = hour + Duration::from_secs(n);
            cache
                .set(&format!("k{n}"), vec![0; 199], ttl)
                .await
                .unwrap();
        }
        {
            let entries = cache.lock();
            assert!(entries.bytes <= 1_000, "{}", entries.bytes);
            let kept: usize = entries
                .values
                .iter()
                .map(|(k, (_, v))| k.len() + v.len())
                .sum();
            assert_eq!(kept, entries.bytes, "the count of bytes stays right");
            assert!(entries.values.contains_key("k9"), "the latest is kept");
            assert!(
                !entries.values.contains_key("k0"),
                "closest to expiring went"
            );
        }

        // Too large to keep at all; and replacing a value counts its size once.
        cache.set("big", vec![0; 2_000], hour).await.unwrap();
        assert_eq!(cache.get("big").await.unwrap(), None);
        cache.set("k9", vec![1; 10], hour).await.unwrap();
        let entries = cache.lock();
        let kept: usize = entries
            .values
            .iter()
            .map(|(k, (_, v))| k.len() + v.len())
            .sum();
        assert_eq!(kept, entries.bytes);
    }

    #[test]
    fn kept_answers_read_back() {
        let meta = Meta {
            headers: vec![("content-type".into(), "application/json".into())],
            vary: vec![("x-tenant".into(), "a".into())],
        };
        let body = vec![0_u8, 159, 146, 150, 255];
        let (read, again) = decode(encode(&meta, &body).unwrap()).unwrap();
        assert_eq!(again, body);
        assert_eq!(read.headers, meta.headers);
        assert_eq!(read.vary, meta.vary);
        assert!(
            decode(b"{\"headers\":[]}".to_vec()).is_none(),
            "0.7.0's format is a miss"
        );
        assert!(decode(b"cdr1\0\0\0\xff{}".to_vec()).is_none());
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
