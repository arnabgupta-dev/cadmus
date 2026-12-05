//! Trying again: [`Retry`] runs an operation until it succeeds, waiting longer between
//! attempts, for calls to other services that fail now and then (a payment provider that
//! answers `503`, a connection that drops). [`RetryLayer`] does the same for a route of
//! yours, when the database fails it for a moment (a deadlock, a lost connection).
//!
//! ```ignore
//! use std::time::Duration;
//! use cadmus::retry::{Retry, Verdict};
//!
//! let retry = Retry::new()
//!     .attempts(5)
//!     .wait(Duration::from_millis(200), Duration::from_secs(5))
//!     .within(Duration::from_secs(20));
//!
//! // Every error tried again:
//! let rates = retry.run(|| fetch_rates(&client)).await?;
//!
//! // Or decide per error, honouring the service's Retry-After:
//! let charge = retry
//!     .run_if(
//!         || provider.charge(&order),
//!         |error: &ProviderError| match error {
//!             ProviderError::Http { status, retry_after } => {
//!                 Verdict::http(*status, retry_after.as_deref())
//!             }
//!             ProviderError::Timeout => Verdict::Retry,
//!             ProviderError::Declined => Verdict::Stop,
//!         },
//!     )
//!     .await?;
//! ```

use std::convert::Infallible;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};

/// What to do after a failed attempt, as the function given to [`Retry::run_if`] decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Try again, after the usual wait.
    Retry,
    /// Try again after this long (as a service's `Retry-After` asks), if the time limit
    /// allows; the wait is kept within [`Retry::wait`]'s longest.
    RetryAfter(Duration),
    /// Give up: this error will not go away by trying again.
    Stop,
}

impl Verdict {
    /// The usual answer for an HTTP status and its `Retry-After` header: try again on
    /// `408`, `425`, `429`, `500`, `502`, `503` and `504` (after `Retry-After`, in seconds or
    /// as a date, if given), give up on anything else.
    #[must_use]
    pub fn http(status: u16, retry_after: Option<&str>) -> Self {
        match status {
            408 | 425 | 429 | 500 | 502 | 503 | 504 => {
                match retry_after.and_then(parse_retry_after) {
                    Some(wait) => Self::RetryAfter(wait),
                    None => Self::Retry,
                }
            }
            _ => Self::Stop,
        }
    }
}

/// A `Retry-After` header: seconds, or an HTTP date. `None` for anything else or a date
/// that has passed.
#[must_use]
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = DateTime::parse_from_rfc2822(value).ok()?;
    (when.with_timezone(&Utc) - Utc::now()).to_std().ok()
}

/// A failed attempt, as the function given to [`Retry::on_retry`] sees it.
#[non_exhaustive]
pub struct RetryEvent<'a> {
    /// The attempt that failed: 1 for the first.
    pub attempt: u32,
    /// How long until the next.
    pub wait: Duration,
    /// What went wrong.
    pub error: &'a dyn Display,
}

type OnRetry = Arc<dyn Fn(&RetryEvent<'_>) + Send + Sync>;

/// How to try again; see the [module](self). Cheap to clone, and reusable: build one per
/// service and use it for every call.
#[derive(Clone)]
pub struct Retry {
    attempts: u32,
    within: Option<Duration>,
    first_wait: Duration,
    max_wait: Duration,
    factor: u32,
    jitter: bool,
    on_retry: Option<OnRetry>,
}

impl std::fmt::Debug for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Retry")
            .field("attempts", &self.attempts)
            .field("within", &self.within)
            .field("first_wait", &self.first_wait)
            .field("max_wait", &self.max_wait)
            .field("factor", &self.factor)
            .field("jitter", &self.jitter)
            .finish_non_exhaustive()
    }
}

impl Default for Retry {
    fn default() -> Self {
        Self::new()
    }
}

impl Retry {
    /// 3 attempts in all, waiting 200 ms before the second and twice as long before each
    /// next one (at most 10 seconds), each wait shortened at random by up to half, so that
    /// callers that failed together do not come back together. Failed attempts are logged
    /// as warnings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            attempts: 3,
            within: None,
            first_wait: Duration::from_millis(200),
            max_wait: Duration::from_secs(10),
            factor: 2,
            jitter: true,
            on_retry: None,
        }
    }

    /// How many attempts in all, the first included (at least 1).
    #[must_use]
    pub fn attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts.max(1);
        self
    }

    /// Gives up once this long has passed since the first attempt started: no attempt starts
    /// later, and no wait reaches past it. Together with [`Retry::attempts`], whichever
    /// comes first.
    #[must_use]
    pub fn within(mut self, limit: Duration) -> Self {
        self.within = Some(limit);
        self
    }

    /// Waits `first` before the second attempt, twice as long before each next one, never
    /// more than `max`.
    #[must_use]
    pub fn wait(mut self, first: Duration, max: Duration) -> Self {
        self.first_wait = first;
        self.max_wait = max.max(first);
        self.factor = 2;
        self
    }

    /// The same wait before every attempt.
    #[must_use]
    pub fn fixed(mut self, wait: Duration) -> Self {
        self.first_wait = wait;
        self.max_wait = wait;
        self.factor = 1;
        self
    }

    /// Waits exactly as long as [`Retry::wait`] says, without the random part.
    #[must_use]
    pub fn no_jitter(mut self) -> Self {
        self.jitter = false;
        self
    }

    /// Runs `hook` after each failed attempt that will be tried again, instead of the
    /// warning logged by default: to log it your way, or count it.
    #[must_use]
    pub fn on_retry(mut self, hook: impl Fn(&RetryEvent<'_>) + Send + Sync + 'static) -> Self {
        self.on_retry = Some(Arc::new(hook));
        self
    }

    /// The wait before attempt `next` (2 or more), before the random part.
    fn base_wait(&self, next: u32) -> Duration {
        let steps = next.saturating_sub(2).min(30);
        let factor = self.factor.saturating_pow(steps);
        self.first_wait
            .checked_mul(factor)
            .unwrap_or(self.max_wait)
            .min(self.max_wait)
    }

    fn wait_before(&self, next: u32, asked: Option<Duration>) -> Duration {
        match asked {
            Some(asked) => asked.min(self.max_wait),
            None if self.jitter => self
                .base_wait(next)
                .mul_f64(1.0 - rand::random::<f64>() / 2.0),
            None => self.base_wait(next),
        }
    }

    fn report(&self, event: &RetryEvent<'_>) {
        match &self.on_retry {
            Some(hook) => hook(event),
            None => tracing::warn!(
                attempt = event.attempt,
                wait_ms = event.wait.as_millis() as u64,
                error = %event.error,
                "attempt failed; trying again"
            ),
        }
    }

    /// Runs `operation` until it succeeds, trying again after every error, within the
    /// attempts and time allowed. Returns the last error if none succeeds.
    ///
    /// # Errors
    /// The last attempt's error.
    pub async fn run<T, E, F, Fut>(&self, operation: F) -> Result<T, E>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: Display,
    {
        self.run_if(operation, |_| Verdict::Retry).await
    }

    /// Like [`Retry::run`], with `when` deciding after each error whether to try again, and
    /// when.
    ///
    /// # Errors
    /// The last attempt's error, or the first one `when` says [`Verdict::Stop`] to.
    pub async fn run_if<T, E, F, Fut, W>(&self, mut operation: F, mut when: W) -> Result<T, E>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: Display,
        W: FnMut(&E) -> Verdict,
    {
        let started = tokio::time::Instant::now();
        let mut attempt = 1;
        loop {
            let error = match operation().await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let asked = match when(&error) {
                Verdict::Stop => return Err(error),
                Verdict::Retry => None,
                Verdict::RetryAfter(wait) => Some(wait),
            };
            if attempt >= self.attempts {
                return Err(error);
            }
            let wait = self.wait_before(attempt + 1, asked);
            if let Some(limit) = self.within
                && started.elapsed() + wait >= limit
            {
                return Err(error);
            }
            self.report(&RetryEvent {
                attempt,
                wait,
                error: &error,
            });
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }
}

/// Put on the response of an error worth trying again (see
/// [`crate::AdminError::is_transient`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Transient;

/// Runs a route again when it fails for a moment: when it answers with an error that
/// [`crate::AdminError::is_transient`] (a deadlock, a serialization failure, a busy or
/// locked database, a dropped connection), as `?` on a database call in a handler returning
/// [`crate::ApiResult`] does. Add it to a route as any layer, or with
/// [`crate::routing::ApiMethod::retry`].
///
/// Only methods that are safe to repeat are retried (`GET`, `HEAD`, `OPTIONS`, `PUT` and
/// `DELETE`) unless [`RetryLayer::any_method`] says otherwise, and only requests whose body
/// is at most 1 MiB, which is kept to send again.
///
/// ```ignore
/// use cadmus::retry::{Retry, RetryLayer};
///
/// let routes = Router::new().route(
///     "/transfers/{id}",
///     put(save_transfer).layer(RetryLayer::new(Retry::new().attempts(4))),
/// );
/// ```
#[derive(Clone, Debug)]
pub struct RetryLayer {
    retry: Retry,
    any_method: bool,
    max_body: usize,
}

impl RetryLayer {
    /// Retries as `retry` says (its attempts, waits and time limit; its hook too).
    #[must_use]
    pub fn new(retry: Retry) -> Self {
        Self {
            retry,
            any_method: false,
            max_body: 1024 * 1024,
        }
    }

    /// Also retries `POST` and `PATCH`: only for handlers that make all their changes in one
    /// transaction, so that a failed attempt left nothing behind.
    #[must_use]
    pub fn any_method(mut self) -> Self {
        self.any_method = true;
        self
    }

    /// The largest body kept to send again (default 1 MiB); larger requests are not retried.
    #[must_use]
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }
}

impl<S> tower::Layer<S> for RetryLayer {
    type Service = RetryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RetryService {
            inner,
            layer: self.clone(),
        }
    }
}

/// The service [`RetryLayer`] wraps a route in.
#[derive(Clone, Debug)]
pub struct RetryService<S> {
    inner: S,
    layer: RetryLayer,
}

impl<S> tower::Service<Request> for RetryService<S>
where
    S: tower::Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        // The service made ready serves the first attempt; clones of it the others.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let layer = self.layer.clone();
        Box::pin(async move {
            let method = request.method().clone();
            let repeatable = layer.any_method
                || matches!(
                    method,
                    Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE
                );
            let length = request
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok())
                .or_else(|| {
                    axum::body::HttpBody::size_hint(request.body())
                        .exact()
                        .and_then(|n| usize::try_from(n).ok())
                });
            // Without a length, only methods that carry no body are kept.
            let fits = length.map_or(
                matches!(
                    method,
                    Method::GET | Method::HEAD | Method::OPTIONS | Method::DELETE
                ),
                |length| length <= layer.max_body,
            );
            if !repeatable || !fits {
                return inner.call(request).await;
            }
            let (parts, body) = request.into_parts();
            // Read with a count of its own, to tell a body too large from one cut off on the
            // way (the client went away).
            let mut stream = body.into_data_stream();
            let mut buffer = bytes::BytesMut::new();
            let mut refusal = None;
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                match chunk {
                    Ok(chunk) if buffer.len() + chunk.len() <= layer.max_body => {
                        buffer.extend_from_slice(&chunk);
                    }
                    Ok(_) => {
                        refusal = Some((
                            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                            "too_large",
                            "the request body is larger than it can be",
                        ));
                        break;
                    }
                    Err(_) => {
                        refusal = Some((
                            axum::http::StatusCode::BAD_REQUEST,
                            "body_unreadable",
                            "the request body could not be read",
                        ));
                        break;
                    }
                }
            }
            if let Some((status, code, message)) = refusal {
                return Ok(crate::AdminError::custom(status, code, message).into_response());
            }
            let bytes = buffer.freeze();
            let started = tokio::time::Instant::now();
            let mut attempt = 1;
            loop {
                let request = Request::from_parts(parts.clone(), Body::from(bytes.clone()));
                let response = inner.call(request).await?;
                if response.extensions().get::<Transient>().is_none()
                    || attempt >= layer.retry.attempts
                {
                    return Ok(response);
                }
                let wait = layer.retry.wait_before(attempt + 1, None);
                if let Some(limit) = layer.retry.within
                    && started.elapsed() + wait >= limit
                {
                    return Ok(response);
                }
                let what = format!(
                    "{} {}: the database failed for a moment",
                    parts.method,
                    parts.uri.path()
                );
                layer.retry.report(&RetryEvent {
                    attempt,
                    wait,
                    error: &what,
                });
                tokio::time::sleep(wait).await;
                inner = inner.clone();
                std::future::poll_fn(|cx| inner.poll_ready(cx)).await?;
                attempt += 1;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn a_body_cut_off_is_a_bad_request_and_one_too_large_is_refused() {
        use tower::{Layer, ServiceExt};
        let echo = tower::service_fn(|request: Request| async move {
            let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .unwrap_or_default();
            Ok::<_, Infallible>(bytes.into_response())
        });
        let service = RetryLayer::new(Retry::new())
            .any_method()
            .max_body(8)
            .layer(echo);
        let post = |length: usize, body: Body| {
            Request::post("/")
                .header(axum::http::header::CONTENT_LENGTH, length)
                .body(body)
                .unwrap()
        };

        let whole = service
            .clone()
            .oneshot(post(5, Body::from("hello")))
            .await
            .unwrap();
        assert_eq!(whole.status(), axum::http::StatusCode::OK);

        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
            Ok("he".into()),
            Err(std::io::Error::other("the client went away")),
        ];
        let cut = Body::from_stream(futures_util::stream::iter(chunks));
        let reply = service.clone().oneshot(post(5, cut)).await.unwrap();
        assert_eq!(reply.status(), axum::http::StatusCode::BAD_REQUEST);

        // Longer than it said it was.
        let reply = service
            .oneshot(post(5, Body::from("far too long")))
            .await
            .unwrap();
        assert_eq!(reply.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn tries_until_it_works_within_the_attempts() {
        let tries = AtomicU32::new(0);
        let retry = Retry::new()
            .attempts(4)
            .fixed(Duration::from_millis(1))
            .no_jitter();
        let result: Result<u32, String> = retry
            .run(|| async {
                let n = tries.fetch_add(1, Ordering::SeqCst) + 1;
                if n < 3 {
                    Err(format!("try {n}"))
                } else {
                    Ok(n)
                }
            })
            .await;
        assert_eq!(result, Ok(3));

        tries.store(0, Ordering::SeqCst);
        let result: Result<u32, String> = retry
            .run(|| async {
                let n = tries.fetch_add(1, Ordering::SeqCst) + 1;
                Err(format!("try {n}"))
            })
            .await;
        assert_eq!(result, Err("try 4".into()));
    }

    #[tokio::test]
    async fn stops_when_told_and_honours_the_time_limit() {
        let tries = AtomicU32::new(0);
        let result: Result<(), u16> = Retry::new()
            .attempts(10)
            .fixed(Duration::from_millis(1))
            .run_if(
                || async {
                    tries.fetch_add(1, Ordering::SeqCst);
                    Err(404)
                },
                |status| Verdict::http(*status, None),
            )
            .await;
        assert_eq!((result, tries.load(Ordering::SeqCst)), (Err(404), 1));

        // Waits of 100, 200, 400 ms...: within 500 ms there is room for three attempts (the
        // third starts at 300 ms; a fourth would at 700), with 200 ms to spare for a slow machine.
        tries.store(0, Ordering::SeqCst);
        let result: Result<(), &str> = Retry::new()
            .attempts(10)
            .wait(Duration::from_millis(100), Duration::from_secs(60))
            .no_jitter()
            .within(Duration::from_millis(500))
            .run(|| async {
                tries.fetch_add(1, Ordering::SeqCst);
                Err("down")
            })
            .await;
        assert_eq!((result, tries.load(Ordering::SeqCst)), (Err("down"), 3));
    }

    #[test]
    fn waits_grow_and_are_capped() {
        let retry = Retry::new()
            .wait(Duration::from_millis(100), Duration::from_secs(1))
            .no_jitter();
        let waits: Vec<u128> = (2..=7)
            .map(|n| retry.wait_before(n, None).as_millis())
            .collect();
        assert_eq!(waits, [100, 200, 400, 800, 1000, 1000]);
        assert_eq!(
            retry.wait_before(2, Some(Duration::from_secs(30))),
            Duration::from_secs(1),
            "a Retry-After is kept within the longest wait"
        );
        let fixed = Retry::new().fixed(Duration::from_millis(50)).no_jitter();
        assert_eq!(fixed.wait_before(5, None), Duration::from_millis(50));
        let jittered = Retry::new().wait(Duration::from_secs(8), Duration::from_secs(8));
        for _ in 0..100 {
            let wait = jittered.wait_before(2, None);
            assert!(wait > Duration::from_secs(4) && wait <= Duration::from_secs(8));
        }
    }

    #[test]
    fn http_statuses_and_retry_after() {
        assert_eq!(Verdict::http(503, None), Verdict::Retry);
        assert_eq!(
            Verdict::http(429, Some("7")),
            Verdict::RetryAfter(Duration::from_secs(7))
        );
        assert_eq!(Verdict::http(400, Some("7")), Verdict::Stop);
        assert_eq!(Verdict::http(404, None), Verdict::Stop);
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            None,
            "past"
        );
        assert_eq!(parse_retry_after("soon"), None);
    }
}
