//! An id for each request: sent back in `X-Request-Id`, attached to every log line written
//! while the request is handled, and available to handlers to pass on to other services.

use std::convert::Infallible;
use std::fmt;

use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

/// The header the id is read from and sent back in.
pub(crate) static HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// The id of the request being handled. Take it in a handler to pass it on, for instance in
/// an `X-Request-Id` header to a service you call, so its logs can be matched with yours:
///
/// ```ignore
/// async fn proxy(id: RequestId) -> ApiResult<String> {
///     let reply = http.get(url).header("x-request-id", id.as_str()).send().await?;
///     ...
/// }
/// ```
///
/// A caller's own `X-Request-Id` is kept if it is short and plain (letters, digits and
/// `-_.:`, up to 128 characters), so an id can follow a request through several services;
/// otherwise a new one is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(String);

impl RequestId {
    /// The id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn new() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }

    /// The caller's id, if it is acceptable.
    fn given(value: &HeaderValue) -> Option<Self> {
        let text = value.to_str().ok()?;
        let plain = !text.is_empty()
            && text.len() <= 128
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c));
        plain.then(|| Self(text.to_owned()))
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The request's id; outside [`crate::App`]'s router (where nothing gave the request one), a
/// new id.
impl<S: Send + Sync> FromRequestParts<S> for RequestId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Self>()
            .cloned()
            .unwrap_or_else(Self::new))
    }
}

/// Gives the request its id, handles it inside a log span carrying the id, and sends the id
/// back.
pub(crate) async fn middleware(mut request: Request, next: Next) -> Response {
    let id = request
        .headers()
        .get(&HEADER)
        .and_then(RequestId::given)
        .unwrap_or_else(RequestId::new);
    request.extensions_mut().insert(id.clone());
    let span = tracing::info_span!("request", request_id = %id);
    let mut response = next.run(request).instrument(span).await;
    if let Ok(value) = HeaderValue::from_str(id.as_str()) {
        response.headers_mut().insert(HEADER.clone(), value);
    }
    response
}
