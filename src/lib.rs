//! Cadmus: a batteries-included web framework for axum and SeaORM.
//!
//! Register SeaORM entities as models and the crate serves admin pages (list, search,
//! create, edit, delete) and REST endpoints for each one, behind accounts with permissions,
//! and keeps their tables up to date with migrations. A project is configured with one
//! [`Settings`] value (see [`settings`]) and [`App::from_settings`]; the pieces below can also
//! be put together by hand. Look and feel
//! ([`UiSettings`]) and authentication ([`AuthConfig`], [`EnvUserStore`]) can be configured
//! entirely from environment variables.
//!
//! ```ignore
//! let admin = Admin::builder()
//!     .settings(UiSettings::from_env()?)
//!     .auth(AuthConfig::from_env()?, EnvUserStore::from_env()?)
//!     .register(SeaOrmResource::<post::Entity>::new(db.clone()))
//!     .build()?;
//! let app = axum::Router::new().merge(admin.router());
//! ```
//!
//! # Features
//!
//! A project compiles only what it uses. Passwords, two-factor login, API keys, refresh
//! tokens, rate limits, the admin and the REST API are always built in; the rest are Cargo
//! features (`cadmus add <feature>` turns one on in a generated project):
//!
//! | Feature | Brings |
//! |---|---|
//! | `sqlite` (default), `postgres`, `mysql` | the database driver |
//! | `s3`, `azure`, `gcs` | file storage in the cloud |
//! | `google`, `microsoft`, `github`, `facebook`, `oidc` | logging in through that site |
//! | `magic-link` | login links by e-mail |
//! | `smtp` | sending e-mail over SMTP (otherwise messages go to the log) |
//! | `redis` | a cache, request limit counters and login attempt counts in Redis |

// No `unsafe` anywhere, and none may creep in.
#![forbid(unsafe_code)]

mod access;
mod account_api;
mod accounts;
mod acting;
mod actions;
mod api;
mod app;
pub mod audit;
mod audit_admin;
mod auth;
pub mod cache;
mod client_spans;
mod clock;
mod columns;
mod connections;
mod cors;
mod data_admin;
mod docs;
mod dump;
mod encryption;
mod error;
mod handlers;
mod health;
mod home;
mod html;
#[cfg(any(
    feature = "oauth",
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
mod https;
mod impersonation;
mod inspect;
mod jobs;
mod jobs_admin;
mod limit;
mod login;
mod login_api;
mod login_log;
mod login_store;
mod mail;
mod mail_templates;
pub mod metrics;
pub mod migrations;
mod oauth;
mod pages;
mod passwords;
mod policy;
mod rate_limit;
#[cfg(feature = "redis")]
mod redis_store;
mod request_id;
mod resource;
pub mod retry;
pub mod routing;
mod seaorm;
mod server;
mod sessions;
pub mod settings;
mod signup_rules;
mod storage;
mod tables;
pub mod tasks;
mod tasks_admin;
#[cfg(feature = "otel")]
mod telemetry;
mod uploads;
mod used;
mod users;

use std::sync::Arc;

pub use access::{Access, Action};
pub use acting::{Actor, Via, act_as, acting_user};
pub use actions::{ActionContext, ActionField, ActionOutcome, ModelAction};
pub use app::{App, CommandContext};
pub use audit::AuditEntry;
pub use auth::{
    AdminUser, ApiKeyOwner, AuthConfig, AuthRequest, Authenticated, CurrentUser, EnvUserStore,
    UserStore, hash_password, hash_password_async, totp_uri, verify_totp,
};
#[cfg(feature = "redis")]
pub use cache::RedisCache;
pub use cache::{Cache, CacheStore, MemoryCache};
pub use columns::{ListColumn, ListFilter};
pub use cors::Cors;
pub use docs::{DocsConfig, DocsRefresh, DocsViewer};
pub use encryption::FieldCipher;
pub use error::{AdminError, ApiError, ApiResult, ErrorFormat, ErrorReply};
pub use home::HomeConfig;
pub use html::clean_html;
pub use impersonation::Impersonation;
pub use jobs::{Job, JobContext, run as job_run, schedule as job_schedule};
pub use login_api::{LoginOutcome, Logins, TokenPair};
pub use login_store::{DatabaseLoginStore, LoginAttemptStore};
#[cfg(any(
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
pub use mail::HttpMailer;
#[cfg(feature = "smtp")]
pub use mail::SmtpMailer;
pub use mail::{Email, LogMailer, Mailer};
pub use mail_templates::{EmailTemplates, Mail};
pub use pages::{AdminPage, Chart, PageContent, PageForm, PageRequest, Stat, Table};
pub use policy::Policy;
pub use rate_limit::{
    Decision, MemoryStore, ParseRateError, Rate, RateKey, RateLimit, RateLimitService,
    RateLimitStore, RateRequest, RateRule, StoreDown,
};
#[cfg(feature = "redis")]
pub use redis_store::{RedisLoginStore, RedisRateLimitStore};
pub use request_id::RequestId;
pub use resource::{
    Field, FieldKind, Filter, FilterOp, Inline, Input, LinkField, ListQuery, Loaded, ModelOptions,
    Page, Reference, Resource, Row, WriteMode,
};
pub use retry::{Retry, Verdict};
/// The `schemars` this crate documents your own routes' types with (see [`routing`]).
pub use schemars;
pub use seaorm::{SeaOrmResource, invalid};
pub use settings::{NavLink, Settings, Theme, UiSettings};
pub use storage::{Sink, Storage};
pub use tables::set_table_prefix;
pub use tasks::{Task, TaskContext};
pub use uploads::{Progress, Uploads, file, session};
pub use users::{
    DbUserStore, change_password, create_superuser, disable_totp, enable_totp, group, identity,
    new_api_key, new_recovery_codes, promote, set_email, user,
};

/// Template names and their built-in sources.
const TEMPLATES: [(&str, &str); 27] = [
    ("base.html", include_str!("../templates/base.html")),
    ("login.html", include_str!("../templates/login.html")),
    ("index.html", include_str!("../templates/index.html")),
    ("list.html", include_str!("../templates/list.html")),
    ("form.html", include_str!("../templates/form.html")),
    ("action.html", include_str!("../templates/action.html")),
    (
        "action_result.html",
        include_str!("../templates/action_result.html"),
    ),
    ("page.html", include_str!("../templates/page.html")),
    ("blocks.html", include_str!("../templates/blocks.html")),
    ("error.html", include_str!("../templates/error.html")),
    ("home.html", include_str!("../templates/home.html")),
    (
        "permissions.html",
        include_str!("../templates/permissions.html"),
    ),
    (
        "accounts_list.html",
        include_str!("../templates/accounts_list.html"),
    ),
    ("api_keys.html", include_str!("../templates/api_keys.html")),
    ("jobs.html", include_str!("../templates/jobs.html")),
    ("tasks.html", include_str!("../templates/tasks.html")),
    ("data.html", include_str!("../templates/data.html")),
    ("signup.html", include_str!("../templates/signup.html")),
    ("job.html", include_str!("../templates/job.html")),
    ("audit.html", include_str!("../templates/audit.html")),
    (
        "user_form.html",
        include_str!("../templates/user_form.html"),
    ),
    ("password.html", include_str!("../templates/password.html")),
    (
        "group_form.html",
        include_str!("../templates/group_form.html"),
    ),
    (
        "two_factor.html",
        include_str!("../templates/two_factor.html"),
    ),
    (
        "docs_swagger.html",
        include_str!("../templates/docs_swagger.html"),
    ),
    (
        "docs_redoc.html",
        include_str!("../templates/docs_redoc.html"),
    ),
    (
        "docs_scalar.html",
        include_str!("../templates/docs_scalar.html"),
    ),
];

/// URL segments the admin uses itself; a model cannot take these as its slug.
const RESERVED_SLUGS: [&str; 11] = [
    "api",
    "auth",
    "docs",
    "files",
    "login",
    "logout",
    "openapi.json",
    "password",
    "redoc",
    "static",
    "uploads",
];

pub(crate) struct AdminState {
    pub(crate) base: String,
    pub(crate) api_base: String,
    pub(crate) settings: UiSettings,
    pub(crate) auth: AuthConfig,
    pub(crate) limiter: limit::LoginLimiter,
    pub(crate) users: Arc<dyn UserStore>,
    pub(crate) resources: Vec<Arc<dyn Resource>>,
    pub(crate) uploads: Option<Uploads>,
    /// Where the built-in account tables live; `None` when accounts come from elsewhere.
    pub(crate) accounts: Option<sea_orm::DatabaseConnection>,
    /// The API documentation, unless it is turned off.
    pub(crate) docs: Option<docs::Docs>,
    /// More documents, each of part of the API, with pages of their own (`App::docs_at`).
    pub(crate) more_docs: Vec<docs::Docs>,
    /// Whether staff may sign in as other accounts, and how (`App::impersonation`).
    pub(crate) impersonation: Option<impersonation::Impersonation>,
    pub(crate) templates: minijinja::Environment<'static>,
    /// Sends login links and password resets.
    pub(crate) mailer: Arc<dyn mail::Mailer>,
    /// The app's e-mail templates, for [`Mail`] in routes of the app's own.
    pub(crate) email_templates: Arc<mail_templates::EmailTemplates>,
    /// Request rate limits.
    pub(crate) rate_limits: rate_limit::RateLimits,
    /// The shape of JSON errors, if not the built-in one.
    pub(crate) error_format: Option<error::ErrorFormat>,
    /// The app's own authentication, tried before the built-in one.
    pub(crate) authenticate: Option<auth::AuthenticateFn>,
    /// Authenticator codes used here, so each works once whatever the user store.
    pub(crate) used_steps: used::UsedSteps,
    /// Logins logged out here, refused until their tokens expire.
    pub(crate) ended_logins: used::EndedLogins,
    /// The project's jobs, for the admin's Jobs page; `None` when it has none.
    pub(crate) jobs: Option<jobs::Jobs>,
    /// The project's permission policy, if any.
    pub(crate) policy: Option<policy::Shared>,
    /// Where the audit log is read from; `None` when it is off.
    pub(crate) audit: Option<sea_orm::DatabaseConnection>,
    /// The project's database, when the Data page is on.
    pub(crate) data: Option<sea_orm::DatabaseConnection>,
    /// The keys of encrypted fields, for [`FieldCipher`] in routes of the app's own.
    pub(crate) cipher: encryption::Shared,
    /// The project's own admin pages.
    pub(crate) pages: Vec<pages::AdminPage>,
    /// What the admin's home page shows above the models, if anything.
    pub(crate) dashboard: Option<pages::PageFn>,
}

impl AdminState {
    /// An account's permissions with writes to read-only models taken away.
    pub(crate) fn restrict(&self, mut access: Access) -> Access {
        for resource in &self.resources {
            if resource.options().read_only {
                access.withhold_writes(resource.slug());
            }
        }
        access
    }

    /// A model the REST API serves: like [`AdminState::resource`], but `404` for one kept out
    /// of the API with `ModelOptions::api(false)`.
    pub(crate) fn api_resource(&self, slug: &str) -> Result<&Arc<dyn Resource>, AdminError> {
        self.resource(slug)
            .ok()
            .filter(|r| !r.options().no_api)
            .ok_or_else(|| AdminError::NotFound(format!("model `{slug}`")))
    }

    pub(crate) fn resource(&self, slug: &str) -> Result<&Arc<dyn Resource>, AdminError> {
        self.resources
            .iter()
            .find(|r| r.slug() == slug)
            .ok_or_else(|| AdminError::NotFound(format!("model `{slug}`")))
    }
}

/// A configured admin panel. Create with [`Admin::builder`], mount with [`Admin::router`].
#[derive(Clone)]
pub struct Admin {
    pub(crate) state: Arc<AdminState>,
}

impl Admin {
    /// Starts building an admin.
    #[must_use]
    pub fn builder() -> AdminBuilder {
        AdminBuilder::default()
    }

    /// Routes for the panel, already prefixed with the base path; `merge` it into your app.
    ///
    /// Errors from these routes are JSON under the API path and pages under the admin path.
    /// To get the same for routes of your own, and to turn panics into `500`s, pass the
    /// merged router through [`Admin::handle_errors`].
    pub fn router(&self) -> axum::Router {
        self.handle_errors(self.routes())
    }

    /// Lets the handlers in `router`, routes of your own, take [`CurrentUser`] to find out
    /// who sent a request. [`App::routes`] does this for you.
    pub fn identify(&self, router: axum::Router) -> axum::Router {
        router.layer(axum::Extension(auth::Identify(Arc::clone(&self.state))))
    }

    /// Adds the central error handling to `router`: panics become `500`s, and error
    /// responses (including unknown URLs, wrong methods and what extractors such as `Json`
    /// refuse in plain text) are JSON under the API path and
    /// pages under the admin path. Responses outside both paths are left alone.
    pub fn handle_errors(&self, router: axum::Router) -> axum::Router {
        router.layer(axum::middleware::from_fn_with_state(
            Arc::clone(&self.state),
            error::middleware,
        ))
    }

    pub(crate) fn routes(&self) -> axum::Router {
        let router = self.page_routes();
        match self.upload_routes() {
            Some(uploads) => router.merge(uploads),
            None => router,
        }
    }

    /// The OpenAPI description of the REST API, as served at `openapi.json`; `None` if the
    /// documentation is turned off.
    #[must_use]
    pub fn openapi(&self) -> Option<&serde_json::Value> {
        self.state.docs.as_ref().map(docs::Docs::document)
    }

    /// Everything except file transfers: requests that should be answered quickly.
    pub(crate) fn page_routes(&self) -> axum::Router {
        let router = self.page_routes_inner();
        if self.state.audit.is_some() {
            // Login entries carry the client's address.
            router.layer(axum::middleware::from_fn_with_state(
                Arc::clone(&self.state),
                login_log::remember_client,
            ))
        } else {
            router
        }
    }

    fn page_routes_inner(&self) -> axum::Router {
        let mut router =
            handlers::router(Arc::clone(&self.state)).merge(api::router(Arc::clone(&self.state)));
        if self.state.docs.is_some() || !self.state.more_docs.is_empty() {
            router = router.merge(docs::router(Arc::clone(&self.state)));
        }
        #[cfg(feature = "oauth")]
        if !self.state.auth.methods.providers.is_empty() {
            router = router.merge(oauth::router(Arc::clone(&self.state)));
        }
        router = router.merge(login::router(Arc::clone(&self.state)));
        if let Some(jobs) = &self.state.jobs {
            if !jobs.list.is_empty() {
                router = router.merge(jobs_admin::router(Arc::clone(&self.state)));
            }
            if !jobs.tasks.list.is_empty() {
                router = router.merge(tasks_admin::router(Arc::clone(&self.state)));
            }
        }
        if self.state.audit.is_some() {
            router = router.merge(audit_admin::router(Arc::clone(&self.state)));
        }
        if self.state.data.is_some() {
            router = router.merge(data_admin::router(Arc::clone(&self.state)));
        }
        if !self.state.pages.is_empty() {
            router = router.merge(handlers::pages::router(Arc::clone(&self.state)));
        }
        if self.state.accounts.is_some() {
            if self.state.impersonation.is_some() {
                router = router.merge(impersonation::router(Arc::clone(&self.state)));
            }
            router
                .merge(accounts::router(Arc::clone(&self.state)))
                .merge(signup_rules::router(Arc::clone(&self.state)))
        } else {
            router
        }
    }

    /// File uploads and downloads, which take as long as the files are big.
    pub(crate) fn upload_routes(&self) -> Option<axum::Router> {
        let service = self.state.uploads.as_ref()?;
        Some(uploads::router(Arc::clone(&self.state), service))
    }
}

/// Builder for [`Admin`].
#[derive(Default)]
pub struct AdminBuilder {
    base: Option<String>,
    api_base: Option<String>,
    uploads: Option<Uploads>,
    accounts: Option<sea_orm::DatabaseConnection>,
    docs: DocsConfig,
    more_docs: Vec<(String, DocsConfig)>,
    impersonation: Option<impersonation::Impersonation>,
    /// The project's own documented routes, for the documentation.
    documented: routing::Documented,
    settings: UiSettings,
    auth: Option<(AuthConfig, Arc<dyn UserStore>)>,
    resources: Vec<Arc<dyn Resource>>,
    mailer: Option<Arc<dyn Mailer>>,
    email_templates: Arc<mail_templates::EmailTemplates>,
    rate_limits: Option<rate_limit::RateLimits>,
    /// Where login attempts are counted, and what to do while it fails.
    login_store: Option<(Arc<dyn LoginAttemptStore>, StoreDown)>,
    error_format: Option<error::ErrorFormat>,
    authenticate: Option<auth::AuthenticateFn>,
    jobs: Option<jobs::Jobs>,
    policy: Option<policy::Shared>,
    audit: Option<sea_orm::DatabaseConnection>,
    data: Option<sea_orm::DatabaseConnection>,
    /// The app's encryption keys, as [`App`] shares them with its models.
    cipher: Option<encryption::Shared>,
    pages: Vec<pages::AdminPage>,
    dashboard: Option<pages::PageFn>,
}

impl AdminBuilder {
    /// Lets staff sign in as other accounts; see [`crate::App::impersonation`].
    #[must_use]
    pub fn impersonation(mut self, impersonation: Impersonation) -> Self {
        self.impersonation = Some(impersonation);
        self
    }

    /// Adds a page of the project's own; see [`crate::App::admin_page`].
    #[must_use]
    pub fn page(mut self, page: AdminPage) -> Self {
        self.pages.push(page);
        self
    }

    /// What the home page shows above the models; see [`crate::App::dashboard`].
    #[must_use]
    pub fn dashboard<F, Fut>(mut self, dashboard: F) -> Self
    where
        F: Fn(PageRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<PageContent, AdminError>> + Send + 'static,
    {
        self.dashboard = Some(Arc::new(move |req| Box::pin(dashboard(req))));
        self
    }

    pub(crate) fn pages_shared(
        mut self,
        pages: Vec<AdminPage>,
        dashboard: Option<pages::PageFn>,
    ) -> Self {
        self.pages = pages;
        self.dashboard = dashboard;
        self
    }

    /// The app's encryption keys, as [`App`] shares them with its models.
    pub(crate) fn cipher(mut self, cipher: encryption::Shared) -> Self {
        self.cipher = Some(cipher);
        self
    }

    /// Where the audit log is read from, if it is on, as [`App`] sets it.
    pub(crate) fn audit(mut self, db: Option<sea_orm::DatabaseConnection>) -> Self {
        self.audit = db;
        self
    }

    /// The project's own documented routes, as [`App::api_routes`] collects them.
    pub(crate) fn documented(mut self, documented: routing::Documented) -> Self {
        self.documented = documented;
        self
    }

    /// The database the Data page loads records into, if it is on, as [`App`] sets it.
    pub(crate) fn data(mut self, db: Option<sea_orm::DatabaseConnection>) -> Self {
        self.data = db;
        self
    }

    /// The project's jobs, as [`App`] registers them.
    pub(crate) fn policy(mut self, policy: Option<Arc<dyn Policy>>) -> Self {
        self.policy = policy.map(policy::Shared);
        self
    }

    pub(crate) fn jobs(mut self, jobs: Option<jobs::Jobs>) -> Self {
        self.jobs = jobs;
        self
    }

    pub(crate) fn authenticate_shared(
        mut self,
        authenticate: Option<auth::AuthenticateFn>,
    ) -> Self {
        self.authenticate = authenticate;
        self
    }

    /// The shape of JSON errors; see [`crate::App::error_format`].
    #[must_use]
    pub fn error_format(
        mut self,
        format: impl Fn(&ErrorReply<'_>) -> serde_json::Value + Send + Sync + 'static,
    ) -> Self {
        self.error_format = Some(Arc::new(format));
        self
    }

    pub(crate) fn error_format_shared(mut self, format: Option<error::ErrorFormat>) -> Self {
        self.error_format = format;
        self
    }

    /// The request rate limits, as [`App`] configures them.
    pub(crate) fn rate_limits(mut self, limits: rate_limit::RateLimits) -> Self {
        self.rate_limits = Some(limits);
        self
    }

    /// Where login attempts are counted, as [`App`] configures it.
    pub(crate) fn login_store(
        mut self,
        store: Option<Arc<dyn LoginAttemptStore>>,
        then: StoreDown,
    ) -> Self {
        self.login_store = store.map(|store| (store, then));
        self
    }

    /// URL prefix for the panel (default `/admin`).
    #[must_use]
    pub fn base_path(mut self, base: impl Into<String>) -> Self {
        self.base = Some(base.into());
        self
    }

    /// Enables file uploads and downloads under the API base path.
    #[must_use]
    pub fn uploads(mut self, uploads: Uploads) -> Self {
        self.uploads = Some(uploads);
        self
    }

    /// Adds the Users and Groups pages, for superusers to manage the built-in accounts in
    /// `db`. Use it together with [`DbUserStore`] over the same database.
    #[must_use]
    pub fn accounts(mut self, db: sea_orm::DatabaseConnection) -> Self {
        self.accounts = Some(db);
        self
    }

    /// Sends login links and password resets (by default they are written to the log).
    #[must_use]
    pub fn mailer(mut self, mailer: impl Mailer + 'static) -> Self {
        self.mailer = Some(Arc::new(mailer));
        self
    }

    pub(crate) fn mailer_shared(mut self, mailer: Option<Arc<dyn Mailer>>) -> Self {
        self.mailer = mailer;
        self
    }

    pub(crate) fn email_templates(
        mut self,
        templates: Arc<mail_templates::EmailTemplates>,
    ) -> Self {
        self.email_templates = templates;
        self
    }

    /// Settings for the API documentation (on and open to everyone by default).
    #[must_use]
    pub fn docs(mut self, docs: DocsConfig) -> Self {
        self.docs = docs;
        self
    }

    /// Another document of the API, of the paths `docs` names with [`DocsConfig::paths`],
    /// with its pages at `{mount}/docs`, `{mount}/redoc` and `{mount}/openapi.json`.
    #[must_use]
    pub fn docs_at(mut self, mount: impl Into<String>, docs: DocsConfig) -> Self {
        self.more_docs.push((mount.into(), docs));
        self
    }

    /// URL prefix for the REST API (default `/api`).
    #[must_use]
    pub fn api_base_path(mut self, base: impl Into<String>) -> Self {
        self.api_base = Some(base.into());
        self
    }

    pub(crate) fn register_shared(mut self, resource: Arc<dyn Resource>) -> Self {
        self.resources.push(resource);
        self
    }

    pub(crate) fn auth_shared(mut self, config: AuthConfig, users: Arc<dyn UserStore>) -> Self {
        self.auth = Some((config, users));
        self
    }

    /// Look-and-feel settings.
    #[must_use]
    pub fn settings(mut self, settings: UiSettings) -> Self {
        self.settings = settings;
        self
    }

    /// Authentication settings and the account store. Required: there is no unauthenticated mode.
    #[must_use]
    pub fn auth(mut self, config: AuthConfig, users: impl UserStore + 'static) -> Self {
        self.auth = Some((config, Arc::new(users)));
        self
    }

    /// Adds a model to the panel.
    #[must_use]
    pub fn register(mut self, resource: impl Resource + 'static) -> Self {
        self.resources.push(Arc::new(resource));
        self
    }

    /// Validates the configuration and compiles the templates.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if auth is missing, the base path is malformed, a model
    /// slug is reserved or duplicated, or a template override cannot be read; and
    /// [`AdminError::Template`] if a template does not parse.
    pub fn build(self) -> Result<Admin, AdminError> {
        let (auth, users) = self.auth.ok_or_else(|| {
            AdminError::Config(
                "call .auth(...): the admin cannot be served without authentication".into(),
            )
        })?;

        if (!auth.methods.providers.is_empty() || auth.methods.magic_link)
            && self.accounts.is_none()
        {
            return Err(AdminError::Config(
                "auth.methods: logging in through other sites or by e-mail uses the built-in \
                 accounts, which a custom UserStore replaces"
                    .into(),
            ));
        }

        let base = base_path(self.base, "/admin")?;
        let api_base = base_path(self.api_base, "/api")?;
        if base == api_base {
            return Err(AdminError::Config(
                "the admin and API base paths must differ".into(),
            ));
        }

        for (i, resource) in self.resources.iter().enumerate() {
            let slug = resource.slug();
            if RESERVED_SLUGS.contains(&slug) {
                return Err(AdminError::Config(format!(
                    "model slug `{slug}` is reserved"
                )));
            }
            if self.resources[..i].iter().any(|r| r.slug() == slug) {
                return Err(AdminError::Config(format!(
                    "model slug `{slug}` is registered twice"
                )));
            }
            check_actions(resource.as_ref())?;
        }
        handlers::inlines::check(&self.resources)?;
        check_pages(&self.pages, &self.resources)?;
        for resource in &self.resources {
            check_file_fields(resource.as_ref(), self.uploads.is_some())?;
            check_rich_text(resource.as_ref())?;
            check_permissions(resource.as_ref())?;
            check_list_extras(resource.as_ref())?;
            check_write_only_fields(
                resource.as_ref(),
                self.cipher.as_ref().is_some_and(|c| c.get().is_some()),
            )?;
        }

        let mut templates = minijinja::Environment::new();
        for (name, builtin) in TEMPLATES {
            let source = match &self.settings.template_dir {
                Some(dir) if dir.join(name).is_file() => std::fs::read_to_string(dir.join(name))
                    .map_err(|e| {
                        AdminError::Config(format!("cannot read template override {name}: {e}"))
                    })?,
                _ => builtin.to_owned(),
            };
            templates.add_template_owned(name, source)?;
        }

        let docs = self.docs.is_enabled().then(|| {
            docs::Docs::new(
                self.docs,
                &api_base,
                &self.settings,
                &self.resources,
                &auth,
                docs::ApiParts {
                    uploads: self.uploads.is_some(),
                    accounts: self.accounts.is_some(),
                    audit: self.audit.is_some(),
                    impersonation: self.impersonation.is_some(),
                },
                &self.documented,
            )
        });
        let docs = docs.transpose()?;
        let rate_limits = self.rate_limits.unwrap_or_default();
        let docs = docs.map(|docs| {
            if rate_limits.enabled {
                docs.rate_limited()
            } else {
                docs
            }
        });
        let mut more_docs = Vec::new();
        for (mount, config) in self.more_docs {
            let mount = mount.trim_end_matches('/').to_owned();
            let taken = |other: &str| other == mount;
            if !mount.starts_with('/')
                || taken(&api_base)
                || mount == base
                || mount.starts_with(&format!("{base}/"))
                || more_docs.iter().any(|d: &docs::Docs| taken(&d.mount))
            {
                return Err(AdminError::Config(format!(
                    "documentation at `{mount}`: it must start with `/`, be outside the admin, \
                     and not be the API path or another document's"
                )));
            }
            if !config.is_enabled() {
                continue;
            }
            let extra = docs::Docs::new(
                config,
                &api_base,
                &self.settings,
                &self.resources,
                &auth,
                docs::ApiParts {
                    uploads: self.uploads.is_some(),
                    accounts: self.accounts.is_some(),
                    audit: self.audit.is_some(),
                    impersonation: self.impersonation.is_some(),
                },
                &self.documented,
            )?
            .at(&mount);
            more_docs.push(if rate_limits.enabled {
                extra.rate_limited()
            } else {
                extra
            });
        }

        Ok(Admin {
            state: Arc::new(AdminState {
                base,
                api_base,
                settings: self.settings,
                limiter: limit::LoginLimiter::new(auth.login_max_attempts, auth.login_lockout_secs)
                    .with_store(
                        self.login_store
                            .as_ref()
                            .map(|(store, _)| Arc::clone(store)),
                        self.login_store
                            .as_ref()
                            .map_or(StoreDown::Memory, |(_, then)| *then),
                    ),
                auth,
                users,
                resources: self.resources,
                uploads: self.uploads,
                accounts: self.accounts,
                docs,
                more_docs,
                impersonation: self.impersonation,
                templates,
                mailer: self.mailer.unwrap_or_else(|| Arc::new(mail::LogMailer)),
                email_templates: self.email_templates,
                rate_limits,
                error_format: self.error_format,
                authenticate: self.authenticate,
                used_steps: used::UsedSteps::default(),
                ended_logins: used::EndedLogins::default(),
                jobs: self.jobs,
                policy: self.policy,
                audit: self.audit,
                data: self.data,
                cipher: self.cipher.unwrap_or_default(),
                pages: self.pages,
                dashboard: self.dashboard,
            }),
        })
    }
}

/// Checks a model's computed list columns and filters of its own: names that clash with
/// nothing, choices, and real columns to sort by.
fn check_list_extras(resource: &dyn Resource) -> Result<(), AdminError> {
    let slug = resource.slug();
    let options = resource.options();
    let is_name = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && !name.contains("__")
    };
    let taken = |name: &str| {
        resource.fields().iter().any(|f| f.name == name)
            || resource.links().iter().any(|l| l.name == name)
    };
    for (i, column) in options.list_columns.iter().enumerate() {
        let error = |message: String| {
            AdminError::Config(format!(
                "model `{slug}`, list column `{}`: {message}",
                column.name
            ))
        };
        if !is_name(&column.name) {
            return Err(error("names use lowercase letters, digits and `_`".into()));
        }
        if taken(&column.name) {
            return Err(error("the model already has a column of that name".into()));
        }
        if options.list_columns[..i]
            .iter()
            .any(|c| c.name == column.name)
        {
            return Err(error("listed twice".into()));
        }
        if let Some(sort) = &column.sort_by
            && !handlers::sortable(resource).any(|f| &f.name == sort)
        {
            return Err(error(format!(
                "sorts by `{sort}`, which is not a column the list can be ordered by"
            )));
        }
    }
    for (i, filter) in options.custom_filters.iter().enumerate() {
        let error = |message: String| {
            AdminError::Config(format!(
                "model `{slug}`, filter `{}`: {message}",
                filter.name
            ))
        };
        if !is_name(&filter.name) || handlers::LIST_PARAMS.contains(&filter.name.as_str()) {
            return Err(error(format!(
                "names use lowercase letters, digits and `_`, and {} are taken",
                handlers::LIST_PARAMS.join(", ")
            )));
        }
        if taken(&filter.name) {
            return Err(error(
                "the model has a column of that name, which filters already".into(),
            ));
        }
        if options.custom_filters[..i]
            .iter()
            .any(|f| f.name == filter.name)
        {
            return Err(error("listed twice".into()));
        }
        if filter.choices.is_empty() {
            return Err(error("it has no choices".into()));
        }
        for (j, (value, _, _)) in filter.choices.iter().enumerate() {
            if value.is_empty() || filter.choices[..j].iter().any(|(v, _, _)| v == value) {
                return Err(error(format!("choice `{value}` is empty or listed twice")));
            }
        }
    }
    Ok(())
}

/// Checks the project's own pages: names that fit in an address, given once, and
/// permissions the models have.
fn check_pages(pages: &[AdminPage], resources: &[Arc<dyn Resource>]) -> Result<(), AdminError> {
    if !pages.is_empty() && resources.iter().any(|r| r.slug() == "pages") {
        return Err(AdminError::Config(
            "a model's URL name is `pages`, which the admin's own pages need".into(),
        ));
    }
    for (i, page) in pages.iter().enumerate() {
        let error =
            |message: String| AdminError::Config(format!("admin page `{}`: {message}", page.slug));
        let valid = !page.slug.is_empty()
            && page
                .slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
        if !valid {
            return Err(error(
                "names use lowercase letters, digits, `_` and `-`".into(),
            ));
        }
        if pages[..i].iter().any(|other| other.slug == page.slug) {
            return Err(error("listed twice".into()));
        }
        if let Some((model, name)) = &page.permission {
            let resource = resources
                .iter()
                .find(|r| r.slug() == model)
                .ok_or_else(|| error(format!("there is no model `{model}`")))?;
            let known = Action::parse(name).is_some()
                || resource
                    .options()
                    .permissions
                    .iter()
                    .any(|(n, _)| n == name);
            if !known {
                return Err(error(format!(
                    "model `{model}` has no permission `{name}`; add it with \
                     ModelOptions::permission"
                )));
            }
        }
    }
    Ok(())
}

/// Checks a model's bulk actions: distinct names, and columns that exist and can be edited.
fn check_actions(resource: &dyn Resource) -> Result<(), AdminError> {
    let slug = resource.slug();
    let actions = &resource.options().actions;
    for (i, action) in actions.iter().enumerate() {
        let error = |message: String| {
            AdminError::Config(format!(
                "model `{slug}`, action `{}`: {message}",
                action.name
            ))
        };
        let valid = !action.name.is_empty()
            && action
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if !valid || action.name == "delete" {
            return Err(error(
                "names use letters, digits, `_` and `-`, and `delete` is built in".into(),
            ));
        }
        if actions[..i].iter().any(|other| other.name == action.name) {
            return Err(error("listed twice".into()));
        }
        if let resource::ActionKind::Set { field, .. } = &action.kind {
            let options = resource.options();
            let editable = resource.fields().iter().any(|f| {
                &f.name == field
                    && f.editable
                    && !f.primary_key
                    && !options.readonly_fields.contains(field)
                    && !options.hidden_fields.contains(field)
            });
            if !editable {
                return Err(error(format!(
                    "`{field}` is not a column the admin can edit"
                )));
            }
        }
    }
    let options = resource.options();
    for (i, action) in options.model_actions.iter().enumerate() {
        let error = |message: String| {
            AdminError::Config(format!(
                "model `{slug}`, action `{}`: {message}",
                action.name
            ))
        };
        let valid = !action.name.is_empty()
            && action
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if !valid || action.name == "delete" {
            return Err(error(
                "names use letters, digits, `_` and `-`, and `delete` is built in".into(),
            ));
        }
        if actions.iter().any(|other| other.name == action.name)
            || options.model_actions[..i]
                .iter()
                .any(|other| other.name == action.name)
        {
            return Err(error("listed twice".into()));
        }
        let known = Action::parse(&action.permission).is_some()
            || options
                .permissions
                .iter()
                .any(|(name, _)| *name == action.permission);
        if !known {
            return Err(error(format!(
                "needs the permission `{}`, which the model does not have; add it with \
                 ModelOptions::permission",
                action.permission
            )));
        }
        for (j, field) in action.fields.iter().enumerate() {
            let reserved = matches!(field.name.as_str(), "ids" | "back" | "record" | "_csrf");
            if field.name.is_empty() || reserved {
                return Err(error(format!(
                    "field `{}`: `ids`, `back`, `record` and `_csrf` are taken",
                    field.name
                )));
            }
            if action.fields[..j].iter().any(|f| f.name == field.name) {
                return Err(error(format!("field `{}` is listed twice", field.name)));
            }
        }
    }
    Ok(())
}

/// Checks a model's own permissions: well-formed names, distinct, and not a built-in action.
fn check_permissions(resource: &dyn Resource) -> Result<(), AdminError> {
    let permissions = &resource.options().permissions;
    for (i, (name, label)) in permissions.iter().enumerate() {
        let error = |message: &str| {
            AdminError::Config(format!(
                "model `{}`, permission `{name}`: {message}",
                resource.slug()
            ))
        };
        let well_formed = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !well_formed {
            return Err(error("use lower case letters, digits and `_`"));
        }
        if Action::parse(name).is_some() {
            return Err(error("view, add, change and delete are built in"));
        }
        if label.trim().is_empty() {
            return Err(error("needs a label"));
        }
        if permissions[..i].iter().any(|(other, _)| other == name) {
            return Err(error("listed twice"));
        }
    }
    Ok(())
}

/// Checks a model's write-only and encrypted fields: columns that can be written, kept out
/// of everything that would show them, and, if encrypted, text, on a model with a single
/// primary key, in an app with encryption keys.
fn check_write_only_fields(resource: &dyn Resource, keys: bool) -> Result<(), AdminError> {
    let options = resource.options();
    let single_key = resource.fields().iter().filter(|f| f.primary_key).count() == 1;
    let named = options
        .write_only_fields
        .iter()
        .map(|name| (name, false))
        .chain(options.encrypted_fields.iter().map(|name| (name, true)));
    for (name, encrypted) in named {
        let error = |message: &str| {
            AdminError::Config(format!(
                "model `{}`, {} field `{name}`: {message}",
                resource.slug(),
                if encrypted { "encrypted" } else { "write-only" }
            ))
        };
        let Some(field) = resource.fields().iter().find(|f| &f.name == name) else {
            return Err(error("no such column"));
        };
        if !field.editable || field.primary_key || field.auto {
            return Err(error(
                "must be a column the admin can write, not the primary key",
            ));
        }
        let shown_in = [
            ("hidden_fields", options.hidden_fields.contains(name)),
            ("readonly_fields", options.readonly_fields.contains(name)),
            ("list_display", options.list_display.contains(name)),
            ("search_fields", options.search_fields.contains(name)),
            ("list_filter", options.list_filter.contains(name)),
            ("file_fields", options.file_fields.contains(name)),
            ("rich_text", options.rich_text.contains(name)),
            (
                "display_field",
                options.display_field.as_deref() == Some(name.as_str()),
            ),
            (
                "owner_field",
                options.owner_field.as_deref() == Some(name.as_str()),
            ),
            ("choices", options.choices.iter().any(|(c, _)| c == name)),
        ];
        if let Some((setting, _)) = shown_in.iter().find(|(_, listed)| *listed) {
            return Err(error(&format!("cannot also be in {setting}")));
        }
        if encrypted {
            if !matches!(field.kind, FieldKind::Text | FieldKind::LongText) {
                return Err(error("must be a text column"));
            }
            if !single_key {
                return Err(error("the model needs a single-column primary key"));
            }
            if !keys {
                return Err(error(
                    "the app has no encryption keys: set `encryption_keys` in the settings \
                     (or call App::encryption_keys)",
                ));
            }
        }
    }
    Ok(())
}

/// Checks a model's file fields: editable integer columns, and uploads turned on.
fn check_file_fields(resource: &dyn Resource, uploads: bool) -> Result<(), AdminError> {
    let options = resource.options();
    for name in &options.file_fields {
        let error = |message: &str| {
            AdminError::Config(format!(
                "model `{}`, file field `{name}`: {message}",
                resource.slug()
            ))
        };
        let usable = resource.fields().iter().any(|f| {
            &f.name == name
                && f.kind == FieldKind::Integer
                && f.editable
                && !f.primary_key
                && !options.hidden_fields.contains(name)
        });
        if !usable {
            return Err(error("must be an integer column the admin can edit"));
        }
        if !uploads {
            return Err(error("file uploads are off; set uploads.storage_url"));
        }
    }
    Ok(())
}

/// Checks that a model's rich-text fields are text columns, which have become HTML.
fn check_rich_text(resource: &dyn Resource) -> Result<(), AdminError> {
    for name in &resource.options().rich_text {
        let usable = resource
            .fields()
            .iter()
            .any(|f| &f.name == name && f.kind == FieldKind::Html);
        if !usable {
            return Err(AdminError::Config(format!(
                "model `{}`, rich-text field `{name}`: must be a text column",
                resource.slug()
            )));
        }
    }
    Ok(())
}

/// Normalises and validates a URL prefix.
fn base_path(configured: Option<String>, default: &str) -> Result<String, AdminError> {
    let base = configured.unwrap_or_else(|| default.to_owned());
    let base = base.trim_end_matches('/').to_owned();
    let valid = base.starts_with('/')
        && base.len() > 1
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'));
    if !valid {
        return Err(AdminError::Config(format!(
            "base path must look like {default} (letters, digits, `-`, `_`, `/`), got `{base}`"
        )));
    }
    Ok(base)
}
