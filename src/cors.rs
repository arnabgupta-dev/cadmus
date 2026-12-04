//! Cross-origin rules: the app-wide one, and others for some paths.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION, RETRY_AFTER};
use axum::http::{HeaderName, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use tower::{Layer, ServiceExt};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::error::AdminError;
use crate::server::{PathRules, parse_origins};

const DEFAULT_MAX_AGE: Duration = Duration::from_secs(600);

/// Which browser pages may call some paths of the app: a rule for
/// [`crate::App::path_cors`], in place of the app-wide [`crate::App::cors_origins`].
///
/// ```
/// # use cadmus::{App, Cors};
/// # use axum::http::Method;
/// # fn configure(app: App) -> Result<App, cadmus::AdminError> {
/// Ok(app
///     .cors_origins(["https://app.example.com"])?
///     // Anyone's pages may read the public catalogue.
///     .path_cors("/api/catalogue", Cors::allow(["*"])?.methods([Method::GET]))
///     // A partner's pages may call its own endpoints, with a header of theirs.
///     .path_cors(
///         "/partner",
///         Cors::allow(["https://partner.example"])?
///             .allow_headers(["x-partner-id"])
///             .expose_headers(["x-quota-left"]),
///     )
///     // Called by servers only.
///     .path_cors("/hooks", Cors::deny()))
/// # }
/// ```
///
/// Cookies are never accepted across origins, whatever the rule: browser clients send the
/// bearer token or an API key.
#[derive(Debug, Clone)]
pub struct Cors {
    origins: Vec<String>,
    methods: Option<Vec<Method>>,
    allow_headers: Vec<String>,
    expose_headers: Vec<String>,
    max_age: Duration,
}

impl Cors {
    /// Lets pages served from these origins (e.g. `https://app.example.com`) call the paths;
    /// `*` allows every origin. Each entry may hold several, separated by commas.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if an entry is not an origin.
    pub fn allow<I, S>(origins: I) -> Result<Self, AdminError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut all = Vec::new();
        for origin in origins {
            all.extend(parse_origins(origin.as_ref())?);
        }
        Ok(Self::with_origins(all))
    }

    /// No page of another origin may call the paths.
    #[must_use]
    pub fn deny() -> Self {
        Self::with_origins(Vec::new())
    }

    pub(crate) fn with_origins(origins: Vec<String>) -> Self {
        Self {
            origins,
            methods: None,
            allow_headers: Vec::new(),
            expose_headers: Vec::new(),
            max_age: DEFAULT_MAX_AGE,
        }
    }

    /// The methods allowed (by default GET, POST, PUT, PATCH and DELETE).
    #[must_use]
    pub fn methods(mut self, methods: impl IntoIterator<Item = Method>) -> Self {
        self.methods = Some(methods.into_iter().collect());
        self
    }

    /// Request headers pages may send, besides `Authorization`, `Content-Type`, `X-Api-Key`
    /// and `Upload-Offset`.
    #[must_use]
    pub fn allow_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allow_headers
            .extend(headers.into_iter().map(Into::into));
        self
    }

    /// Response headers pages may read, besides `Location`, `Retry-After`, the rate limit
    /// headers, `Upload-Offset` and the request id.
    #[must_use]
    pub fn expose_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.expose_headers
            .extend(headers.into_iter().map(Into::into));
        self
    }

    /// How long browsers may remember the answer to a preflight request (default 10
    /// minutes).
    #[must_use]
    pub fn max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// The layer answering for this rule; `None` when it allows no origin.
    ///
    /// # Errors
    /// [`AdminError::Config`] if a header name is not one.
    pub(crate) fn layer(
        &self,
        rate_headers: &[HeaderName; 3],
    ) -> Result<Option<CorsLayer>, AdminError> {
        if self.origins.is_empty() {
            return Ok(None);
        }
        let header = |name: &String| {
            HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| AdminError::Config(format!("`{name}` is not a header name")))
        };
        let allowed = if self.origins.iter().any(|o| o == "*") {
            AllowOrigin::any()
        } else {
            AllowOrigin::list(
                self.origins
                    .iter()
                    .filter_map(|o| HeaderValue::from_str(o).ok()),
            )
        };
        let upload_offset = HeaderName::from_static("upload-offset");
        let mut allow = vec![
            AUTHORIZATION,
            CONTENT_TYPE,
            upload_offset.clone(),
            HeaderName::from_static("x-api-key"),
        ];
        for name in &self.allow_headers {
            allow.push(header(name)?);
        }
        let [limit, remaining, reset] = rate_headers.clone();
        let mut expose = vec![
            LOCATION,
            RETRY_AFTER,
            upload_offset,
            limit,
            remaining,
            reset,
            crate::request_id::HEADER.clone(),
        ];
        for name in &self.expose_headers {
            expose.push(header(name)?);
        }
        let methods = self.methods.clone().unwrap_or_else(|| {
            vec![
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
            ]
        });
        Ok(Some(
            CorsLayer::new()
                .allow_origin(allowed)
                .allow_methods(methods)
                .allow_headers(allow)
                .expose_headers(expose)
                .max_age(self.max_age),
        ))
    }
}

/// The layers for each path, with the app-wide one as the default.
pub(crate) type CorsRules = PathRules<Option<CorsLayer>>;

/// Builds the rules: `default` for paths no rule covers.
///
/// # Errors
/// [`AdminError::Config`] for a prefix that does not start with `/`, or a header name that
/// is not one.
pub(crate) fn rules(
    default: &Cors,
    paths: &[(String, Cors)],
    rate_headers: &[HeaderName; 3],
) -> Result<CorsRules, AdminError> {
    let mut rules = Vec::new();
    for (prefix, cors) in paths {
        if !prefix.starts_with('/') {
            return Err(AdminError::Config(format!(
                "CORS rule for `{prefix}`: paths start with `/`"
            )));
        }
        rules.push((prefix.clone(), cors.layer(rate_headers)?));
    }
    Ok(PathRules {
        default: default.layer(rate_headers)?,
        rules,
    })
}

/// Answers with the rule of the request's path: the preflight itself, or the request with
/// the cross-origin headers added.
pub(crate) async fn by_path(
    State(rules): State<Arc<CorsRules>>,
    request: Request,
    next: Next,
) -> Response {
    match rules.for_path(request.uri().path()) {
        Some(layer) => match layer.layer(next).oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        },
        None => next.run(request).await,
    }
}
