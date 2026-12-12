//! Central error handling: one error type, one classification, and the three ways it is
//! shown (JSON for the API, a page for the admin, plain text elsewhere).
//!
//! Handlers return [`AdminError`] (or [`ApiError`] for JSON). [`middleware`] then makes the
//! response fit the part of the site it came from, and also covers what no handler produced:
//! unknown URLs, wrong methods, extractors' plain-text refusals under the API path and panics.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{ALLOW, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::FutureExt;
use minijinja::context;
use sea_orm::SqlErr;
use serde_json::{Map, Value, json};

use crate::AdminState;
use crate::auth::Session;

/// Everything that can go wrong while configuring or serving the app.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AdminError {
    /// The model or record does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// A submitted value could not be converted to the column's type.
    #[error("invalid value for `{field}`: {message}")]
    BadInput {
        /// Column name.
        field: String,
        /// Human-readable reason.
        message: String,
    },
    /// The model uses something this version cannot handle (e.g. a composite primary key).
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Missing or invalid configuration (environment variable, builder call).
    #[error("configuration error: {0}")]
    Config(String),
    /// No valid credentials were presented.
    #[error("authentication required")]
    Unauthorized,
    /// The request was authenticated but refused (e.g. CSRF token mismatch).
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Database error.
    #[error(transparent)]
    Db(#[from] sea_orm::DbErr),
    /// A migration could not be made or applied.
    #[error("migration error: {0}")]
    Migration(String),
    /// The request conflicts with the current state (e.g. an upload chunk at the wrong offset).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The upload exceeds a configured size limit.
    #[error("too large: {0}")]
    TooLarge(String),
    /// Storage backend error.
    #[error(transparent)]
    Storage(#[from] object_store::Error),
    /// I/O error (binding the listener, reading a password).
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Template rendering error.
    #[error(transparent)]
    Template(#[from] minijinja::Error),
    /// Too many login attempts; try again after the given time.
    #[error("too many attempts; try again in {retry_after_secs} seconds")]
    RateLimited {
        /// Seconds until another attempt is allowed.
        retry_after_secs: u64,
    },
    /// An error defined by your application; create it with [`AdminError::custom`].
    #[error("{message}")]
    #[non_exhaustive]
    Custom {
        /// HTTP status to answer with.
        status: StatusCode,
        /// Machine-readable code, the `error.code` of a JSON response.
        code: String,
        /// Message shown to the caller.
        message: String,
        /// More fields for the JSON response, set with [`AdminError::with_details`].
        details: Box<Map<String, Value>>,
    },
}

impl AdminError {
    /// Whether the error is a failure of the moment that trying again may get past: the
    /// database broke a deadlock or a serialization conflict by stopping this transaction,
    /// was busy or locked, or the connection dropped or could not be had from the pool.
    /// [`crate::retry::RetryLayer`] tries a route again on these.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        let Self::Db(db) = self else {
            return false;
        };
        if matches!(
            db,
            sea_orm::DbErr::ConnectionAcquire(_) | sea_orm::DbErr::Conn(_)
        ) {
            return true;
        }
        is_transient_message(&db.to_string())
    }

    /// An application-specific error with its own status and code.
    ///
    /// ```
    /// use axum::http::StatusCode;
    /// use cadmus::AdminError;
    ///
    /// let error = AdminError::custom(StatusCode::CONFLICT, "out_of_stock", "no items left");
    /// assert_eq!(error.to_string(), "no items left");
    /// ```
    ///
    /// The message is sent to the caller as written, including for `5xx` statuses.
    #[must_use]
    pub fn custom(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Custom {
            status,
            code: code.into(),
            message: message.into(),
            details: Box::default(),
        }
    }

    /// Adds fields to the JSON response of an error made with [`AdminError::custom`]; other
    /// errors are returned unchanged.
    ///
    /// By default they are sent next to `error`; an [`ErrorFormat`] receives them as
    /// [`ErrorReply::details`] to place as it likes.
    ///
    /// ```
    /// use axum::http::StatusCode;
    /// use cadmus::AdminError;
    /// use serde_json::json;
    ///
    /// let error = AdminError::custom(StatusCode::PAYMENT_REQUIRED, "insufficient_credits", "not enough credits")
    ///     .with_details(json!({"needed": 12, "available": 3}));
    /// ```
    #[must_use]
    pub fn with_details(mut self, extra: Value) -> Self {
        if let (Self::Custom { details, .. }, Value::Object(extra)) = (&mut self, extra) {
            details.extend(extra);
        }
        self
    }

    /// What the caller is told: status, code and a message without internal details.
    ///
    /// Internal errors (SQL, storage, template paths) are logged here and replaced by a
    /// generic message.
    fn describe(&self) -> (StatusCode, ErrorInfo) {
        let (status, code, message) = match self {
            Self::NotFound(_) => (StatusCode::NOT_FOUND, "not_found", self.to_string()),
            Self::BadInput { message, .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_field",
                message.clone(),
            ),
            Self::Unsupported(message) => (StatusCode::BAD_REQUEST, "bad_request", message.clone()),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized", self.to_string()),
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, "forbidden", message.clone()),
            Self::Conflict(message) => (StatusCode::CONFLICT, "conflict", message.clone()),
            Self::TooLarge(message) => {
                (StatusCode::PAYLOAD_TOO_LARGE, "too_large", message.clone())
            }
            Self::RateLimited { retry_after_secs } => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    ErrorInfo {
                        retry_after: Some(*retry_after_secs),
                        ..ErrorInfo::new("rate_limited", &self.to_string())
                    },
                );
            }
            Self::Custom {
                status,
                code,
                message,
                details,
            } => {
                return (
                    *status,
                    ErrorInfo {
                        details: (**details).clone(),
                        ..ErrorInfo::new(code, message)
                    },
                );
            }
            // Constraint violations are the caller's to fix; say so without echoing SQL.
            Self::Db(db)
                if matches!(
                    db.sql_err(),
                    Some(
                        SqlErr::UniqueConstraintViolation(_)
                            | SqlErr::ForeignKeyConstraintViolation(_)
                    )
                ) =>
            {
                (
                    StatusCode::CONFLICT,
                    "conflict",
                    "the change conflicts with existing data (unique or foreign key constraint)"
                        .to_owned(),
                )
            }
            // A check constraint, recognised by the wording each database uses.
            Self::Db(db) if is_check_violation(&db.to_string()) => (
                StatusCode::CONFLICT,
                "conflict",
                "the change breaks a rule of this table (a check constraint)".to_owned(),
            ),
            Self::Config(_)
            | Self::Db(_)
            | Self::Migration(_)
            | Self::Io(_)
            | Self::Storage(_)
            | Self::Template(_) => {
                tracing::error!(error = %self, "request failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, ErrorInfo::internal());
            }
        };
        let field = match self {
            Self::BadInput { field, .. } => Some(field.clone()),
            _ => None,
        };
        (
            status,
            ErrorInfo {
                field,
                ..ErrorInfo::new(code, &message)
            },
        )
    }
}

/// Plain text by default; [`crate::Admin::handle_errors`] upgrades it to JSON under the API path and to a page
/// under the admin path.
impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let transient = self.is_transient();
        let (status, info) = self.describe();
        let mut response = info.text(status);
        if transient {
            response.extensions_mut().insert(crate::retry::Transient);
        }
        response
    }
}

/// An [`AdminError`] answered as JSON: `{"error": {"code", "message", "field"}}`, or in the
/// shape an [`ErrorFormat`] gives it.
///
/// Use it as the error type of your own JSON handlers. Anything that converts into
/// [`AdminError`] (database, storage and I/O errors) converts into this with `?`:
///
/// ```ignore
/// async fn stock(State(db): State<DatabaseConnection>) -> ApiResult<Json<Stock>> {
///     let item = item::Entity::find_by_id(1).one(&db).await?
///         .ok_or_else(|| AdminError::NotFound("item".into()))?;
///     if item.left == 0 {
///         return Err(AdminError::custom(StatusCode::CONFLICT, "out_of_stock", "sold out").into());
///     }
///     Ok(Json(Stock { left: item.left }))
/// }
/// ```
#[derive(Debug)]
pub struct ApiError(AdminError);

impl ApiError {
    /// The underlying error.
    #[must_use]
    pub fn into_inner(self) -> AdminError {
        self.0
    }
}

impl<E: Into<AdminError>> From<E> for ApiError {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl ApiError {
    /// The error as JSON in the site's `format`, for an answer made outside the error
    /// middleware, which would otherwise put it into that format.
    pub(crate) fn into_formatted(self, format: Option<&ErrorFormat>) -> Response {
        let transient = self.0.is_transient();
        let (status, info) = self.0.describe();
        let mut response = info.json(status, format);
        if transient {
            response.extensions_mut().insert(crate::retry::Transient);
        }
        response
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        // In the default shape; the error middleware re-renders it if the site has its own.
        self.into_formatted(None)
    }
}

/// Result of a JSON handler.
pub type ApiResult<T> = Result<T, ApiError>;

/// An error about to be sent as JSON, as an [`ErrorFormat`] sees it.
#[derive(Debug)]
#[non_exhaustive]
pub struct ErrorReply<'a> {
    /// The HTTP status, already chosen.
    pub status: StatusCode,
    /// Stable, machine-readable code, such as `not_found` or `invalid_field`.
    pub code: &'a str,
    /// Message for people, without internal details.
    pub message: &'a str,
    /// The field at fault, for `invalid_field`.
    pub field: Option<&'a str>,
    /// Seconds until a retry is allowed, for `rate_limited` (also sent as `Retry-After`).
    pub retry_after: Option<u64>,
    /// Fields added with [`AdminError::with_details`], and `challenge` for `totp_required`.
    pub details: &'a Map<String, Value>,
}

/// Turns an error into the JSON body to send; set it with [`crate::App::error_format`].
///
/// It is used for every JSON error: under the API path, from handlers returning
/// [`ApiError`], for unknown URLs and wrong methods, and for requests under the API path
/// that extractors such as `Json` refuse. Status and headers stay as they are.
pub type ErrorFormat = Arc<dyn Fn(&ErrorReply<'_>) -> Value + Send + Sync>;

/// A JSON error response that is not an [`AdminError`], such as a two-factor challenge.
pub(crate) fn json_error(
    status: StatusCode,
    code: &str,
    message: &str,
    details: Map<String, Value>,
) -> Response {
    ErrorInfo {
        details,
        ..ErrorInfo::new(code, message)
    }
    .json(status, None)
}

/// What an error response says, kept on the response so [`middleware`] can render it again
/// in another format.
#[derive(Clone)]
struct ErrorInfo {
    code: String,
    message: String,
    field: Option<String>,
    /// Seconds for the `Retry-After` header.
    retry_after: Option<u64>,
    /// More fields for the JSON body.
    details: Map<String, Value>,
    /// Whether the response body is already JSON.
    json: bool,
    /// Whether that JSON is in the shape the site's [`ErrorFormat`] gives.
    formatted: bool,
}

impl ErrorInfo {
    fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            field: None,
            retry_after: None,
            details: Map::new(),
            json: false,
            formatted: false,
        }
    }

    /// Adds the headers that go with this error whatever its format.
    fn finish(self, mut response: Response) -> Response {
        if let Some(secs) = self.retry_after {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(secs));
        }
        response.extensions_mut().insert(self);
        response
    }

    fn internal() -> Self {
        Self::new("internal", "internal error")
    }

    /// Describes a bodiless `404`/`405`, which is what axum answers when no route matched.
    fn unrouted(response: &Response) -> Option<Self> {
        if response.headers().contains_key(CONTENT_TYPE) {
            return None;
        }
        match response.status() {
            StatusCode::NOT_FOUND => Some(Self::new("not_found", "not found")),
            StatusCode::METHOD_NOT_ALLOWED => {
                Some(Self::new("method_not_allowed", "method not allowed"))
            }
            _ => None,
        }
    }

    /// The code for a plain-text `400`, `413`, `415` or `422`, which is how axum's extractors
    /// refuse a body, path or query they cannot read (`Json`, `Path`, `Query`...), so that
    /// those can be JSON under the API path too.
    fn rejection_code(response: &Response) -> Option<&'static str> {
        let plain = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain"));
        if !plain {
            return None;
        }
        match response.status() {
            StatusCode::BAD_REQUEST => Some("bad_request"),
            StatusCode::PAYLOAD_TOO_LARGE => Some("too_large"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Some("unsupported_media_type"),
            StatusCode::UNPROCESSABLE_ENTITY => Some("invalid_body"),
            _ => None,
        }
    }

    /// Describes such a refusal, with its text as the message, and the response without it.
    async fn rejection(response: Response, code: &str) -> (Self, Response) {
        let (mut parts, body) = response.into_parts();
        let message = match axum::body::to_bytes(body, 4096).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
            Err(_) => String::new(),
        };
        let message = if message.is_empty() {
            parts
                .status
                .canonical_reason()
                .unwrap_or("bad request")
                .to_lowercase()
        } else {
            message
        };
        parts.headers.remove(CONTENT_TYPE);
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        (
            Self::new(code, &message),
            Response::from_parts(parts, axum::body::Body::empty()),
        )
    }

    fn text(self, status: StatusCode) -> Response {
        let response = (status, self.message.clone()).into_response();
        self.finish(response)
    }

    /// The error as JSON: in the site's format if there is one, otherwise
    /// `{"error": {"code", "message", "field"}}` with any details next to `error`.
    fn json(mut self, status: StatusCode, format: Option<&ErrorFormat>) -> Response {
        self.json = true;
        self.formatted = format.is_some();
        let body = match format {
            Some(format) => format(&ErrorReply {
                status,
                code: &self.code,
                message: &self.message,
                field: self.field.as_deref(),
                retry_after: self.retry_after,
                details: &self.details,
            }),
            None => {
                let mut body = self.details.clone();
                body.insert(
                    "error".to_owned(),
                    json!({ "code": self.code, "message": self.message, "field": self.field }),
                );
                Value::Object(body)
            }
        };
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        self.finish(response)
    }

    /// The error as an admin page; plain text if the page itself cannot be rendered.
    fn page(self, status: StatusCode, state: &AdminState, session: Option<&Session>) -> Response {
        let page = context! {
            status => status.as_u16(),
            title => status.canonical_reason().unwrap_or("Error"),
            message => &self.message,
        };
        match crate::handlers::render(state, "error.html", session, page) {
            Ok(html) => {
                let mut response = (status, html).into_response();
                if let Some(secs) = self.retry_after {
                    response
                        .headers_mut()
                        .insert(RETRY_AFTER, HeaderValue::from(secs));
                }
                response
            }
            Err(error) => {
                tracing::error!(%error, "could not render the error page");
                self.text(status)
            }
        }
    }
}

#[derive(PartialEq)]
enum Area {
    Api,
    Admin,
    Other,
}

/// Whether a database error says a check constraint failed: SQLite, PostgreSQL and MySQL
/// each word it their own way.
fn is_check_violation(message: &str) -> bool {
    message.contains("CHECK constraint failed")
        || message.contains("violates check constraint")
        || (message.contains("Check constraint") && message.contains("is violated"))
}

/// Whether a database error's text names a failure of the moment, as each database words
/// it: PostgreSQL's serialization failure (40001) and deadlock (40P01), MySQL's deadlock
/// and lock wait timeout, SQLite's busy and locked database, and dropped
/// connections.
fn is_transient_message(message: &str) -> bool {
    const MARKS: [&str; 11] = [
        "40001",
        "40P01",
        "could not serialize access",
        "deadlock detected",
        "Deadlock found",
        "Lock wait timeout exceeded",
        "database is locked",
        "database table is locked",
        "SQLITE_BUSY",
        "connection reset",
        "broken pipe",
    ];
    let lower = message.to_ascii_lowercase();
    MARKS.iter().any(|mark| message.contains(mark))
        || lower.contains("pool timed out")
        || lower.contains("connection closed")
}

fn under(path: &str, base: &str) -> bool {
    path.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// Wraps the whole app: turns panics into `500`s, makes every error response match its area,
/// and adds the protective headers to responses from the admin and the API. Under the API path errors are always JSON, under the admin path they are pages, and
/// anywhere else they are left as the handler made them.
pub(crate) async fn middleware(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let ours = under(path, &state.api_base) || under(path, &state.base);
    let mut response = crate::server::with_csp(respond(&state, request, next)).await;
    if ours {
        crate::server::protect(&mut response);
    }
    response
}

async fn respond(state: &Arc<AdminState>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let area = if under(&path, &state.api_base) {
        Area::Api
    } else if under(&path, &state.base) {
        Area::Admin
    } else {
        Area::Other
    };
    // Kept so that an error page can show who is logged in.
    let headers = (area == Area::Admin).then(|| request.headers().clone());

    let mut response = match AssertUnwindSafe(next.run(request)).catch_unwind().await {
        Ok(response) => response,
        Err(panic) => {
            let path = crate::server::loggable(&path);
            tracing::error!(%path, panic = panic_message(&*panic), "handler panicked");
            ErrorInfo::internal().text(StatusCode::INTERNAL_SERVER_ERROR)
        }
    };

    let status = response.status();
    let known = response.extensions_mut().remove::<ErrorInfo>();
    let info = match known.or_else(|| ErrorInfo::unrouted(&response)) {
        Some(info) => info,
        // An extractor's refusal, in plain text: under the API path, it is JSON too.
        None => match (area == Area::Api)
            .then(|| ErrorInfo::rejection_code(&response))
            .flatten()
        {
            Some(code) => {
                let (info, emptied) = ErrorInfo::rejection(response, code).await;
                response = emptied;
                info
            }
            None => return response,
        },
    };
    let allow = response.headers().get(ALLOW).cloned();
    let format = state.error_format.as_ref();
    let mut rendered = match (area, headers) {
        // Under the API path every error is JSON; elsewhere JSON errors (from `ApiError`)
        // stay JSON. Either way it takes the site's format, if it has one.
        (Area::Api, _) if !info.json || info.formatted != format.is_some() => {
            info.json(status, format)
        }
        (Area::Admin, Some(headers)) => {
            // If the account cannot be read, the page is simply shown as to a visitor.
            let session = Session::from_cookie(&headers, state).await.ok().flatten();
            info.page(status, state, session.as_ref())
        }
        _ if info.json && format.is_some() && !info.formatted => info.json(status, format),
        _ => return response,
    };
    if let Some(allow) = allow {
        rendered.headers_mut().insert(ALLOW, allow);
    }
    rendered
}
