//! API documentation: an OpenAPI description generated from the registered models, and the
//! interactive pages that show it (Swagger UI and ReDoc), optionally behind a password.
//!
//! Under the API path: `openapi.json`, `docs` and `redoc`.

use std::fmt::Write as _;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use minijinja::context;
use serde_json::{Map, Value, json};

use crate::AdminState;
use crate::access::Action;
use crate::auth::constant_time_eq;
use crate::error::AdminError;
use crate::resource::{Field, FieldKind, Resource};
use crate::settings::UiSettings;
use crate::uploads::FILES;

pub(crate) const SWAGGER_JS: &str =
    "https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.17.14/swagger-ui-bundle.js";
pub(crate) const SWAGGER_CSS: &str =
    "https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.17.14/swagger-ui.css";
pub(crate) const REDOC_JS: &str =
    "https://cdn.jsdelivr.net/npm/redoc@2.1.5/bundles/redoc.standalone.js";
pub(crate) const SCALAR_JS: &str =
    "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.87.0/dist/browser/standalone.js";

/// The digests of the pinned files above: browsers refuse a file the CDN serves if it is
/// anything else, so a compromised CDN cannot run its own script on the site. Files hosted
/// elsewhere ([`DocsConfig::assets`]) are loaded without one.
const INTEGRITY: [(&str, &str); 4] = [
    (
        SCALAR_JS,
        "sha384-+sgZYb2eSTs2GLw3iFI0qYbCoogQntMNTpDj7r+JdL53zyrzVGjlh2zhF9SPmc7M",
    ),
    (
        SWAGGER_JS,
        "sha384-wmyclcVGX/WhUkdkATwhaK1X1JtiNrr2EoYJ+diV3vj4v6OC5yCeSu+yW13SYJep",
    ),
    (
        SWAGGER_CSS,
        "sha384-wxLW6kwyHktdDGr6Pv1zgm/VGJh99lfUbzSn6HNHBENZlCN7W602k9VkGdxuFvPn",
    ),
    (
        REDOC_JS,
        "sha384-0GrsyTQc9Oqd8h+b2dbc4XdR2T/DYpy0tLNNstyx+LBMUyiBbcWPbEs9aRmUcaxD",
    ),
];

/// The digest of `url`, if it is one of the pinned files.
fn integrity(url: &str) -> Option<&'static str> {
    INTEGRITY
        .iter()
        .find(|(pinned, _)| *pinned == url)
        .map(|(_, digest)| *digest)
}

type Extend = Arc<dyn Fn(&mut Value) + Send + Sync>;
type Rebuild = Arc<
    dyn Fn(Value) -> futures_util::future::BoxFuture<'static, Result<Value, AdminError>>
        + Send
        + Sync,
>;

/// Which viewer the documentation page (`docs`) shows. ReDoc is also at `redoc` whatever
/// this says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DocsViewer {
    /// Swagger UI (the default).
    #[default]
    Swagger,
    /// ReDoc.
    Redoc,
    /// Scalar's API reference. None of Scalar's hosted services are used: requests tried
    /// from the page go straight to the API, with no proxy, toolbar or AI chat.
    Scalar,
}

/// Settings for the API documentation. Build in code, or load with [`DocsConfig::from_env`].
#[derive(Clone)]
pub struct DocsConfig {
    enabled: bool,
    title: Option<String>,
    version: String,
    description: Option<String>,
    credentials: Option<(String, String)>,
    swagger_js: String,
    swagger_css: String,
    redoc_js: String,
    scalar_js: String,
    viewer: DocsViewer,
    extend: Option<Extend>,
    paths: Vec<String>,
    rebuild: Option<Rebuild>,
    rebuild_every: Option<std::time::Duration>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

/// Tells the documentation it was made from to rebuild its document at the next request:
/// from [`DocsConfig::refresher`], for when the data [`DocsConfig::rebuild`] reads has
/// changed. It acts on this server; others rebuild when [`DocsConfig::rebuild_every`]
/// says, or when told on their own.
#[derive(Clone, Debug)]
pub struct DocsRefresh(Arc<std::sync::atomic::AtomicU64>);

impl DocsRefresh {
    /// The next request for the document rebuilds it.
    pub fn refresh(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

// Hand-written so the password can never reach a log line.
impl std::fmt::Debug for DocsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocsConfig")
            .field("enabled", &self.enabled)
            .field("title", &self.title)
            .field("version", &self.version)
            .field("protected", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for DocsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            title: None,
            version: "0.1.0".to_owned(),
            description: None,
            credentials: None,
            swagger_js: SWAGGER_JS.to_owned(),
            swagger_css: SWAGGER_CSS.to_owned(),
            redoc_js: REDOC_JS.to_owned(),
            scalar_js: SCALAR_JS.to_owned(),
            viewer: DocsViewer::Swagger,
            extend: None,
            paths: Vec::new(),
            rebuild: None,
            rebuild_every: None,
            generation: Arc::default(),
        }
    }
}

impl DocsConfig {
    /// Documentation on, open to everyone, titled after the site.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the settings from the environment.
    ///
    /// | Variable | Meaning |
    /// |---|---|
    /// | `DOCS_ENABLED` | `false` removes the documentation pages and `openapi.json` (default `true`) |
    /// | `DOCS_USERNAME`, `DOCS_PASSWORD` | Set both to ask for them before showing the documentation (default: open) |
    /// | `DOCS_TITLE` | Title of the API (default: the site title followed by "API") |
    /// | `DOCS_VERSION` | Version of the API shown in the documentation (default `0.1.0`) |
    /// | `DOCS_DESCRIPTION` | Introduction shown at the top; Markdown |
    /// | `DOCS_SWAGGER_JS_URL`, `DOCS_SWAGGER_CSS_URL`, `DOCS_REDOC_JS_URL` | Where the pages load their viewer from, to host it yourself (default: a pinned version on jsDelivr) |
    /// | `DOCS_VIEWER` | What `docs` shows: `swagger` (default), `redoc` or `scalar` |
    /// | `DOCS_SCALAR_JS_URL` | Where the page loads Scalar from, to host it yourself (default: a pinned version on jsDelivr) |
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a value is invalid, or only one of the username and
    /// password is set.
    pub fn from_env() -> Result<Self, AdminError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Same as [`DocsConfig::from_env`] but reads from `lookup`.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a value is invalid.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, AdminError> {
        let set = |key: &str| lookup(key).filter(|value| !value.is_empty());
        let mut config = Self::new();
        if let Some(value) = set("DOCS_ENABLED") {
            config.enabled = match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => {
                    return Err(AdminError::Config(
                        "DOCS_ENABLED must be true or false".into(),
                    ));
                }
            };
        }
        match (set("DOCS_USERNAME"), set("DOCS_PASSWORD")) {
            (Some(username), Some(password)) => config = config.protect(username, password),
            (None, None) => {}
            _ => {
                return Err(AdminError::Config(
                    "set both DOCS_USERNAME and DOCS_PASSWORD, or neither".into(),
                ));
            }
        }
        config.title = set("DOCS_TITLE");
        config.description = set("DOCS_DESCRIPTION");
        if let Some(version) = set("DOCS_VERSION") {
            config.version = version;
        }
        if let Some(url) = set("DOCS_SWAGGER_JS_URL") {
            config.swagger_js = url;
        }
        if let Some(url) = set("DOCS_SWAGGER_CSS_URL") {
            config.swagger_css = url;
        }
        if let Some(url) = set("DOCS_REDOC_JS_URL") {
            config.redoc_js = url;
        }
        if let Some(url) = set("DOCS_SCALAR_JS_URL") {
            config.scalar_js = url;
        }
        if let Some(viewer) = set("DOCS_VIEWER") {
            config.viewer = match viewer.to_ascii_lowercase().as_str() {
                "swagger" => DocsViewer::Swagger,
                "redoc" => DocsViewer::Redoc,
                "scalar" => DocsViewer::Scalar,
                _ => {
                    return Err(AdminError::Config(
                        "DOCS_VIEWER must be swagger, redoc or scalar".into(),
                    ));
                }
            };
        }
        Ok(config)
    }

    /// Turns the documentation pages and `openapi.json` on or off.
    #[must_use]
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Asks for this username and password (HTTP Basic authentication, the browser's own
    /// prompt) before showing the documentation or `openapi.json`.
    ///
    /// These are separate from the accounts: they only open the documentation, and calling
    /// the API from it still needs an account.
    #[must_use]
    pub fn protect(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.credentials = Some((username.into(), password.into()));
        self
    }

    /// Title of the API.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Version of the API, e.g. `env!("CARGO_PKG_VERSION")`.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Introduction shown at the top of the documentation; Markdown.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Where the pages load Swagger UI and ReDoc from, to host them yourself instead of
    /// using the public CDN.
    #[must_use]
    pub fn assets(
        mut self,
        swagger_js: impl Into<String>,
        swagger_css: impl Into<String>,
        redoc_js: impl Into<String>,
    ) -> Self {
        self.swagger_js = swagger_js.into();
        self.swagger_css = swagger_css.into();
        self.redoc_js = redoc_js.into();
        self
    }

    /// Edits the generated OpenAPI document before it is served, e.g. to describe routes of
    /// your own:
    ///
    /// ```
    /// use cadmus::DocsConfig;
    /// use serde_json::json;
    ///
    /// let docs = DocsConfig::new().extend(|document| {
    ///     document["paths"]["/health"] = json!({
    ///         "get": { "summary": "Health check", "security": [], "responses": { "200": { "description": "ok" } } }
    ///     });
    /// });
    /// ```
    #[must_use]
    pub fn extend(mut self, edit: impl Fn(&mut Value) + Send + Sync + 'static) -> Self {
        self.extend = Some(Arc::new(edit));
        self
    }

    /// What the documentation page (`docs`) shows: Swagger UI (the default), ReDoc or
    /// Scalar.
    #[must_use]
    pub fn viewer(mut self, viewer: DocsViewer) -> Self {
        self.viewer = viewer;
        self
    }

    /// Where the page loads Scalar from (the `@scalar/api-reference` package's
    /// `dist/browser/standalone.js`), to host it yourself instead of using the public CDN.
    #[must_use]
    pub fn scalar_js(mut self, url: impl Into<String>) -> Self {
        self.scalar_js = url.into();
        self
    }

    /// Only the operations whose path starts with one of these (whole segments: `/api/v1`
    /// covers `/api/v1/x`, not `/api/v10`) are in the document, for a document of part of
    /// the API. By default, every operation.
    #[must_use]
    pub fn paths<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.paths = prefixes
            .into_iter()
            .map(|prefix| prefix.into().trim_end_matches('/').to_owned())
            .collect();
        self
    }

    /// Rebuilds the document from what `rebuild` makes of it, for a document that depends
    /// on data, such as a catalogue kept in the database. `rebuild` is given the document as
    /// generated (with [`DocsConfig::extend`]'s edits) and returns it edited.
    ///
    /// It runs at the first request for the document, and the result is kept: until
    /// [`DocsConfig::rebuild_every`] has passed, if set, or until a [`DocsRefresh`] from
    /// [`DocsConfig::refresher`] says the data changed. If it fails, the error is logged and
    /// the last document is served.
    ///
    /// ```ignore
    /// let docs = DocsConfig::new()
    ///     .rebuild(move |mut document| {
    ///         let db = db.clone();
    ///         async move {
    ///             for product in catalogue::all(&db).await? {
    ///                 document["paths"][format!("/api/v1/{}", product.slug)] = product.operations();
    ///             }
    ///             Ok(document)
    ///         }
    ///     })
    ///     .rebuild_every(Duration::from_secs(300));
    /// ```
    #[must_use]
    pub fn rebuild<F, Fut>(mut self, rebuild: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Value, AdminError>> + Send + 'static,
    {
        self.rebuild = Some(Arc::new(move |document| Box::pin(rebuild(document))));
        self
    }

    /// How long a document made by [`DocsConfig::rebuild`] is kept before the next request
    /// rebuilds it (default: until a [`DocsRefresh`] says so).
    #[must_use]
    pub fn rebuild_every(mut self, every: std::time::Duration) -> Self {
        self.rebuild_every = Some(every);
        self
    }

    /// A handle that makes the next request rebuild the document (see
    /// [`DocsConfig::rebuild`]), such as after a save that changes what it describes.
    #[must_use]
    pub fn refresher(&self) -> DocsRefresh {
        DocsRefresh(Arc::clone(&self.generation))
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The same settings, documenting every operation, as the list of routes needs.
    pub(crate) fn unfiltered(mut self) -> Self {
        self.paths.clear();
        self
    }
}

/// Whether `path` is `prefix` or below it.
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The documentation as served: its settings, where its pages are, and the document,
/// generated at start-up (and rebuilt on request, with [`DocsConfig::rebuild`]).
pub(crate) struct Docs {
    config: DocsConfig,
    title: String,
    /// Where its pages are served: the API path, or the one given to `App::docs_at`.
    pub(crate) mount: String,
    /// As generated, with `extend`'s edits: what `rebuild` is given.
    base: Value,
    /// As served when not rebuilt.
    document: Value,
    json: Arc<str>,
    rate_limited: bool,
    rebuilt: tokio::sync::Mutex<Option<Rebuilt>>,
}

/// A document `rebuild` made, and when.
struct Rebuilt {
    json: Arc<str>,
    at: std::time::Instant,
    generation: u64,
}

/// Which optional parts of the API the app has, for its documentation.
#[derive(Clone, Copy, Default)]
pub(crate) struct ApiParts {
    /// The file and upload endpoints.
    pub(crate) uploads: bool,
    /// The built-in accounts' own endpoints.
    pub(crate) accounts: bool,
    /// The models' history endpoints.
    pub(crate) audit: bool,
    /// Signing in as other accounts (with `accounts` only, as the endpoints need them).
    pub(crate) impersonation: bool,
}

impl Docs {
    pub(crate) fn new(
        config: DocsConfig,
        api_base: &str,
        settings: &UiSettings,
        resources: &[Arc<dyn Resource>],
        auth: &crate::auth::AuthConfig,
        parts: ApiParts,
        documented: &crate::routing::Documented,
    ) -> Result<Self, crate::error::AdminError> {
        let title = config
            .title
            .clone()
            .unwrap_or_else(|| format!("{} API", settings.site_title));
        let mut base = document(&config, &title, api_base, resources, auth, parts);
        crate::routing::add_to(&mut base, documented)?;
        if let Some(edit) = &config.extend {
            edit(&mut base);
        }
        let mut docs = Self {
            config,
            title,
            mount: api_base.to_owned(),
            document: Value::Null,
            json: Arc::from(""),
            base,
            rate_limited: false,
            rebuilt: tokio::sync::Mutex::new(None),
        };
        docs.serve_base();
        Ok(docs)
    }

    /// Serves its pages under `mount` rather than the API path.
    pub(crate) fn at(mut self, mount: &str) -> Self {
        mount.trim_end_matches('/').clone_into(&mut self.mount);
        self
    }

    pub(crate) fn document(&self) -> &Value {
        &self.document
    }

    fn serve_base(&mut self) {
        let mut document = self.base.clone();
        self.finish(&mut document);
        self.json = serde_json::to_string_pretty(&document)
            .unwrap_or_default()
            .into();
        self.document = document;
    }

    /// What every document served goes through: only the paths asked for, and the notes
    /// on request limits.
    fn finish(&self, document: &mut Value) {
        if !self.config.paths.is_empty()
            && let Some(paths) = document["paths"].as_object_mut()
        {
            paths.retain(|path, _| self.config.paths.iter().any(|p| under(path, p)));
        }
        if self.rate_limited {
            note_rate_limits(document);
        }
    }

    /// The document as JSON, rebuilt first if `rebuild` is set and it is due.
    async fn json(&self) -> Arc<str> {
        let Some(rebuild) = &self.config.rebuild else {
            return Arc::clone(&self.json);
        };
        let generation = self
            .config
            .generation
            .load(std::sync::atomic::Ordering::Relaxed);
        // Held while rebuilding, so that requests arriving meanwhile wait for this one.
        let mut kept = self.rebuilt.lock().await;
        if let Some(rebuilt) = &*kept
            && rebuilt.generation == generation
            && self
                .config
                .rebuild_every
                .is_none_or(|every| rebuilt.at.elapsed() < every)
        {
            return Arc::clone(&rebuilt.json);
        }
        let json = match rebuild(self.base.clone()).await {
            Ok(mut document) => {
                self.finish(&mut document);
                serde_json::to_string_pretty(&document)
                    .unwrap_or_default()
                    .into()
            }
            Err(error) => {
                tracing::warn!(%error, "the API documentation could not be rebuilt; serving the last one");
                kept.as_ref()
                    .map_or_else(|| Arc::clone(&self.json), |r| Arc::clone(&r.json))
            }
        };
        *kept = Some(Rebuilt {
            json: Arc::clone(&json),
            at: std::time::Instant::now(),
            generation,
        });
        json
    }

    /// Notes request limits: every operation may answer `429`, and responses describe the
    /// caller's allowance in headers.
    pub(crate) fn rate_limited(mut self) -> Self {
        self.rate_limited = true;
        self.serve_base();
        self
    }
}

/// Every operation of `document` may answer `429`, and responses describe the caller's
/// allowance in headers.
fn note_rate_limits(document: &mut Value) {
    {
        let integer = json!({ "schema": { "type": "integer" } });
        let allowance = json!({
            "RateLimit-Limit": { "description": "Requests allowed in the period", "schema": integer["schema"] },
            "RateLimit-Remaining": { "description": "Requests left now", "schema": integer["schema"] },
            "RateLimit-Reset": { "description": "Seconds until the whole allowance is back", "schema": integer["schema"] },
        });
        let limited = &mut document["components"]["responses"]["RateLimited"];
        limited["description"] = json!("Too many requests or login attempts (`rate_limited`)");
        if let (Some(headers), Some(extra)) =
            (limited["headers"].as_object_mut(), allowance.as_object())
        {
            headers.extend(extra.clone());
        }
        if let Some(paths) = document["paths"].as_object_mut() {
            for item in paths.values_mut() {
                let Some(item) = item.as_object_mut() else {
                    continue;
                };
                for operation in item.values_mut() {
                    if let Some(responses) = operation
                        .get_mut("responses")
                        .and_then(Value::as_object_mut)
                    {
                        responses
                            .entry("429")
                            .or_insert_with(|| error_response("RateLimited"));
                    }
                }
            }
        }
        if let Some(description) = document["info"]["description"].as_str() {
            document["info"]["description"] = json!(format!(
                "{description}\n\nRequests are limited per caller; over the limit the answer is \
                 `429` with `Retry-After`. Responses carry `RateLimit-Limit`, \
                 `RateLimit-Remaining` and `RateLimit-Reset`."
            ));
        }
    }
}

/// Which of the app's documents a route serves: the main one, or one of `App::docs_at`.
#[derive(Clone)]
struct Which {
    state: Arc<AdminState>,
    index: Option<usize>,
}

impl Which {
    fn docs(&self) -> Option<&Docs> {
        match self.index {
            None => self.state.docs.as_ref(),
            Some(index) => self.state.more_docs.get(index),
        }
    }
}

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let mut router = Router::new();
    let mut each: Vec<(Option<usize>, String)> = Vec::new();
    if let Some(docs) = &state.docs {
        each.push((None, docs.mount.clone()));
    }
    for (index, docs) in state.more_docs.iter().enumerate() {
        each.push((Some(index), docs.mount.clone()));
    }
    for (index, b) in each {
        let which = Which {
            state: Arc::clone(&state),
            index,
        };
        router = router.merge(
            Router::new()
                .route(&format!("{b}/openapi.json"), get(openapi))
                .route(&format!("{b}/docs"), get(viewer))
                .route(&format!("{b}/redoc"), get(redoc))
                .with_state(which),
        );
    }
    router
}

/// The documentation, if the request may see it. These routes are only mounted when it is
/// enabled.
/// The refusal is boxed only because a whole response is large to pass around by value.
async fn open<'a>(which: &'a Which, parts: &Parts) -> Result<&'a Docs, Box<Response>> {
    let state = &which.state;
    let docs = which
        .docs()
        .ok_or_else(|| Box::new(AdminError::NotFound("documentation".into()).into_response()))?;
    let Some((username, password)) = &docs.config.credentials else {
        return Ok(docs);
    };
    let challenge = || {
        let mut response = (StatusCode::UNAUTHORIZED, "authentication required").into_response();
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"API documentation\", charset=\"UTF-8\""),
        );
        Box::new(response)
    };
    let Some(given) = basic_credentials(parts) else {
        return Err(challenge());
    };
    // Guesses are limited per client like logins are; without an address, for everyone.
    let key = match state.auth.client_ip(parts) {
        Some(address) => format!("documentation from {address}"),
        None => "documentation".to_owned(),
    };
    if let Err(retry_after_secs) = state.limiter.attempt(&key, None).await {
        return Err(Box::new(
            AdminError::RateLimited { retry_after_secs }.into_response(),
        ));
    }
    // Both halves are always compared, so timing does not say which one was wrong.
    let name_ok = constant_time_eq(given.0.as_bytes(), username.as_bytes());
    let password_ok = constant_time_eq(given.1.as_bytes(), password.as_bytes());
    if name_ok & password_ok {
        state.limiter.succeeded(&key, None).await;
        Ok(docs)
    } else {
        tracing::warn!("wrong credentials for the API documentation");
        Err(challenge())
    }
}

/// The username and password of an `Authorization: Basic` header.
fn basic_credentials(parts: &Parts) -> Option<(String, String)> {
    let header = parts.headers.get(AUTHORIZATION)?.to_str().ok()?;
    let encoded = header.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (username, password) = text.split_once(':')?;
    Some((username.to_owned(), password.to_owned()))
}

async fn openapi(State(which): State<Which>, parts: Parts) -> Response {
    match open(&which, &parts).await {
        Ok(docs) => {
            let json = docs.json().await;
            ([(CONTENT_TYPE, "application/json")], json.to_string()).into_response()
        }
        Err(refusal) => *refusal,
    }
}

async fn page(which: &Which, parts: &Parts, viewer: DocsViewer) -> Response {
    let docs = match open(which, parts).await {
        Ok(docs) => docs,
        Err(refusal) => return *refusal,
    };
    let template = match viewer {
        DocsViewer::Swagger => "docs_swagger.html",
        DocsViewer::Redoc => "docs_redoc.html",
        DocsViewer::Scalar => "docs_scalar.html",
    };
    let rendered = which.state.templates.get_template(template).and_then(|t| {
        t.render(context! {
            title => &docs.title,
            openapi_url => format!("{}/openapi.json", docs.mount),
            swagger_js => &docs.config.swagger_js,
            swagger_css => &docs.config.swagger_css,
            redoc_js => &docs.config.redoc_js,
            scalar_js => &docs.config.scalar_js,
            swagger_js_integrity => integrity(&docs.config.swagger_js),
            swagger_css_integrity => integrity(&docs.config.swagger_css),
            redoc_js_integrity => integrity(&docs.config.redoc_js),
            scalar_js_integrity => integrity(&docs.config.scalar_js),
        })
    });
    match rendered {
        Ok(html) => Html(html).into_response(),
        Err(error) => AdminError::from(error).into_response(),
    }
}

async fn viewer(State(which): State<Which>, parts: Parts) -> Response {
    let viewer = which
        .docs()
        .map_or(DocsViewer::Swagger, |d| d.config.viewer);
    page(&which, &parts, viewer).await
}

async fn redoc(State(which): State<Which>, parts: Parts) -> Response {
    page(&which, &parts, DocsViewer::Redoc).await
}

// ---- the document ------------------------------------------------------------------------

/// `blog_post` -> `BlogPost`.
fn schema_name(slug: &str) -> String {
    slug.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

fn reference(schema: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{schema}") })
}

fn error_response(name: &str) -> Value {
    json!({ "$ref": format!("#/components/responses/{name}") })
}

fn json_body(schema: &Value) -> Value {
    json!({ "required": true, "content": { "application/json": { "schema": schema } } })
}

fn json_response(description: &str, schema: &Value) -> Value {
    json!({ "description": description, "content": { "application/json": { "schema": schema } } })
}

fn field_schema(field: &Field) -> Value {
    let mut schema = match field.kind {
        FieldKind::Text | FieldKind::LongText => json!({ "type": "string" }),
        FieldKind::Html => json!({
            "type": "string",
            "contentMediaType": "text/html",
            "description": "Formatted text as HTML; scripts, styles and unknown tags are removed when it is saved",
            "example": "<p>Hello <strong>world</strong></p>",
        }),
        FieldKind::Integer => json!({ "type": "integer" }),
        FieldKind::Float => json!({ "type": "number" }),
        FieldKind::Boolean => json!({ "type": "boolean" }),
        // No `format`: `date-time` would demand a time zone, which plain timestamps lack.
        FieldKind::DateTime => json!({
            "type": "string",
            "description": "Date and time, ISO 8601",
            "example": "2026-03-04T05:06:07",
        }),
        FieldKind::Date => json!({ "type": "string", "format": "date" }),
        FieldKind::Time => json!({ "type": "string", "example": "05:06:07" }),
        FieldKind::Json => json!({ "description": "Any JSON value" }),
        FieldKind::Uuid => json!({ "type": "string", "format": "uuid" }),
        FieldKind::Decimal => json!({
            "type": "string",
            "description": "An exact decimal number, as text",
            "example": "19.99",
        }),
        FieldKind::Choice => json!({ "type": "string", "enum": field.choices }),
        FieldKind::List => json!({ "type": "array", "items": {} }),
        FieldKind::Other => json!({ "description": "A value the API returns but cannot change" }),
    };
    if field.nullable {
        schema["nullable"] = json!(true);
    }
    if let Some(target) = &field.reference {
        schema["description"] = json!(format!("The `{}` of a `{}`", target.column, target.model));
    }
    schema
}

/// The body of a write: the fields that may be sent, and which of them must be.
fn write_schema(
    resource: &dyn Resource,
    creating: bool,
    required: impl Fn(&Field) -> bool,
) -> Value {
    let options = resource.options();
    let mut properties = Map::new();
    let mut needed = Vec::new();
    for field in resource.fields() {
        let writable = field.editable
            && !field.auto
            && (creating || !field.primary_key)
            && !options.readonly_fields.contains(&field.name)
            && !options.hidden_fields.contains(&field.name);
        if !writable {
            continue;
        }
        let mut schema = field_schema(field);
        if options.write_only(&field.name) {
            schema["writeOnly"] = json!(true);
            schema["description"] = json!(if creating {
                "Never returned once saved."
            } else {
                "Never returned once saved; left out, the saved value is kept."
            });
        }
        properties.insert(field.name.clone(), schema);
        // A write-only value left out of a replacement is kept, so it is never required.
        if required(field) && (creating || !options.write_only(&field.name)) {
            needed.push(json!(field.name));
        }
    }
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        // Unknown, hidden and read-only fields are refused, not ignored.
        "additionalProperties": false,
    });
    if !needed.is_empty() {
        schema["required"] = Value::Array(needed);
    }
    for link in resource.links() {
        schema["properties"][&link.name] = link_schema(&link);
    }
    schema
}

/// A many-to-many field: the ids of the linked rows.
fn link_schema(link: &crate::resource::LinkField) -> Value {
    json!({
        "type": "array",
        "items": {},
        "description": format!("The ids of the linked `{}` rows", link.model),
    })
}

fn needs(resource: &dyn Resource, action: Action) -> String {
    format!(
        "Requires the `{}` permission on `{}`.",
        action.as_str(),
        resource.slug()
    )
}

/// Adds one model's schemas and paths.
fn describe_model(
    resource: &dyn Resource,
    api_base: &str,
    schemas: &mut Map<String, Value>,
    paths: &mut Map<String, Value>,
) {
    let slug = resource.slug();
    let name = schema_name(slug);
    let tag = resource.label();
    // `blog_post` -> `blog post`: one row, as opposed to the label, which names them all.
    let noun = slug.replace('_', " ");
    let article = if noun.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    let one = format!("{article} {noun}");
    let options = resource.options();

    let mut properties = Map::new();
    for field in resource
        .fields()
        .iter()
        .filter(|f| !options.unreadable(&f.name))
    {
        properties.insert(field.name.clone(), field_schema(field));
    }
    for link in resource.links() {
        properties.insert(link.name.clone(), link_schema(&link));
    }
    schemas.insert(
        name.clone(),
        json!({ "type": "object", "properties": properties }),
    );

    // `POST` may leave out what the database fills in; `PUT` replaces the whole record.
    // A UUID key left out is made up.
    let create = write_schema(resource, true, |f| {
        !f.nullable && !f.has_default && !(f.primary_key && f.kind == FieldKind::Uuid)
    });
    let replace = write_schema(resource, false, |f| !f.nullable);
    let (create_name, replace_name) = if create == replace {
        (format!("{name}Input"), format!("{name}Input"))
    } else {
        (format!("{name}Create"), format!("{name}Replace"))
    };
    schemas.insert(create_name.clone(), create);
    schemas.insert(replace_name.clone(), replace);
    let patch_name = format!("{name}Patch");
    schemas.insert(patch_name.clone(), write_schema(resource, false, |_| false));

    let sort_values: Vec<String> = resource
        .fields()
        .iter()
        .filter(|f| !options.unreadable(&f.name))
        .flat_map(|f| [f.name.clone(), format!("-{}", f.name)])
        .collect();
    // One parameter per column a list can be filtered by; the comparison suffixes are
    // described rather than listed, or every model would have hundreds of parameters.
    let reserved = ["page", "per_page", "q", "sort"];
    let mut parameters = vec![
        json!({ "name": "page", "in": "query", "description": "Page number, from 1", "schema": { "type": "integer", "minimum": 1, "default": 1 } }),
        json!({ "name": "per_page", "in": "query", "description": "Rows per page", "schema": { "type": "integer", "minimum": 1, "maximum": 100 } }),
        json!({ "name": "q", "in": "query", "description": "Search text; matches any searchable column, ignoring case", "schema": { "type": "string" } }),
        json!({ "name": "sort", "in": "query", "description": "Column to order by; prefix with `-` for highest first. By default rows come in primary-key order.", "schema": { "type": "string", "enum": sort_values } }),
    ];
    for field in resource.fields().iter().filter(|f| {
        !options.unreadable(&f.name)
            && !reserved.contains(&f.name.as_str())
            && !matches!(f.kind, FieldKind::Json | FieldKind::Other)
    }) {
        let mut description = format!(
            "Only rows whose {} equals this. Also `{name}__gt`, `{name}__gte`, `{name}__lt`, \
             `{name}__lte` to compare, and `{name}__isnull=true|false`",
            field.label.to_lowercase(),
            name = field.name
        );
        if matches!(field.kind, FieldKind::Date | FieldKind::DateTime) {
            description.push_str(&format!(
                "; `{}__range=today|7d|30d|month|year` for a period (UTC)",
                field.name
            ));
        }
        description.push('.');
        parameters.push(json!({
            "name": field.name,
            "in": "query",
            "description": description,
            "schema": { "type": "string" },
        }));
    }
    for filter in &options.custom_filters {
        let choices: Vec<&str> = filter.choices.iter().map(|(v, _, _)| v.as_str()).collect();
        let described: Vec<String> = filter
            .choices
            .iter()
            .map(|(value, label, _)| format!("`{value}`: {label}"))
            .collect();
        parameters.push(json!({
            "name": filter.name,
            "in": "query",
            "description": format!("{}. {}.", filter.label, described.join("; ")),
            "schema": { "type": "string", "enum": choices },
        }));
    }
    let list = json!({
        "type": "object",
        "properties": {
            "data": { "type": "array", "items": reference(&name) },
            "meta": reference("ListMeta"),
        },
    });
    paths.insert(
        format!("{api_base}/{slug}"),
        json!({
            "get": {
                "tags": [tag],
                "summary": format!("List {tag}"),
                "description": needs(resource, Action::View),
                "operationId": format!("list_{slug}"),
                "parameters": parameters,
                "responses": {
                    "200": json_response("One page of rows", &list),
                    "401": error_response("Unauthorized"),
                    "403": error_response("Forbidden"),
                    "422": error_response("Invalid"),
                },
            },
            "post": {
                "tags": [tag],
                "summary": format!("Create {one}"),
                "description": needs(resource, Action::Add),
                "operationId": format!("create_{slug}"),
                "requestBody": json_body(&reference(&create_name)),
                "responses": {
                    "201": {
                        "description": "The row as stored",
                        "headers": { "Location": { "description": "URL of the new row", "schema": { "type": "string" } } },
                        "content": { "application/json": { "schema": reference(&name) } },
                    },
                    "401": error_response("Unauthorized"),
                    "403": error_response("Forbidden"),
                    "409": error_response("Conflict"),
                    "422": error_response("Invalid"),
                },
            },
        }),
    );

    // Single rows are addressed by primary key; a model without exactly one has no such URLs.
    let mut keys = resource.fields().iter().filter(|f| f.primary_key);
    let (Some(key), None) = (keys.next(), keys.next()) else {
        return;
    };
    let key_type = if key.kind == FieldKind::Integer {
        "integer"
    } else {
        "string"
    };
    let write = |verb: &str, summary: &str, body: &str| {
        json!({
            "tags": [tag],
            "summary": summary,
            "description": needs(resource, Action::Change),
            "operationId": format!("{verb}_{slug}"),
            "requestBody": json_body(&reference(body)),
            "responses": {
                "200": json_response("The row as stored", &reference(&name)),
                "401": error_response("Unauthorized"),
                "403": error_response("Forbidden"),
                "404": error_response("NotFound"),
                "409": error_response("Conflict"),
                "422": error_response("Invalid"),
            },
        })
    };
    paths.insert(
        format!("{api_base}/{slug}/{{id}}"),
        json!({
            "parameters": [
                { "name": "id", "in": "path", "required": true, "description": format!("The row's `{}`", key.name), "schema": { "type": key_type } },
            ],
            "get": {
                "tags": [tag],
                "summary": format!("Get {one}"),
                "description": needs(resource, Action::View),
                "operationId": format!("get_{slug}"),
                "responses": {
                    "200": json_response("The row", &reference(&name)),
                    "401": error_response("Unauthorized"),
                    "403": error_response("Forbidden"),
                    "404": error_response("NotFound"),
                },
            },
            "put": write("replace", &format!("Replace {one}"), &replace_name),
            "patch": write("update", &format!("Change some fields of {one}"), &patch_name),
            "delete": {
                "tags": [tag],
                "summary": format!("Delete {one}"),
                "description": needs(resource, Action::Delete),
                "operationId": format!("delete_{slug}"),
                "responses": {
                    "204": { "description": "Deleted" },
                    "401": error_response("Unauthorized"),
                    "403": error_response("Forbidden"),
                    "404": error_response("NotFound"),
                    "409": error_response("Conflict"),
                },
            },
        }),
    );
    // Nobody may write a read-only model, so its API offers only reading.
    if resource.options().read_only {
        for path in [
            format!("{api_base}/{slug}"),
            format!("{api_base}/{slug}/{{id}}"),
        ] {
            if let Some(Value::Object(methods)) = paths.get_mut(&path) {
                methods.retain(|method, _| method == "get" || method == "parameters");
            }
        }
    }
}

/// Adds a model's history endpoint, when the audit log is on.
fn describe_history(resource: &dyn Resource, api_base: &str, paths: &mut Map<String, Value>) {
    let slug = resource.slug();
    paths.insert(
        format!("{api_base}/{slug}/{{id}}/history"),
        json!({
            "parameters": [
                { "name": "id", "in": "path", "required": true, "description": "The row's id", "schema": { "type": "string" } },
                { "name": "page", "in": "query", "required": false, "description": "The page, from 1; 50 entries each, newest first", "schema": { "type": "integer", "minimum": 1 } },
            ],
            "get": {
                "tags": [resource.label()],
                "summary": format!("Changes to one row of {}", resource.label()),
                "description": format!("{} Superusers also see those of a row since deleted.", needs(resource, Action::View)),
                "operationId": format!("history_{slug}"),
                "responses": {
                    "200": json_response("The changes, newest first", &json!({
                        "type": "object",
                        "properties": {
                            "entries": { "type": "array", "items": reference("AuditEntry") },
                            "page": { "type": "integer" },
                            "pages": { "type": "integer" },
                        },
                    })),
                    "401": error_response("Unauthorized"),
                    "403": error_response("Forbidden"),
                    "404": error_response("NotFound"),
                },
            },
        }),
    );
}

/// Adds the file endpoints.
fn describe_files(
    api_base: &str,
    schemas: &mut Map<String, Value>,
    paths: &mut Map<String, Value>,
) {
    let tag = "Files";
    let needs = |action: Action| {
        format!(
            "Requires the `{}` permission on `{FILES}`.",
            action.as_str()
        )
    };
    schemas.insert(
        "File".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "integer" },
                "filename": { "type": "string", "description": "The name the client gave; the file is stored under a name of the server's own" },
                "content_type": { "type": "string" },
                "size": { "type": "integer", "description": "Bytes" },
                "created_by": { "type": "string" },
                "url": { "type": "string", "description": "Where to download it" },
            },
        }),
    );
    schemas.insert(
        "Upload".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "filename": { "type": "string" },
                "size": { "type": "integer", "description": "Bytes the finished file will have" },
                "received": { "type": "integer", "description": "Bytes received so far: the offset of the next chunk" },
                "max_chunk_bytes": { "type": "integer" },
                "complete": { "type": "boolean" },
                "url": { "type": "string" },
            },
        }),
    );
    let file_id =
        json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "integer" } });
    let upload_id =
        json!({ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } });
    let file_list = json!({
        "type": "object",
        "properties": {
            "data": { "type": "array", "items": reference("File") },
            "meta": reference("ListMeta"),
        },
    });
    paths.insert(
        format!("{api_base}/files"),
        json!({
            "get": {
                "tags": [tag], "summary": "List files", "description": needs(Action::View), "operationId": "list_files",
                "parameters": [{ "name": "page", "in": "query", "schema": { "type": "integer", "minimum": 1, "default": 1 } }],
                "responses": { "200": json_response("One page of files, newest first", &file_list), "401": error_response("Unauthorized"), "403": error_response("Forbidden") },
            },
            "post": {
                "tags": [tag], "summary": "Upload a file", "operationId": "upload_file",
                "description": format!("{} For large files or unreliable connections, use the resumable upload instead.", needs(Action::Add)),
                "requestBody": { "required": true, "content": { "multipart/form-data": { "schema": {
                    "type": "object", "required": ["file"],
                    "properties": { "file": { "type": "string", "format": "binary" } },
                } } } },
                "responses": { "201": json_response("The stored file", &reference("File")), "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "413": error_response("TooLarge") },
            },
        }),
    );
    paths.insert(
        format!("{api_base}/files/{{id}}"),
        json!({
            "parameters": [file_id],
            "get": {
                "tags": [tag], "summary": "Get a file's details", "description": needs(Action::View), "operationId": "get_file",
                "responses": { "200": json_response("The file", &reference("File")), "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound") },
            },
            "delete": {
                "tags": [tag], "summary": "Delete a file", "description": needs(Action::Delete), "operationId": "delete_file",
                "responses": { "204": { "description": "Deleted" }, "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound"), "409": error_response("Conflict") },
            },
        }),
    );
    paths.insert(
        format!("{api_base}/files/{{id}}/content"),
        json!({
            "parameters": [file_id],
            "get": {
                "tags": [tag], "summary": "Download a file", "description": needs(Action::View), "operationId": "download_file",
                "responses": {
                    "200": { "description": "The file, always as an attachment", "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } } },
                    "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound"),
                },
            },
        }),
    );
    paths.insert(
        format!("{api_base}/uploads"),
        json!({
            "post": {
                "tags": [tag], "summary": "Start a resumable upload", "operationId": "begin_upload",
                "description": format!("{} Then send the file in chunks with `PATCH`.", needs(Action::Add)),
                "requestBody": json_body(&json!({
                    "type": "object", "required": ["filename", "size"],
                    "properties": {
                        "filename": { "type": "string" },
                        "size": { "type": "integer", "description": "Size of the whole file in bytes" },
                        "content_type": { "type": "string" },
                    },
                })),
                "responses": { "201": json_response("The upload to send chunks to", &reference("Upload")), "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "413": error_response("TooLarge") },
            },
        }),
    );
    let offset = json!({ "Upload-Offset": { "description": "Bytes received so far", "schema": { "type": "integer" } } });
    paths.insert(
        format!("{api_base}/uploads/{{id}}"),
        json!({
            "parameters": [upload_id],
            "get": {
                "tags": [tag], "summary": "Get how much of an upload has arrived", "operationId": "upload_status",
                "description": format!("{} This is how a client resumes after a dropped connection.", needs(Action::Add)),
                "responses": { "200": { "description": "The upload", "headers": offset, "content": { "application/json": { "schema": reference("Upload") } } }, "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound") },
            },
            "patch": {
                "tags": [tag], "summary": "Send the next chunk of an upload", "operationId": "append_chunk",
                "description": format!("{} Chunks are sent in order. The chunk that completes the file answers `201` with the stored file.", needs(Action::Add)),
                "parameters": [{ "name": "Upload-Offset", "in": "header", "required": true, "description": "Position of this chunk in the file; must equal the bytes received so far", "schema": { "type": "integer" } }],
                "requestBody": { "required": true, "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } } },
                "responses": {
                    "200": { "description": "Chunk stored; more are expected", "headers": offset, "content": { "application/json": { "schema": reference("Upload") } } },
                    "201": json_response("The file is complete", &reference("File")),
                    "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound"),
                    "409": error_response("Conflict"), "413": error_response("TooLarge"),
                },
            },
            "delete": {
                "tags": [tag], "summary": "Cancel an upload", "description": needs(Action::Add), "operationId": "abort_upload",
                "responses": { "204": { "description": "Cancelled" }, "401": error_response("Unauthorized"), "403": error_response("Forbidden"), "404": error_response("NotFound") },
            },
        }),
    );
}

fn error(description: &str) -> Value {
    json_response(description, &reference("Error"))
}

/// The logins for apps under `{api_base}/auth/`, as far as this site offers them.
fn describe_auth(
    api_base: &str,
    auth: &crate::auth::AuthConfig,
    accounts: bool,
    schemas: &mut Map<String, Value>,
    paths: &mut Map<String, Value>,
) {
    let methods = &auth.methods;
    let tag = "Authentication";
    let ok = || json_response("Logged in", &reference("Token"));
    let challenge = || {
        json_response(
            "The account has two-factor login: send the `challenge` with a code to `POST /auth/totp` (`totp_required`)",
            &reference("Challenge"),
        )
    };
    let object = |properties: Value, required: &[&str]| json!({ "type": "object", "required": required, "properties": properties });
    let public = |summary: &str, description: &str, id: &str, body: Value, responses: Value| {
        json!({ "post": {
            "tags": [tag], "summary": summary, "description": description, "operationId": id,
            "security": [], "requestBody": json_body(&body), "responses": responses,
        } })
    };
    let mut add = |path: &str, item: Value| {
        paths.insert(format!("{api_base}/auth/{path}"), item);
    };

    schemas.insert(
        "Challenge".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "error": { "$ref": "#/components/schemas/Error/properties/error" },
                "challenge": { "type": "string", "description": "Send with a code to `POST /auth/totp` within 5 minutes; present only for `totp_required`" },
            },
        }),
    );

    add(
        "totp",
        public(
            "Finish a two-factor login",
            "The second step of any login for an account with two-factor login: the `challenge` it answered with, and a code from the authenticator app or a recovery code.",
            "login_totp",
            object(
                json!({ "challenge": { "type": "string" }, "code": { "type": "string", "example": "123456" } }),
                &["challenge", "code"],
            ),
            json!({ "200": ok(), "401": error("Wrong code (`unauthorized`) or expired challenge (`challenge_expired`)"), "429": error_response("RateLimited") }),
        ),
    );
    if accounts && auth.refresh_ttl_secs > 0 {
        let refresh = object(
            json!({ "refresh_token": { "type": "string" } }),
            &["refresh_token"],
        );
        add(
            "refresh",
            public(
                "Refresh a login",
                "A new access token and refresh token for a refresh token, which is then spent. Using a spent one again ends that whole login.",
                "refresh_token",
                refresh.clone(),
                json!({ "200": ok(), "401": error("Not valid, expired or already used (`invalid_refresh_token`)") }),
            ),
        );
        add(
            "logout",
            public(
                "Log out",
                "Ends the login the refresh token belongs to. The access token works until it expires.",
                "logout",
                refresh,
                json!({ "204": { "description": "Logged out" } }),
            ),
        );
    }

    if !methods.providers.is_empty() {
        let names: Vec<&str> = methods.providers.iter().map(|p| p.name.as_str()).collect();
        let id_tokens: Vec<&str> = methods
            .providers
            .iter()
            .filter(|p| p.issues_id_tokens())
            .map(|p| p.name.as_str())
            .collect();
        add(
            "{provider}",
            json!({ "post": {
                "tags": [tag],
                "summary": "Log in through another site",
                "description": format!(
                    "The app logged the person in with the provider and sends what it got: an `id_token` (providers {}), or the `code` with the `redirect_uri` and PKCE `code_verifier` it used (any provider). New addresses get an account if sign-up allows them.",
                    if id_tokens.is_empty() { "none here".to_owned() } else { id_tokens.join(", ") }
                ),
                "operationId": "login_provider",
                "security": [],
                "parameters": [{ "name": "provider", "in": "path", "required": true, "schema": { "type": "string", "enum": names } }],
                "requestBody": json_body(&json!({ "type": "object", "properties": {
                    "id_token": { "type": "string" },
                    "nonce": { "type": "string", "description": "The nonce the app sent to the provider, if any" },
                    "code": { "type": "string" },
                    "code_verifier": { "type": "string" },
                    "redirect_uri": { "type": "string", "description": "One of `auth.app.redirect_uris`" },
                } })),
                "responses": {
                    "200": ok(), "401": challenge(),
                    "403": error("No account for that address, and sign-up does not allow it (`no_account`)"),
                    "422": error_response("Invalid"),
                },
            } }),
        );
    }

    let mail = accounts && methods.app.url.is_some();
    let email = || {
        object(
            json!({ "email": { "type": "string", "format": "email" } }),
            &["email"],
        )
    };
    let sent = || json!({ "202": { "description": "If the address may do this, a message with a link to the app is on its way" }, "429": error_response("RateLimited") });
    if mail && methods.magic_link {
        add(
            "link",
            public(
                "Send a login link",
                "E-mails a login link to the app; the app sends its token to `POST /auth/link/verify`.",
                "login_link",
                email(),
                sent(),
            ),
        );
        add(
            "link/verify",
            public(
                "Log in with a link",
                "The token from a login link. It works once, within 15 minutes.",
                "login_link_verify",
                object(json!({ "token": { "type": "string" } }), &["token"]),
                json!({ "200": ok(), "401": challenge(), "400": error("Expired or used (`invalid_link`)") }),
            ),
        );
    }
    if mail && methods.password {
        add(
            "register",
            public(
                "Sign up",
                "E-mails a confirmation link to an address sign-up allows; the password is chosen at `POST /auth/register/verify`.",
                "register",
                email(),
                sent(),
            ),
        );
        add(
            "register/verify",
            public(
                "Confirm a sign-up",
                "The token from a confirmation link and the password to use. Creates the account and logs it in.",
                "register_verify",
                object(
                    json!({ "token": { "type": "string" }, "password": { "type": "string", "format": "password" } }),
                    &["token", "password"],
                ),
                json!({ "200": ok(), "400": error("Expired or used (`invalid_link`)"), "422": error_response("Invalid") }),
            ),
        );
        add(
            "password/forgot",
            public(
                "Forgot the password",
                "E-mails a link to the app for choosing a new password.",
                "password_forgot",
                email(),
                sent(),
            ),
        );
        add(
            "password/reset",
            public(
                "Choose a new password",
                "The token from a reset link and the new password. Every login made with the old password ends.",
                "password_reset",
                object(
                    json!({ "token": { "type": "string" }, "password": { "type": "string", "format": "password" } }),
                    &["token", "password"],
                ),
                json!({ "204": { "description": "Changed" }, "400": error("Expired or used (`invalid_link`)"), "422": error_response("Invalid") }),
            ),
        );
    }

    let mine = |summary: &str, description: &str, id: &str| {
        json!({ "tags": [tag], "summary": summary, "description": description, "operationId": id,
                "responses": { "401": error_response("Unauthorized"), "403": error_response("Forbidden") } })
    };
    let with_body = |mut operation: Value, body: Value, success: (&str, Value)| {
        operation["requestBody"] = json_body(&body);
        operation["responses"][success.0] = success.1;
        operation
    };
    let mut me = json!({ "get": mine("The logged-in account", "Who the request is logged in as: username, staff, superuser and, for the built-in accounts, the profile.", "me") });
    let mut account = json!({
        "type": "object",
        "properties": {
            "username": { "type": "string" },
            "staff": { "type": "boolean" },
            "superuser": { "type": "boolean" },
        },
    });
    if accounts {
        let profile = json!({
            "id": { "type": "integer" },
            "email": { "type": "string", "nullable": true },
            "first_name": { "type": "string", "nullable": true },
            "last_name": { "type": "string", "nullable": true },
            "two_factor": { "type": "boolean" },
            "last_login": { "type": "string", "format": "date-time", "nullable": true },
        });
        if let (Some(properties), Value::Object(profile)) =
            (account["properties"].as_object_mut(), profile)
        {
            properties.extend(profile);
        }
    }
    schemas.insert("Me".to_owned(), account);
    me["get"]["responses"]["200"] = json_response("The account", &reference("Me"));
    if accounts {
        me["patch"] = with_body(
            mine(
                "Change your profile",
                "First and last name, phone. Empty values clear a field.",
                "me_update",
            ),
            object(
                json!({ "first_name": { "type": "string" }, "last_name": { "type": "string" }, "phone": { "type": "string" } }),
                &[],
            ),
            ("204", json!({ "description": "Changed" })),
        );
    }
    add("me", me);
    if !accounts {
        return;
    }
    if methods.password {
        add(
            "me/password",
            json!({ "post": with_body(
            mine("Change your password", "With the current password. Answers with new tokens: the change ends every older login.", "me_password"),
            object(json!({ "current": { "type": "string", "format": "password" }, "password": { "type": "string", "format": "password" } }), &["current", "password"]),
            ("200", ok()),
        ) }),
        );
    }
    let code = || object(json!({ "code": { "type": "string" } }), &["code"]);
    let mut setup = mine(
        "Start two-factor setup",
        "A new authenticator key (`secret`, and an `otpauth://` `uri` for a QR code), stored once confirmed.",
        "me_totp",
    );
    setup["responses"]["200"] = json!({ "description": "The key to scan" });
    add("me/totp", json!({ "post": setup }));
    add(
        "me/totp/confirm",
        json!({ "post": with_body(
        mine("Turn two-factor login on", "The key from `POST /auth/me/totp` and a current code from it; `password` unless the login is under 15 minutes old. Answers with the recovery codes, shown once.", "me_totp_confirm"),
        object(json!({ "secret": { "type": "string" }, "code": { "type": "string" }, "password": { "type": "string", "format": "password" } }), &["secret", "code"]),
        ("200", json!({ "description": "`recovery_codes`" })),
    ) }),
    );
    add(
        "me/totp/disable",
        json!({ "post": with_body(
        mine("Turn two-factor login off", "With a current code or a recovery code.", "me_totp_disable"),
        code(),
        ("204", json!({ "description": "Off" })),
    ) }),
    );
    add(
        "me/recovery-codes",
        json!({ "post": with_body(
        mine("New recovery codes", "Replaces the recovery codes, for a current code from the authenticator app.", "me_recovery_codes"),
        code(),
        ("200", json!({ "description": "`recovery_codes`" })),
    ) }),
    );
    let mut links = mine(
        "Your linked sites",
        "The other sites this account logs in through.",
        "me_identities",
    );
    links["responses"]["200"] = json!({ "description": "`data`: the links" });
    add("me/identities", json!({ "get": links }));
    let mut unlink = mine(
        "Forget a linked site",
        "The next login through it is matched by e-mail address again.",
        "me_identity_delete",
    );
    unlink["responses"]["204"] = json!({ "description": "Forgotten" });
    unlink["parameters"] =
        json!([{ "name": "id", "in": "path", "required": true, "schema": { "type": "integer" } }]);
    add("me/identities/{id}", json!({ "delete": unlink }));
    if auth.api_keys {
        let mut list = mine(
            "Your API keys",
            "The keys themselves are never shown again.",
            "me_api_keys",
        );
        list["responses"]["200"] = json!({ "description": "`data`: the keys" });
        add(
            "me/api-keys",
            json!({
                "get": list,
                "post": with_body(
                    mine("Make an API key", "Shown in this answer only. `expires_in_days` is 30, 90 (default), 365 or null for never; `password` unless the login is under 15 minutes old. API keys cannot make keys.", "me_api_key_create"),
                    object(json!({ "name": { "type": "string" }, "expires_in_days": { "type": "integer", "nullable": true }, "read_only": { "type": "boolean" }, "password": { "type": "string", "format": "password" } }), &["name"]),
                    ("201", json!({ "description": "`key`: the new key" })),
                ),
            }),
        );
        let mut revoke = mine("Revoke an API key", "", "me_api_key_revoke");
        revoke["responses"]["204"] = json!({ "description": "Revoked" });
        revoke["parameters"] = json!([{ "name": "id", "in": "path", "required": true, "schema": { "type": "integer" } }]);
        add("me/api-keys/{id}", json!({ "delete": revoke }));
    }
}

/// The endpoints for signing in as other accounts, with `App::impersonation`.
fn describe_impersonation(
    api_base: &str,
    schemas: &mut Map<String, Value>,
    paths: &mut Map<String, Value>,
) {
    let tag = "Authentication";
    if let Some(properties) = schemas
        .get_mut("Me")
        .and_then(|me| me["properties"].as_object_mut())
    {
        properties.insert(
            "impersonated_by".to_owned(),
            json!({ "type": "string", "description": "The member of staff, when the request is signed in as the account by one; absent otherwise" }),
        );
    }
    schemas.insert(
        "Impersonation".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "The sign-in's id, for `POST /auth/impersonate/end`" },
                "username": { "type": "string", "description": "The account signed in as" },
                "by": { "type": "string", "description": "The member of staff" },
                "reason": { "type": "string", "nullable": true },
                "started_at": { "type": "string", "format": "date-time" },
                "expires_at": { "type": "string", "format": "date-time" },
            },
        }),
    );
    schemas.insert(
        "ImpersonationToken".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "access_token": { "type": "string", "description": "Send as `Authorization: Bearer <token>`: requests are the account's. There is no refresh token" },
                "token_type": { "type": "string", "example": "Bearer" },
                "expires_in": { "type": "integer", "description": "Seconds" },
                "impersonation": reference("Impersonation"),
            },
        }),
    );
    let forbidden = || {
        error(
            "No permission to sign in as other accounts, an API key, or an account the rules refuse (`forbidden`)",
        )
    };
    paths.insert(
        format!("{api_base}/auth/impersonate"),
        json!({ "post": {
            "tags": [tag],
            "summary": "Sign in as another account",
            "description": "For staff with the permission `impersonate_user` on accounts, logged in with a token: a token of the account `username` (or `user_id`), for `minutes` (at most the site's limit, an hour by default). Nobody can sign in as a superuser; only superusers can sign in as staff.",
            "operationId": "impersonate",
            "requestBody": json_body(&json!({ "type": "object", "properties": {
                "username": { "type": "string" },
                "user_id": { "type": "integer" },
                "reason": { "type": "string", "description": "Kept with the sign-in and in the audit log, such as a support ticket" },
                "minutes": { "type": "integer", "minimum": 1 },
            } })),
            "responses": {
                "201": json_response("Signed in", &reference("ImpersonationToken")),
                "401": error_response("Unauthorized"),
                "403": forbidden(),
                "404": error("No such account (`not_found`)"),
                "422": error_response("Invalid"),
            },
        } }),
    );
    paths.insert(
        format!("{api_base}/auth/impersonate/end"),
        json!({ "post": {
            "tags": [tag],
            "summary": "End a sign-in as another account",
            "description": "With the sign-in's own token and no body, ends it. With the token of staff who may sign in as others, ends the one whose `id` is sent.",
            "operationId": "impersonate_end",
            "requestBody": { "required": false, "content": { "application/json": { "schema": { "type": "object", "properties": {
                "id": { "type": "string" },
            } } } } },
            "responses": {
                "204": { "description": "Ended" },
                "401": error_response("Unauthorized"),
                "403": forbidden(),
                "404": error("No sign-in that still stands with that id (`not_found`)"),
            },
        } }),
    );
    paths.insert(
        format!("{api_base}/auth/impersonate/code"),
        json!({ "post": {
            "tags": [tag],
            "summary": "Take over a sign-in from the admin",
            "description": "The code the admin put after `#impersonation_code=` in the address of `Impersonation::handoff_url`, traded once, within two minutes, for the token.",
            "operationId": "impersonate_code",
            "security": [],
            "requestBody": json_body(&json!({ "type": "object", "required": ["code"], "properties": {
                "code": { "type": "string" },
            } })),
            "responses": {
                "200": json_response("Signed in", &reference("ImpersonationToken")),
                "401": error("Not valid, used or too late (`invalid_impersonation_code`)"),
            },
        } }),
    );
    paths.insert(
        format!("{api_base}/auth/impersonations"),
        json!({ "get": {
            "tags": [tag],
            "summary": "Sign-ins as other accounts",
            "description": "Those that still stand, newest first, for staff who may sign in as others.",
            "operationId": "impersonations",
            "responses": {
                "200": json_response("The sign-ins", &json!({ "type": "object", "properties": {
                    "impersonations": { "type": "array", "items": reference("Impersonation") },
                } })),
                "401": error_response("Unauthorized"),
                "403": forbidden(),
            },
        } }),
    );
}

/// Builds the OpenAPI 3.0 document for everything the app generates.
fn document(
    config: &DocsConfig,
    title: &str,
    api_base: &str,
    resources: &[Arc<dyn Resource>],
    auth: &crate::auth::AuthConfig,
    parts: ApiParts,
) -> Value {
    let ApiParts {
        uploads,
        accounts,
        audit,
        impersonation,
    } = parts;
    let api_keys = auth.api_keys;
    let mut schemas = Map::new();
    let mut paths = Map::new();
    let token_url = format!("{api_base}/auth/token");

    schemas.insert(
        "Error".to_owned(),
        json!({
            "type": "object",
            "properties": { "error": { "type": "object", "properties": {
                "code": { "type": "string", "description": "Stable, machine-readable", "example": "not_found" },
                "message": { "type": "string" },
                "field": { "type": "string", "nullable": true, "description": "The field at fault, for `invalid_field`" },
            } } },
        }),
    );
    schemas.insert(
        "ListMeta".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "total": { "type": "integer", "description": "Rows matching the request, on all pages" },
                "page": { "type": "integer" },
                "per_page": { "type": "integer" },
            },
        }),
    );
    schemas.insert(
        "Credentials".to_owned(),
        json!({
            "type": "object", "required": ["username", "password"],
            "properties": {
                "username": { "type": "string", "description": "Username, or the account's e-mail address" },
                "password": { "type": "string", "format": "password" },
                "totp": { "type": "string", "description": "Six-digit authenticator code, for accounts with two-factor authentication", "example": "123456" },
            },
        }),
    );
    schemas.insert(
        "Token".to_owned(),
        json!({
            "type": "object",
            "properties": {
                "access_token": { "type": "string", "description": "Send as `Authorization: Bearer <token>`" },
                "token": { "type": "string", "deprecated": true, "description": "The same token, under its older name; use `access_token`" },
                "token_type": { "type": "string", "example": "Bearer" },
                "expires_in": { "type": "integer", "description": "Seconds" },
                "refresh_token": { "type": "string", "description": "Trade it for a new pair at `POST /auth/refresh` when the access token expires; it works once" },
                "refresh_expires_in": { "type": "integer", "description": "Seconds the refresh token lasts unused" },
            },
        }),
    );
    paths.insert(
        token_url.clone(),
        json!({
            "post": {
                "tags": ["Authentication"],
                "summary": "Log in",
                "description": "Exchanges a username and password for a bearer token. Accepts JSON or a form.",
                "operationId": "create_token",
                "security": [],
                "requestBody": { "required": true, "content": {
                    "application/json": { "schema": reference("Credentials") },
                    "application/x-www-form-urlencoded": { "schema": reference("Credentials") },
                } },
                "responses": {
                    "200": json_response("A token", &reference("Token")),
                    "401": json_response(
                        "Wrong username, password or authenticator code (`unauthorized`), or a right password for an account with two-factor login and no `totp` (`totp_required`, with a `challenge`)",
                        &reference("Challenge"),
                    ),
                    "403": error("Two-factor login is required but the account has none (`totp_setup_required`)"),
                    "429": error_response("RateLimited"),
                },
            },
        }),
    );
    describe_auth(api_base, auth, accounts, &mut schemas, &mut paths);
    if accounts && impersonation {
        describe_impersonation(api_base, &mut schemas, &mut paths);
    }

    let mut tags = vec![json!({ "name": "Authentication" })];
    for resource in resources.iter().filter(|r| !r.options().no_api) {
        describe_model(resource.as_ref(), api_base, &mut schemas, &mut paths);
        if audit && !resource.options().not_audited {
            describe_history(resource.as_ref(), api_base, &mut paths);
        }
        tags.push(json!({ "name": resource.label() }));
    }
    if audit {
        schemas.insert(
            "AuditEntry".into(),
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "at": { "type": "string", "format": "date-time" },
                    "username": { "type": ["string", "null"], "description": "The account; `null` for the app itself" },
                    "via": { "type": "string", "enum": ["admin", "api", "api_key", "app", "system"] },
                    "action": { "type": "string", "description": "`create`, `update`, `delete`, or the app's own" },
                    "label": { "type": "string", "description": "The record's name at the time" },
                    "changes": {
                        "type": "object",
                        "description": "Each changed field's `[before, after]`; hidden fields' values read `(hidden)`",
                        "additionalProperties": { "type": "array", "minItems": 2, "maxItems": 2 },
                    },
                },
            }),
        );
    }
    if uploads {
        describe_files(api_base, &mut schemas, &mut paths);
        tags.push(json!({ "name": "Files" }));
    }

    let mut description = config.description.clone().unwrap_or_default();
    if !description.is_empty() {
        description.push_str("\n\n");
    }
    let _ = write!(
        description,
        "Authenticate with a bearer token from `POST {token_url}`{}. What an account may do \
         depends on its permissions; a refused request answers `403`.",
        if api_keys {
            ", or with an API key made on the account's API keys page"
        } else {
            ""
        }
    );

    let mut document = json!({
        "openapi": "3.0.3",
        "info": { "title": title, "version": config.version, "description": description },
        "tags": tags,
        "paths": paths,
        // Either way of supplying the token will do.
        "security": [{ "password": [] }, { "bearer": [] }],
        "components": {
            "schemas": schemas,
            "securitySchemes": {
                "password": {
                    "type": "oauth2",
                    "description": "Log in with a username and password. Accounts with two-factor authentication use `bearer` instead.",
                    "flows": { "password": { "tokenUrl": token_url, "scopes": {} } },
                },
                "bearer": {
                    "type": "http", "scheme": "bearer", "bearerFormat": "JWT",
                    "description": format!("A token from `POST {token_url}`, or an API key (`cadmus_...`)"),
                },
            },
            "responses": {
                "Unauthorized": error("No valid token was sent (`unauthorized`)"),
                "Forbidden": error("The account lacks the permission (`forbidden`)"),
                "NotFound": error("No such row or model (`not_found`)"),
                "Conflict": error("The change conflicts with existing data, e.g. a unique or foreign key (`conflict`)"),
                "Invalid": error("A field is missing, unknown, read-only or of the wrong type (`invalid_field`)"),
                "TooLarge": error("The upload exceeds a size limit (`too_large`)"),
                "RateLimited": {
                    "description": "Too many attempts (`rate_limited`)",
                    "headers": { "Retry-After": { "description": "Seconds to wait", "schema": { "type": "integer" } } },
                    "content": { "application/json": { "schema": reference("Error") } },
                },
            },
        },
    });
    if api_keys {
        document["security"]
            .as_array_mut()
            .expect("security is a list")
            .push(json!({ "apiKey": [] }));
        document["components"]["securitySchemes"]["apiKey"] = json!({
            "type": "apiKey", "in": "header", "name": "X-API-Key",
            "description": "An API key from the account's API keys page in the admin. It can \
                            also be sent as a bearer token.",
        });
    }
    document
}
