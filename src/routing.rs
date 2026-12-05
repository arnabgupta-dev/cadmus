//! Your own routes, documented automatically: what a handler takes and answers with is read
//! from its arguments and its return type, and added to the API documentation next to the
//! generated endpoints.
//!
//! ```
//! use axum::extract::Path;
//! use axum::Json;
//! use cadmus::routing::{ApiRoutes, Created, get, post};
//! use cadmus::{ApiResult, CurrentUser};
//! use cadmus::schemars::JsonSchema;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, JsonSchema)]
//! struct Quote {
//!     id: u64,
//!     /// Total in cents.
//!     total: i64,
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct NewQuote {
//!     items: Vec<String>,
//! }
//!
//! /// Shown as "Show quote": the summary comes from the function's name.
//! async fn show_quote(Path(id): Path<u64>) -> ApiResult<Json<Quote>> {
//!     Ok(Json(Quote { id, total: 1250 }))
//! }
//!
//! async fn create_quote(_user: CurrentUser, Json(new): Json<NewQuote>) -> Created<Json<Quote>> {
//!     Created(Json(Quote { id: 1, total: 100 * new.items.len() as i64 }))
//! }
//!
//! let routes: ApiRoutes = ApiRoutes::new()
//!     .tag("Quotes")
//!     .route("/quotes/{id}", get(show_quote))
//!     .route("/quotes", post(create_quote).description("Prices the items, and keeps the quote for a week."));
//! # let _ = routes;
//! ```
//!
//! Give them to [`crate::App::api_routes`]. Path, query and body types derive
//! [`schemars::JsonSchema`], with `serde`'s attributes respected; doc comments on the types and
//! their fields become descriptions. Add `schemars = "1"` to the project's `Cargo.toml` for
//! the derive (or write `#[schemars(crate = "cadmus::schemars")]` on each type). A handler that takes [`crate::CurrentUser`] is documented as
//! needing a login, one that takes `Option<CurrentUser>` as taking one if sent, and the
//! others as public.
//!
//! Every argument implements [`ApiInput`] and the return type [`ApiOutput`]. Cadmus
//! implements them for axum's extractors and responses and its own; for an extractor or a
//! response of yours, implement them (an empty `impl` is enough, and says nothing). A handler
//! returning `impl IntoResponse` cannot be documented: name the type instead, or add the
//! route with [`crate::App::routes`].

use std::collections::BTreeSet;
use std::convert::Infallible;

use axum::Router;
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use schemars::generate::{SchemaGenerator, SchemaSettings};
use schemars::{JsonSchema, Schema};
use serde_json::{Map, Value, json};

use crate::error::AdminError;

/// How an operation is protected, from its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Login {
    /// Anyone may call it.
    #[default]
    None,
    /// It reads the caller if one logged in.
    Optional,
    /// It refuses callers who did not log in.
    Required,
}

/// One operation being described: what [`ApiInput`] and [`ApiOutput`] add to.
pub struct OperationDoc<'a> {
    generator: &'a mut SchemaGenerator,
    path: &'a str,
    parameters: Vec<Value>,
    body: Option<Value>,
    responses: Map<String, Value>,
    login: Login,
}

impl OperationDoc<'_> {
    /// The schema of `T`: a reference to `#/components/schemas/<name>` for a named type,
    /// or the schema itself.
    pub fn schema<T: JsonSchema>(&mut self) -> Value {
        let mut schema = self.generator.subschema_for::<T>();
        for transform in self.generator.transforms_mut() {
            transform.transform(&mut schema);
        }
        schema.to_value()
    }

    /// The schema of `T` with a reference followed, to read its properties.
    fn inline_schema<T: JsonSchema>(&mut self) -> Value {
        let schema = self.schema::<T>();
        let target = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/components/schemas/"))
            .map(str::to_owned);
        match target {
            Some(name) => {
                let mut found = Schema::try_from(
                    self.generator
                        .definitions()
                        .get(&name)
                        .cloned()
                        .unwrap_or(Value::Bool(true)),
                )
                .unwrap_or_default();
                for transform in self.generator.transforms_mut() {
                    transform.transform(&mut found);
                }
                found.to_value()
            }
            None => schema,
        }
    }

    /// The names in the route's path, such as `id` in `/quotes/{id}`, in order.
    #[must_use]
    pub fn path_names(&self) -> Vec<String> {
        path_names(self.path)
    }

    /// Adds a parameter: `location` is `path`, `query`, `header` or `cookie`.
    pub fn parameter(&mut self, location: &str, name: &str, required: bool, schema: Value) {
        let mut parameter = json!({
            "name": name,
            "in": location,
            "required": required || location == "path",
            "schema": schema,
        });
        if let Some(description) = parameter["schema"]
            .get("description")
            .and_then(Value::as_str)
        {
            parameter["description"] = json!(description);
        }
        self.parameters
            .retain(|p| !(p["name"] == name && p["in"] == location));
        self.parameters.push(parameter);
    }

    /// Adds the properties of an object schema as parameters at `location`.
    fn object_parameters(&mut self, location: &str, schema: &Value) -> bool {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return false;
        };
        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for (name, property) in properties.clone() {
            self.parameter(location, &name, required.contains(name.as_str()), property);
        }
        true
    }

    /// Says what the request's body holds, as `content_type`.
    pub fn body(&mut self, content_type: &str, schema: Value) {
        self.body = Some(json!({
            "required": true,
            "content": { content_type: { "schema": schema } },
        }));
    }

    /// Adds an answer: `status` is a code such as `200`, a range such as `4XX`, or `default`;
    /// `content` its content type and schema, if it has a body.
    pub fn response(&mut self, status: &str, description: &str, content: Option<(&str, Value)>) {
        let mut response = json!({ "description": description });
        if let Some((content_type, schema)) = content {
            response["content"] = json!({ content_type: { "schema": schema } });
        }
        self.responses.insert(status.to_owned(), response);
    }

    /// Notes that the operation refuses callers who did not log in.
    pub fn needs_login(&mut self) {
        self.login = Login::Required;
    }

    /// Notes that the operation reads the caller if one logged in.
    pub fn takes_login(&mut self) {
        if self.login == Login::None {
            self.login = Login::Optional;
        }
    }

    /// Takes the answers of an output, for wrappers such as [`Created`] to move them.
    fn take_responses(&mut self) -> Map<String, Value> {
        std::mem::take(&mut self.responses)
    }
}

/// An argument of a documented handler: says what it takes from the request.
pub trait ApiInput {
    /// Adds to `doc` what it takes. The default adds nothing.
    fn describe(doc: &mut OperationDoc<'_>) {
        let _ = doc;
    }
}

/// What a documented handler returns: says what it answers with.
pub trait ApiOutput {
    /// Adds to `doc` the answers. The default says only that there is one.
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response("default", "The answer", None);
    }
}

// ---- inputs --------------------------------------------------------------------------------

impl<T: JsonSchema> ApiInput for axum::extract::Path<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let schema = doc.inline_schema::<T>();
        if doc.object_parameters("path", &schema) {
            return;
        }
        let names = doc.path_names();
        // A tuple, for several values in order, or one value.
        let items: Vec<Value> = match schema.get("items") {
            Some(Value::Array(items)) => items.clone(),
            _ => match schema.get("prefixItems") {
                Some(Value::Array(items)) => items.clone(),
                _ => vec![schema],
            },
        };
        for (name, item) in names.iter().zip(items) {
            doc.parameter("path", name, true, item);
        }
    }
}

impl<T: JsonSchema> ApiInput for axum::extract::Query<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let schema = doc.inline_schema::<T>();
        doc.object_parameters("query", &schema);
    }
}

impl<T: JsonSchema> ApiInput for axum::Json<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let schema = doc.schema::<T>();
        doc.body("application/json", schema);
    }
}

impl<T: JsonSchema> ApiInput for axum::Form<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let schema = doc.schema::<T>();
        doc.body("application/x-www-form-urlencoded", schema);
    }
}

impl ApiInput for axum::extract::Multipart {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.body("multipart/form-data", json!({ "type": "object" }));
    }
}

impl ApiInput for crate::CurrentUser {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.needs_login();
    }
}

impl ApiInput for Option<crate::CurrentUser> {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.takes_login();
    }
}

impl ApiInput for String {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.body("text/plain", json!({ "type": "string" }));
    }
}

impl ApiInput for axum::body::Bytes {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.body(
            "application/octet-stream",
            json!({ "type": "string", "format": "binary" }),
        );
    }
}

impl<S> ApiInput for axum::extract::State<S> {}
impl<T> ApiInput for axum::Extension<T> {}
impl<T> ApiInput for axum::extract::ConnectInfo<T> {}
impl ApiInput for axum::http::HeaderMap {}
impl ApiInput for axum::http::Method {}
impl ApiInput for axum::http::Uri {}
impl ApiInput for axum::http::request::Parts {}
impl ApiInput for axum::extract::Request {}
impl ApiInput for axum::extract::OriginalUri {}
impl ApiInput for axum::extract::MatchedPath {}
impl ApiInput for axum::extract::RawQuery {}
impl ApiInput for crate::RequestId {}
impl ApiInput for crate::FieldCipher {}
impl ApiInput for crate::Logins {}

// ---- outputs -------------------------------------------------------------------------------

/// A `201 Created` answer with this body.
#[derive(Debug, Clone)]
pub struct Created<T>(pub T);

impl<T: IntoResponse> IntoResponse for Created<T> {
    fn into_response(self) -> Response {
        (StatusCode::CREATED, self.0).into_response()
    }
}

impl<T: ApiOutput> ApiOutput for Created<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let before = doc.take_responses();
        T::describe(doc);
        let mut answers = doc.take_responses();
        if let Some(mut ok) = answers.remove("200") {
            ok["description"] = json!("Created");
            answers.insert("201".into(), ok);
        }
        doc.responses = before;
        doc.responses.extend(answers);
    }
}

/// A `204 No Content` answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoContent;

impl IntoResponse for NoContent {
    fn into_response(self) -> Response {
        StatusCode::NO_CONTENT.into_response()
    }
}

impl ApiOutput for NoContent {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response("204", "Done; nothing to answer", None);
    }
}

impl<T: JsonSchema> ApiOutput for axum::Json<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        let schema = doc.schema::<T>();
        doc.response("200", "OK", Some(("application/json", schema)));
    }
}

impl<T> ApiOutput for axum::response::Html<T> {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response(
            "200",
            "A page",
            Some(("text/html", json!({ "type": "string" }))),
        );
    }
}

impl ApiOutput for String {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response(
            "200",
            "OK",
            Some(("text/plain", json!({ "type": "string" }))),
        );
    }
}

impl ApiOutput for &'static str {
    fn describe(doc: &mut OperationDoc<'_>) {
        <String as ApiOutput>::describe(doc);
    }
}

impl ApiOutput for () {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response("200", "Done", None);
    }
}

impl ApiOutput for axum::response::Redirect {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response("3XX", "Elsewhere: see the `Location` header", None);
    }
}

impl ApiOutput for StatusCode {}
impl ApiOutput for Response {}
impl ApiOutput for Infallible {}

impl<T: ApiOutput> ApiOutput for (StatusCode, T) {
    fn describe(doc: &mut OperationDoc<'_>) {
        let before = doc.take_responses();
        T::describe(doc);
        let answers = doc.take_responses();
        doc.responses = before;
        // The status is only known when it is answered.
        for (status, mut answer) in answers {
            let status = if status == "200" {
                answer["description"] = json!("The answer");
                "default".to_owned()
            } else {
                status
            };
            doc.responses.insert(status, answer);
        }
    }
}

impl<T: ApiOutput, E: ApiOutput> ApiOutput for Result<T, E> {
    fn describe(doc: &mut OperationDoc<'_>) {
        T::describe(doc);
        E::describe(doc);
    }
}

impl ApiOutput for crate::ApiError {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response(
            "4XX",
            "Refused: see `error.code` (`invalid_field`, `not_found`, `forbidden`, ...)",
            Some((
                "application/json",
                json!({ "$ref": "#/components/schemas/Error" }),
            )),
        );
    }
}

impl ApiOutput for crate::LoginOutcome {
    fn describe(doc: &mut OperationDoc<'_>) {
        doc.response(
            "200",
            "Logged in",
            Some((
                "application/json",
                json!({ "$ref": "#/components/schemas/Token" }),
            )),
        );
    }
}

// ---- handlers ------------------------------------------------------------------------------

/// A handler whose arguments and answer can be described. Implemented for every function
/// whose arguments implement [`ApiInput`] and whose answer implements [`ApiOutput`].
pub trait DocumentedHandler<M>: Clone + Send + Sync + 'static {
    /// Adds what the handler takes and answers with to `doc`.
    fn describe(doc: &mut OperationDoc<'_>);
}

macro_rules! documented {
    ($($arg:ident),*) => {
        impl<F, Fut, R, $($arg,)*> DocumentedHandler<fn($($arg,)*) -> R> for F
        where
            F: FnOnce($($arg,)*) -> Fut + Clone + Send + Sync + 'static,
            Fut: std::future::Future<Output = R>,
            R: ApiOutput,
            $($arg: ApiInput,)*
        {
            fn describe(doc: &mut OperationDoc<'_>) {
                $(<$arg as ApiInput>::describe(doc);)*
                R::describe(doc);
            }
        }
    };
}

documented!();
documented!(T1);
documented!(T1, T2);
documented!(T1, T2, T3);
documented!(T1, T2, T3, T4);
documented!(T1, T2, T3, T4, T5);
documented!(T1, T2, T3, T4, T5, T6);
documented!(T1, T2, T3, T4, T5, T6, T7);
documented!(T1, T2, T3, T4, T5, T6, T7, T8);
documented!(T1, T2, T3, T4, T5, T6, T7, T8, T9);
documented!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10);
documented!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11);
documented!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12);

type Describe = fn(&mut OperationDoc<'_>);

/// What is known of one operation before the document is built.
#[derive(Clone)]
struct Operation {
    method: Method,
    describe: Describe,
    /// The handler's function name, such as `show_quote`, if it has one.
    name: Option<String>,
    summary: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
    deprecated: bool,
}

/// The function name in a handler's type name: `show_quote` in `app::quotes::show_quote`.
fn handler_name<H>() -> Option<String> {
    let full = std::any::type_name::<H>();
    let last = full.rsplit("::").next()?;
    let valid = !last.is_empty()
        && !full.contains("{{closure}}")
        && last.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| last.to_owned())
}

/// The methods of one path, each with its handler: built with [`get`], [`post`], [`put`],
/// [`patch`] or [`delete`], then their methods of the same names for the others.
///
/// [`ApiMethod::summary`], [`ApiMethod::description`], [`ApiMethod::tag`] and
/// [`ApiMethod::deprecated`] describe the method added last.
pub struct ApiMethod<S = ()> {
    router: MethodRouter<S>,
    operations: Vec<Operation>,
}

impl<S> std::fmt::Debug for ApiMethod<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let methods: Vec<&Method> = self.operations.iter().map(|o| &o.method).collect();
        f.debug_struct("ApiMethod")
            .field("methods", &methods)
            .finish_non_exhaustive()
    }
}

macro_rules! method {
    ($name:ident, $method:ident, $doc:literal) => {
        #[doc = $doc]
        pub fn $name<H, T, M, S>(handler: H) -> ApiMethod<S>
        where
            H: Handler<T, S> + DocumentedHandler<M>,
            T: 'static,
            S: Clone + Send + Sync + 'static,
        {
            ApiMethod {
                router: MethodRouter::new(),
                operations: Vec::new(),
            }
            .$name(handler)
        }
    };
}

method!(
    get,
    GET,
    "A route answering `GET` with `handler`, documented."
);
method!(
    post,
    POST,
    "A route answering `POST` with `handler`, documented."
);
method!(
    put,
    PUT,
    "A route answering `PUT` with `handler`, documented."
);
method!(
    patch,
    PATCH,
    "A route answering `PATCH` with `handler`, documented."
);
method!(
    delete,
    DELETE,
    "A route answering `DELETE` with `handler`, documented."
);

macro_rules! chained {
    ($name:ident, $method:ident, $doc:literal) => {
        #[doc = $doc]
        #[must_use]
        pub fn $name<H, T, M>(mut self, handler: H) -> Self
        where
            H: Handler<T, S> + DocumentedHandler<M>,
            T: 'static,
        {
            self.operations.push(Operation {
                method: Method::$method,
                describe: <H as DocumentedHandler<M>>::describe,
                name: handler_name::<H>(),
                summary: None,
                description: None,
                tags: Vec::new(),
                deprecated: false,
            });
            self.router = self.router.$name(handler);
            self
        }
    };
}

impl<S> ApiMethod<S>
where
    S: Clone + Send + Sync + 'static,
{
    chained!(get, GET, "Also answers `GET` with `handler`.");
    chained!(post, POST, "Also answers `POST` with `handler`.");
    chained!(put, PUT, "Also answers `PUT` with `handler`.");
    chained!(patch, PATCH, "Also answers `PATCH` with `handler`.");
    chained!(delete, DELETE, "Also answers `DELETE` with `handler`.");

    fn last(&mut self) -> Option<&mut Operation> {
        self.operations.last_mut()
    }

    /// A one-line summary of the method added last (by default its function's name, as
    /// "Show quote" for `show_quote`).
    #[must_use]
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        if let Some(op) = self.last() {
            op.summary = Some(summary.into());
        }
        self
    }

    /// A longer description of the method added last; Markdown.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        if let Some(op) = self.last() {
            op.description = Some(description.into());
        }
        self
    }

    /// A heading to list the method added last under, besides those of its [`ApiRoutes`].
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        if let Some(op) = self.last() {
            op.tags.push(tag.into());
        }
        self
    }

    /// Runs the methods added so far again when they fail for a moment (a deadlock, a lost
    /// connection), as [`crate::retry::RetryLayer`] does with `retry`: `GET`, `PUT` and
    /// `DELETE` only. For `POST` and `PATCH`, add a [`crate::retry::RetryLayer`] with
    /// [`crate::retry::RetryLayer::any_method`] to the route yourself.
    #[must_use]
    pub fn retry(mut self, retry: crate::retry::Retry) -> Self {
        self.router = self.router.layer(crate::retry::RetryLayer::new(retry));
        self
    }

    /// Keeps the answers of the `GET` added so far for `ttl`, per address and per caller, as
    /// [`crate::cache::CacheLayer::new`] does: who sent each request is checked before the
    /// cache is.
    #[must_use]
    pub fn cached(mut self, ttl: std::time::Duration) -> Self {
        self.router = self.router.layer(crate::cache::CacheLayer::new(ttl));
        self
    }

    /// Keeps the answers of the `GET` added so far for `ttl`, the same for everyone, as
    /// [`crate::cache::CacheLayer::public`] does: for a route that does not depend on who
    /// asks, no login is checked before answering from the cache.
    #[must_use]
    pub fn cached_public(mut self, ttl: std::time::Duration) -> Self {
        self.router = self.router.layer(crate::cache::CacheLayer::public(ttl));
        self
    }

    /// Marks the method added last as on its way out.
    #[must_use]
    pub fn deprecated(mut self) -> Self {
        if let Some(op) = self.last() {
            op.deprecated = true;
        }
        self
    }
}

/// Routes of your own, documented automatically; see the [module](self). Give them to
/// [`crate::App::api_routes`].
pub struct ApiRoutes<S = ()> {
    router: Router<S>,
    paths: Vec<(String, Vec<Operation>)>,
    tags: Vec<String>,
}

impl<S> std::fmt::Debug for ApiRoutes<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let paths: Vec<&str> = self.paths.iter().map(|(p, _)| p.as_str()).collect();
        f.debug_struct("ApiRoutes")
            .field("paths", &paths)
            .field("tags", &self.tags)
            .finish_non_exhaustive()
    }
}

impl<S> Default for ApiRoutes<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<S> ApiRoutes<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// No routes yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            router: Router::new(),
            paths: Vec::new(),
            tags: Vec::new(),
        }
    }

    /// Adds the methods of `path` (axum's syntax: `/quotes/{id}`).
    ///
    /// # Panics
    /// As [`Router::route`] does: for a path that is not one, or added twice.
    #[must_use]
    pub fn route(mut self, path: &str, method: ApiMethod<S>) -> Self {
        self.router = self.router.route(path, method.router);
        match self.paths.iter_mut().find(|(p, _)| p == path) {
            Some((_, operations)) => operations.extend(method.operations),
            None => self.paths.push((path.to_owned(), method.operations)),
        }
        self
    }

    /// Lists every route here under this heading in the documentation (as well as the
    /// methods' own).
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Adds the routes of `other`, keeping their headings.
    #[must_use]
    pub fn merge(mut self, other: ApiRoutes<S>) -> Self {
        self.router = self.router.merge(other.router);
        for (path, mut operations) in other.paths {
            for op in &mut operations {
                op.tags.extend(other.tags.iter().cloned());
            }
            self.paths.push((path, operations));
        }
        self
    }

    /// Runs `layer` around every route here, as [`Router::layer`] does.
    #[must_use]
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<axum::extract::Request> + Clone + Send + Sync + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Response: IntoResponse + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Error: Into<Infallible> + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Future: Send + 'static,
    {
        self.router = self.router.layer(layer);
        self
    }

    /// Gives the handlers the state they take with [`axum::extract::State`].
    #[must_use]
    pub fn with_state<S2>(self, state: S) -> ApiRoutes<S2> {
        ApiRoutes {
            router: self.router.with_state(state),
            paths: self.paths,
            tags: self.tags,
        }
    }
}

impl ApiRoutes<()> {
    /// The routes and their descriptions, for [`crate::App`].
    pub(crate) fn into_parts(self) -> (Router, Documented) {
        let mut paths = self.paths;
        for (_, operations) in &mut paths {
            for op in operations {
                op.tags.extend(self.tags.iter().cloned());
            }
        }
        (self.router, Documented { paths })
    }
}

/// The descriptions of routes of your own, added to the API documentation when it is built.
#[derive(Clone, Default)]
pub(crate) struct Documented {
    paths: Vec<(String, Vec<Operation>)>,
}

impl std::fmt::Debug for Documented {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let paths: Vec<&str> = self.paths.iter().map(|(p, _)| p.as_str()).collect();
        f.debug_struct("Documented").field("paths", &paths).finish()
    }
}

impl Documented {
    pub(crate) fn extend(&mut self, other: Documented) {
        self.paths.extend(other.paths);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// The names in a path, as `id` in `/quotes/{id}` and `rest` in `/files/{*rest}`.
fn path_names(path: &str) -> Vec<String> {
    path.split('{')
        .skip(1)
        .filter_map(|part| part.split_once('}'))
        .map(|(name, _)| name.trim_start_matches('*').to_owned())
        .collect()
}

/// `show_quote` as "Show quote".
fn summary_of(name: &str) -> String {
    crate::resource::humanize(name)
}

/// Adds the operations of `documented` to `document`, with the schemas they use.
///
/// # Errors
/// [`AdminError::Config`] if a type's schema has the name of another schema in the
/// document (such as a model's) but not its content.
pub(crate) fn add_to(document: &mut Value, documented: &Documented) -> Result<(), AdminError> {
    if documented.is_empty() {
        return Ok(());
    }
    let mut generator = SchemaSettings::openapi3()
        .with(|s| s.meta_schema = None)
        .into_generator();
    let mut operation_ids: BTreeSet<String> = BTreeSet::new();
    let mut tags: Vec<String> = Vec::new();
    for (path, operations) in &documented.paths {
        // OpenAPI writes `{*rest}` as `{rest}`.
        let open_path = path.replace("{*", "{");
        for op in operations {
            let mut doc = OperationDoc {
                generator: &mut generator,
                path,
                parameters: Vec::new(),
                body: None,
                responses: Map::new(),
                login: Login::None,
            };
            (op.describe)(&mut doc);
            // Every name in the path is a parameter, described or not.
            for name in path_names(path) {
                if !doc
                    .parameters
                    .iter()
                    .any(|p| p["in"] == "path" && p["name"] == name.as_str())
                {
                    doc.parameter("path", &name, true, json!({ "type": "string" }));
                }
            }
            let OperationDoc {
                parameters,
                body,
                mut responses,
                login,
                ..
            } = doc;
            match login {
                Login::Required => {
                    responses.entry("401").or_insert_with(
                        || json!({ "$ref": "#/components/responses/Unauthorized" }),
                    );
                }
                Login::Optional | Login::None => {}
            }
            if responses.is_empty() {
                responses.insert("default".into(), json!({ "description": "The answer" }));
            }
            let mut operation = json!({ "responses": responses });
            let name = op.name.clone();
            if let Some(summary) = op
                .summary
                .clone()
                .or_else(|| name.as_deref().map(summary_of))
            {
                operation["summary"] = json!(summary);
            }
            if let Some(description) = &op.description {
                operation["description"] = json!(description);
            }
            if let Some(name) = name {
                let mut id = name;
                if !operation_ids.insert(id.clone()) {
                    id = format!("{id}_{}", op.method.as_str().to_ascii_lowercase());
                    operation_ids.insert(id.clone());
                }
                operation["operationId"] = json!(id);
            }
            let mut op_tags = op.tags.clone();
            op_tags.dedup();
            if !op_tags.is_empty() {
                for tag in &op_tags {
                    if !tags.contains(tag) {
                        tags.push(tag.clone());
                    }
                }
                operation["tags"] = json!(op_tags);
            }
            if !parameters.is_empty() {
                operation["parameters"] = Value::Array(parameters);
            }
            if let Some(body) = body {
                operation["requestBody"] = body;
            }
            if op.deprecated {
                operation["deprecated"] = json!(true);
            }
            match login {
                // The document's own security applies.
                Login::Required => {}
                Login::Optional => {
                    let mut options = vec![json!({})];
                    if let Some(all) = document["security"].as_array() {
                        options.extend(all.iter().cloned());
                    }
                    operation["security"] = Value::Array(options);
                }
                Login::None => operation["security"] = json!([]),
            }
            let item = &mut document["paths"][&open_path];
            if !item.is_object() {
                *item = json!({});
            }
            item[op.method.as_str().to_ascii_lowercase()] = operation;
        }
    }
    let definitions = generator.take_definitions(true);
    let schemas = &mut document["components"]["schemas"];
    if !schemas.is_object() {
        *schemas = json!({});
    }
    for (name, schema) in definitions {
        match schemas.get(&name) {
            Some(existing) if existing != &schema => {
                return Err(AdminError::Config(format!(
                    "the API documentation already has a schema named `{name}` (a model's, \
                     or Cadmus's own), unlike your type of that name: rename yours for the \
                     documentation with #[schemars(rename = \"...\")]"
                )));
            }
            Some(_) => {}
            None => {
                schemas[name] = schema;
            }
        }
    }
    if let Some(list) = document["tags"].as_array_mut() {
        for tag in tags {
            if !list.iter().any(|t| t["name"] == tag.as_str()) {
                list.push(json!({ "name": tag }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_path_and_the_function() {
        assert_eq!(path_names("/quotes/{id}/lines/{line}"), ["id", "line"]);
        assert_eq!(path_names("/files/{*rest}"), ["rest"]);
        assert!(path_names("/quotes").is_empty());
        assert_eq!(summary_of("show_quote"), "Show quote");
        async fn show_quote() {}
        assert_eq!(handler_name_of(&show_quote).as_deref(), Some("show_quote"));
        assert_eq!(handler_name_of(&|| async {}), None);
    }

    fn handler_name_of<H>(_: &H) -> Option<String> {
        handler_name::<H>()
    }
}
