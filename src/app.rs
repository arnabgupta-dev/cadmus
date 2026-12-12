//! The framework entry point: one [`App`] owns the database, the registered models, the admin,
//! the REST API and the management commands.

use std::io::{BufRead, IsTerminal};
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, middleware};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use sea_orm::schema::SchemaBuilder;
use sea_orm::{
    ActiveModelBehavior, ConnectOptions, Database, DatabaseConnection, EntityTrait, IntoActiveModel,
};

use crate::auth::totp_uri;
use crate::auth::{AuthConfig, UserStore};
use crate::docs::DocsConfig;
use crate::error::AdminError;
use crate::home::{self, Home, HomeConfig};
use crate::migrations::runner::{self, AppMigrations, LegacySync};
use crate::migrations::{
    Answers, Detect, EntityTable, Migration, MigrationEvent, NewMigration, Operation, Questions,
    State, builtin, describe, diff, render_list, render_migration, table_of,
};
use crate::rate_limit::{self, Rate, RateLimitStore, RateLimits};
use crate::resource::{ModelOptions, Resource};
use crate::seaorm::SeaOrmResource;
use crate::settings::{Settings, UiSettings};
use crate::storage::Storage;
use crate::uploads::Uploads;
use crate::users::{
    DbUserStore, change_password, create_superuser, disable_totp, enable_totp, promote, set_email,
};
use crate::{Admin, base_path, server};

type SchemaStep = Box<dyn Fn(SchemaBuilder) -> SchemaBuilder + Send + Sync>;
type TableStep = Box<dyn Fn() -> Result<EntityTable, String> + Send + Sync>;

/// An application: register models, add your own routes, then call [`App::run`].
///
/// ```ignore
/// #[tokio::main]
/// async fn main() -> Result<(), AdminError> {
///     App::from_env()
///         .await?
///         .model::<post::Entity>(ModelOptions::new().label("Posts"))
///         .routes(my_routes())
///         .run()
///         .await
/// }
/// ```
///
/// Each registered model gets its table (created or altered by `migrate`), its admin pages and
/// its REST endpoints.
pub struct App {
    db: DatabaseConnection,
    auth: AuthConfig,
    settings: UiSettings,
    bind: String,
    admin_base: Option<String>,
    api_base: Option<String>,
    users: Arc<dyn UserStore>,
    /// Whether `users` is still the built-in store, which the Users and Groups pages edit.
    builtin_users: bool,
    /// Whether the admin has its Data page.
    data_page: bool,
    resources: Vec<Arc<dyn Resource>>,
    schema: Vec<SchemaStep>,
    /// The registered models' tables, for `makemigrations`.
    tables: Vec<TableStep>,
    /// The project's migrations; `None` keeps the tables in sync with the models instead.
    migrations: Option<Vec<Migration>>,
    /// How long `migrate` waits for another `migrate` to finish.
    migration_lock_wait: std::time::Duration,
    uploads: Option<Uploads>,
    routes: Router,
    /// What [`App::api_routes`] says of its routes, for the documentation.
    documented: crate::routing::Documented,
    request_timeout: Option<Duration>,
    header_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    max_connections: u32,
    shutdown_timeout: Option<Duration>,
    cors_origins: Vec<String>,
    /// Cross-origin rules for some paths, in place of `cors_origins`.
    cors_paths: Vec<(String, crate::Cors)>,
    /// Where the metrics are served, if anywhere, and the token needed to read them.
    metrics_path: Option<String>,
    metrics_token: Option<String>,
    hsts: Option<Duration>,
    compress_api: bool,
    browser_redirect: bool,
    /// Time limits of their own for path prefixes; `None` for no limit.
    path_timeouts: Vec<(String, Option<Duration>)>,
    /// Compression switched on or off for path prefixes.
    path_compression: Vec<(String, Option<bool>)>,
    path_body_limits: Vec<(String, Option<usize>)>,
    docs: DocsConfig,
    more_docs: Vec<(String, DocsConfig)>,
    impersonation: Option<crate::Impersonation>,
    /// Where the health endpoint is served, if anywhere, and the app's own checks.
    health_path: Option<String>,
    health_checks: Vec<(String, crate::health::CheckFn)>,
    /// Set once the server has been told to stop, for the health endpoint.
    stopping: Arc<std::sync::atomic::AtomicBool>,
    /// How long to keep serving after that, with the health endpoint answering `503`.
    shutdown_delay: Duration,
    home: HomeConfig,
    /// `None` reads `LOG_LEVEL` when the server starts.
    log_level: Option<tracing::Level>,
    /// `None` writes messages to the log.
    mailer: Option<Arc<dyn crate::mail::Mailer>>,
    email_templates: Arc<crate::EmailTemplates>,
    rate_limits: RateLimits,
    login_store: Option<Arc<dyn crate::LoginAttemptStore>>,
    policy: Option<Arc<dyn crate::Policy>>,
    cache: crate::Cache,
    login_store_down: crate::StoreDown,
    error_format: Option<crate::ErrorFormat>,
    authenticate: Option<crate::auth::AuthenticateFn>,
    /// Management commands of the project: name, description and what they run.
    commands: Vec<(String, String, CommandFn)>,
    /// The project's jobs.
    jobs: Vec<crate::Job>,
    /// The project's kinds of one-off task.
    tasks: Vec<crate::Task>,
    /// How many tasks a server runs at once.
    tasks_at_once: usize,
    /// Whether `serve` runs the jobs too.
    jobs_in_server: bool,
    /// Whether the audit log is on, shared with every model registered.
    audit: crate::audit::Switch,
    /// The keys of encrypted fields, shared with every model registered.
    cipher: crate::encryption::Shared,
    /// The project's own admin pages.
    pages: Vec<crate::AdminPage>,
    /// What the admin's home page shows above the models.
    dashboard: Option<crate::pages::PageFn>,
}

type CommandFn = Arc<
    dyn Fn(CommandContext) -> futures_util::future::BoxFuture<'static, Result<(), AdminError>>
        + Send
        + Sync,
>;

/// What a management command of your own gets: see [`App::command`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CommandContext {
    /// The database connection.
    pub db: DatabaseConnection,
    /// The words after the command's name, as typed.
    pub args: Vec<String>,
}

impl App {
    /// Builds an app over an existing connection, with accounts in the built-in `auth_user` table.
    #[must_use]
    pub fn new(db: DatabaseConnection, auth: AuthConfig) -> Self {
        Self {
            users: Arc::new(DbUserStore::new(db.clone())),
            builtin_users: true,
            data_page: true,
            db,
            auth,
            settings: UiSettings::default(),
            bind: "127.0.0.1:3000".to_owned(),
            admin_base: None,
            api_base: None,
            resources: Vec::new(),
            schema: Vec::new(),
            tables: Vec::new(),
            migrations: None,
            migration_lock_wait: std::time::Duration::from_secs(600),
            uploads: None,
            routes: Router::new(),
            documented: crate::routing::Documented::default(),
            request_timeout: Some(Duration::from_secs(30)),
            header_timeout: Some(crate::settings::HEADER_TIMEOUT_DEFAULT),
            idle_timeout: Some(crate::settings::IDLE_TIMEOUT_DEFAULT),
            max_connections: crate::settings::MAX_CONNECTIONS_DEFAULT,
            shutdown_timeout: Some(crate::settings::SHUTDOWN_TIMEOUT_DEFAULT),
            cors_origins: Vec::new(),
            cors_paths: Vec::new(),
            metrics_path: None,
            metrics_token: None,
            hsts: Some(crate::settings::HSTS_DEFAULT),
            compress_api: true,
            browser_redirect: true,
            path_timeouts: Vec::new(),
            path_compression: Vec::new(),
            path_body_limits: Vec::new(),
            docs: DocsConfig::new(),
            more_docs: Vec::new(),
            impersonation: None,
            health_path: None,
            health_checks: Vec::new(),
            stopping: Arc::default(),
            shutdown_delay: Duration::ZERO,
            home: HomeConfig::new(),
            log_level: None,
            mailer: None,
            email_templates: Arc::default(),
            rate_limits: RateLimits::default(),
            login_store: None,
            policy: None,
            cache: crate::Cache::new(crate::MemoryCache::default(), "cadmus:"),
            login_store_down: crate::StoreDown::Memory,
            error_format: None,
            authenticate: None,
            commands: Vec::new(),
            jobs: Vec::new(),
            tasks: Vec::new(),
            tasks_at_once: 8,
            jobs_in_server: true,
            audit: crate::audit::Switch::default(),
            cipher: crate::encryption::Shared::default(),
            pages: Vec::new(),
            dashboard: None,
        }
    }

    /// Builds an app from the project's [`Settings`], connecting to its database. This is how
    /// a project made by `cadmus new` starts:
    ///
    /// ```ignore
    /// let app = App::from_settings(settings::settings()?).await?;
    /// ```
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] naming the first invalid setting, and [`AdminError::Db`]
    /// if the database cannot be reached.
    pub async fn from_settings(settings: Settings) -> Result<Self, AdminError> {
        // Check everything that needs no connection first, so a typo is reported before a
        // slow or failing connection attempt.
        check_settings(&settings)?;
        let database = &settings.database;
        let mut options = ConnectOptions::new(database.url.clone());
        check_idle_only(&mut options);
        if let Some(max) = database.max_connections {
            options.max_connections(max);
        }
        if let Some(min) = database.min_connections {
            options.min_connections(min);
        }
        if let Some(wait) = database.acquire_timeout {
            options.acquire_timeout(wait);
        }
        let db = Database::connect(options).await?;
        Self::with_settings(db, settings)
    }

    /// Same as [`App::from_settings`] over a connection you opened yourself;
    /// `settings.database` is then ignored, except for `table_prefix`.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] naming the first invalid setting.
    pub fn with_settings(db: DatabaseConnection, settings: Settings) -> Result<Self, AdminError> {
        if settings.secret_key.is_empty() {
            return Err(AdminError::Config(
                "secret_key is empty: set it in settings.rs, e.g. `secret_key: env(\"SECRET_KEY\")?`"
                    .into(),
            ));
        }
        if !settings.database.table_prefix.is_empty() {
            crate::set_table_prefix(&settings.database.table_prefix)
                .map_err(|e| setting_error("database.table_prefix", e))?;
        }
        let Settings {
            secret_key,
            previous_secret_keys,
            encryption_keys,
            database: _,
            server,
            auth,
            admin,
            api,
            docs,
            home,
            uploads,
            mail,
            log_level,
            rate_limit,
            cache,
        } = settings;

        let mut auth_config = AuthConfig::new(secret_key)
            .map_err(|e| setting_error("secret_key", e))?
            .previous_secrets(previous_secret_keys)
            .map_err(|e| setting_error("previous_secret_keys", e))?
            .token_ttl_secs(auth.token_lifetime.as_secs().max(1))
            .refresh_ttl_secs(auth.refresh_lifetime.as_secs())
            .login_max_lifetime_secs(auth.login_max_lifetime.as_secs())
            .totp_required(auth.totp_required)
            .cookie_secure(auth.cookie_secure)
            .login_limit(auth.login_max_attempts, auth.login_lockout.as_secs().max(1))
            .api_keys(auth.api_keys);
        auth_config = auth_config.with_methods(
            crate::oauth::Methods::new(
                auth.methods,
                auth.signup,
                auth.signup_groups,
                server.public_url.as_deref(),
            )?
            .with_app(auth.app)?,
        );
        if let Some(header) = server.client_ip_header.as_deref().filter(|h| !h.is_empty()) {
            auth_config = auth_config
                .client_ip_header(header)
                .map_err(|e| setting_error("server.client_ip_header", e))?;
        }
        if server.client_ip_proxies == 0 {
            return Err(AdminError::Config(
                "server.client_ip_proxies must be at least 1".into(),
            ));
        }
        auth_config = auth_config.client_ip_proxies(server.client_ip_proxies);

        let ui = admin.ui()?;
        let mut app = Self::new(db, auth_config).settings(ui);
        if !encryption_keys.is_empty() {
            app = app
                .encryption_keys(encryption_keys)
                .map_err(|e| setting_error("encryption_keys", e))?;
        }
        app.bind = server.bind;
        app.admin_base = Some(admin.path);
        app.api_base = Some(api.path);
        app.browser_redirect = api.browser_redirect;
        app.request_timeout = server.request_timeout.filter(|limit| !limit.is_zero());
        app.header_timeout = server.header_timeout.filter(|limit| !limit.is_zero());
        app.idle_timeout = server.idle_timeout.filter(|limit| !limit.is_zero());
        app.shutdown_timeout = server.shutdown_timeout.filter(|limit| !limit.is_zero());
        app = app
            .max_connections(server.max_connections)
            .map_err(|e| setting_error("server.max_connections", e))?;
        app.hsts = server.hsts.filter(|age| !age.is_zero());
        app.compress_api = server.compress_api;
        app = app
            .cors_origins(&server.cors_origins)
            .map_err(|e| setting_error("server.cors_origins", e))?;
        app.metrics_path = server.metrics_path.filter(|p| !p.is_empty());
        app.metrics_token = server.metrics_token.filter(|t| !t.is_empty());

        let mut docs_config = DocsConfig::new()
            .enabled(docs.enabled)
            .version(docs.version);
        match (docs.username, docs.password) {
            (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
                docs_config = docs_config.protect(username, password);
            }
            (None, None) => {}
            _ => {
                return Err(AdminError::Config(
                    "docs.username and docs.password must be set together".into(),
                ));
            }
        }
        if let Some(title) = docs.title {
            docs_config = docs_config.title(title);
        }
        if let Some(description) = docs.description {
            docs_config = docs_config.description(description);
        }
        if docs.swagger_js_url.is_some()
            || docs.swagger_css_url.is_some()
            || docs.redoc_js_url.is_some()
        {
            docs_config = docs_config.assets(
                docs.swagger_js_url
                    .unwrap_or_else(|| crate::docs::SWAGGER_JS.to_owned()),
                docs.swagger_css_url
                    .unwrap_or_else(|| crate::docs::SWAGGER_CSS.to_owned()),
                docs.redoc_js_url
                    .unwrap_or_else(|| crate::docs::REDOC_JS.to_owned()),
            );
        }
        app.docs = docs_config;

        let mut home_config = HomeConfig::new().enabled(home.enabled);
        if let Some(title) = home.title {
            home_config = home_config.title(title);
        }
        if let Some(tagline) = home.tagline {
            home_config = home_config.tagline(tagline);
        }
        app.home = home_config;

        if let Some(url) = uploads.storage_url.filter(|url| !url.is_empty()) {
            let storage = Storage::from_url(&url, std::env::vars())
                .map_err(|e| setting_error("uploads.storage_url", e))?;
            app.uploads = Some(
                Uploads::new(app.db.clone(), storage)
                    .max_file_bytes(uploads.max_file_bytes)
                    .max_chunk_bytes(usize::try_from(uploads.max_chunk_bytes).unwrap_or(usize::MAX))
                    .expire_after(uploads.expire_after),
            );
        }
        if let Some(url) = mail.url.filter(|url| !url.trim().is_empty()) {
            let from = mail
                .from
                .filter(|from| !from.trim().is_empty())
                .ok_or_else(|| {
                    AdminError::Config(
                        "mail.from is not set: who should messages come from, e.g. \
                     `Shop <noreply@shop.example.com>`?"
                            .into(),
                    )
                })?;
            app.mailer = Some(crate::mail::from_url(&url, &from)?);
        }
        app.log_level = Some(log_level);
        app = app.rate_limit(rate_limit);
        app.cache = crate::cache::from_url(cache.url.as_deref(), &cache.prefix)
            .map_err(|e| setting_error("cache.url", e))?;
        Ok(app)
    }

    /// Builds an app from environment variables alone; new projects use
    /// [`App::from_settings`] instead. A `.env` file in the working directory is loaded
    /// first, without overriding variables that are already set.
    ///
    /// | Variable | Meaning |
    /// |---|---|
    /// | `DATABASE_URL` | **Required.** e.g. `sqlite://db.sqlite3?mode=rwc`, `postgres://…` |
    /// | `APP_BIND` | Listen address (default `127.0.0.1:3000`) |
    /// | `ADMIN_BASE_PATH` | Admin URL prefix (default `/admin`) |
    /// | `API_BASE_PATH` | REST API URL prefix (default `/api`) |
    /// | `DB_MAX_CONNECTIONS`, `DB_MIN_CONNECTIONS` | Connection pool size |
    /// | `DB_ACQUIRE_TIMEOUT_SECS` | How long a request waits for a pooled connection |
    /// | `STORAGE_URL` | Enables file uploads; see [`Storage::from_url`] |
    /// | `UPLOAD_MAX_FILE_BYTES`, `UPLOAD_MAX_CHUNK_BYTES` | Upload limits |
    /// | `UPLOAD_EXPIRE_SECS` | How long a resumable upload is kept after it last changed (default a day) |
    /// | `REQUEST_TIMEOUT_SECS` | Longest a request may take; `0` for no limit (default 30) |
    /// | `HEADER_TIMEOUT_SECS` | Longest a new connection may take to send its first request's headers; `0` for no limit (default 30) |
    /// | `IDLE_TIMEOUT_SECS` | Longest a kept-alive connection may wait for its next request; `0` for no limit (default 620) |
    /// | `MAX_CONNECTIONS` | Most connections open at once (default 10,000) |
    /// | `SHUTDOWN_TIMEOUT_SECS` | Longest shutting down waits for requests in progress; `0` for no limit (default 25) |
    /// | `CORS_ALLOWED_ORIGINS` | Origins whose pages may call the app from a browser, comma-separated, or `*` (default: none) |
    /// | `HSTS_MAX_AGE_SECS` | How long browsers keep to HTTPS for the site; `0` to not send HSTS (default a year) |
    /// | `COMPRESS_API` | `false` to not compress REST API responses (default `true`) |
    ///
    /// plus everything read by [`AuthConfig::from_env`], [`UiSettings::from_env`] and
    /// [`DocsConfig::from_env`].
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] for missing or invalid variables and [`AdminError::Db`] if
    /// the database cannot be reached.
    pub async fn from_env() -> Result<Self, AdminError> {
        // A missing `.env` is normal in production, where the platform sets the variables.
        let _ = dotenvy::dotenv();
        let url = std::env::var("DATABASE_URL")
            .map_err(|_| AdminError::Config("DATABASE_URL is not set".into()))?;
        check_database_url("DATABASE_URL", &url)?;
        let db = Database::connect(pool_options(url)?).await?;
        let uploads = Uploads::from_env(db.clone())?;
        let mut app = Self::new(db, AuthConfig::from_env()?).settings(UiSettings::from_env()?);
        if let Ok(bind) = std::env::var("APP_BIND") {
            app.bind = bind;
        }
        app.admin_base = std::env::var("ADMIN_BASE_PATH").ok();
        app.api_base = std::env::var("API_BASE_PATH").ok();
        app.uploads = uploads;
        if let Ok(text) = std::env::var("REQUEST_TIMEOUT_SECS") {
            let secs = text.parse::<u64>().map_err(|_| {
                AdminError::Config("REQUEST_TIMEOUT_SECS must be a non-negative integer".into())
            })?;
            app = app.request_timeout((secs > 0).then(|| Duration::from_secs(secs)));
        }
        for (variable, set) in [
            (
                "HEADER_TIMEOUT_SECS",
                Self::header_timeout as fn(Self, Option<Duration>) -> Self,
            ),
            ("IDLE_TIMEOUT_SECS", Self::idle_timeout),
            ("SHUTDOWN_TIMEOUT_SECS", Self::shutdown_timeout),
        ] {
            if let Ok(text) = std::env::var(variable) {
                let secs = text.parse::<u64>().map_err(|_| {
                    AdminError::Config(format!("{variable} must be a non-negative integer"))
                })?;
                app = set(app, Some(Duration::from_secs(secs)));
            }
        }
        if let Ok(text) = std::env::var("MAX_CONNECTIONS") {
            let max = text.parse::<usize>().map_err(|_| {
                AdminError::Config("MAX_CONNECTIONS must be a positive integer".into())
            })?;
            app = app.max_connections(max)?;
        }
        if let Ok(text) = std::env::var("CORS_ALLOWED_ORIGINS") {
            app.cors_origins = server::parse_origins(&text)?;
        }
        if let Ok(text) = std::env::var("HSTS_MAX_AGE_SECS") {
            let secs = text.parse::<u64>().map_err(|_| {
                AdminError::Config("HSTS_MAX_AGE_SECS must be a non-negative integer".into())
            })?;
            app.hsts = (secs > 0).then(|| Duration::from_secs(secs));
        }
        if let Ok(text) = std::env::var("COMPRESS_API") {
            app.compress_api = match text.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => {
                    return Err(AdminError::Config(
                        "COMPRESS_API must be true or false".into(),
                    ));
                }
            };
        }
        app.docs = DocsConfig::from_env()?;
        app.home = HomeConfig::from_env()?;
        let defaults = crate::settings::RateLimitSettings::default();
        app = app.rate_limit(crate::settings::RateLimitSettings {
            enabled: crate::settings::env_or("RATE_LIMIT_ENABLED", defaults.enabled)?,
            anonymous: crate::settings::env_or("RATE_LIMIT_ANONYMOUS", defaults.anonymous)?,
            logged_in: crate::settings::env_or("RATE_LIMIT_LOGGED_IN", defaults.logged_in)?,
            admin: crate::settings::env_opt("RATE_LIMIT_ADMIN")
                .map(|text| {
                    text.parse::<Rate>()
                        .map_err(|e| AdminError::Config(format!("RATE_LIMIT_ADMIN: {e}")))
                })
                .transpose()?,
            rules: Vec::new(),
        });
        Ok(app)
    }

    /// The database connection, for your own handlers.
    #[must_use]
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Look-and-feel settings for the admin.
    #[must_use]
    pub fn settings(mut self, settings: UiSettings) -> Self {
        self.settings = settings;
        self
    }

    /// Listen address for `serve`.
    #[must_use]
    pub fn bind(mut self, address: impl Into<String>) -> Self {
        self.bind = address.into();
        self
    }

    /// Enables file uploads on `storage` with default limits.
    #[must_use]
    pub fn storage(mut self, storage: Storage) -> Self {
        self.uploads = Some(Uploads::new(self.db.clone(), storage));
        self
    }

    /// Enables file uploads with a fully configured service.
    #[must_use]
    pub fn uploads(mut self, uploads: Uploads) -> Self {
        self.uploads = Some(uploads);
        self
    }

    /// Replaces the built-in account store. The Users and Groups pages are then left out,
    /// because they edit the built-in tables.
    #[must_use]
    pub fn users(mut self, users: impl UserStore + 'static) -> Self {
        self.users = Arc::new(users);
        self.builtin_users = false;
        self
    }

    /// Sends login links and password resets through `mailer`, e.g. your own
    /// [`crate::Mailer`] over an e-mail service's HTTP API. Without one, `mail.url` decides;
    /// with neither, messages are written to the log.
    #[must_use]
    pub fn mailer(mut self, mailer: impl crate::mail::Mailer + 'static) -> Self {
        self.mailer = Some(Arc::new(mailer));
        self
    }

    /// The messages your app sends from templates, sent with [`crate::Mail::send_template`]:
    /// usually `EmailTemplates::from_dir("templates/email")?`. See [`crate::EmailTemplates`].
    #[must_use]
    pub fn email_templates(mut self, templates: crate::EmailTemplates) -> Self {
        self.email_templates = Arc::new(templates);
        self
    }

    /// The app's mail, for jobs, tasks and commands: its mailer and its e-mail templates.
    /// Handlers take [`crate::Mail`] as an argument instead.
    #[must_use]
    pub fn mail(&self) -> crate::Mail {
        let mailer = self
            .mailer
            .clone()
            .unwrap_or_else(|| Arc::new(crate::mail::LogMailer));
        crate::Mail::shared(mailer, Arc::clone(&self.email_templates))
    }

    /// Settings for the public page at `/`, which shows whether the service is up. On by
    /// default; it also sends people who open an API URL in a browser there.
    ///
    /// Your own `/` route takes precedence over it. If your routes set a fallback with
    /// `Router::fallback`, turn the home page off, since both answer unmatched requests.
    #[must_use]
    pub fn home(mut self, home: HomeConfig) -> Self {
        self.home = home;
        self
    }

    /// Settings for the API documentation served under the API path at `docs`, `redoc` and
    /// `openapi.json`. By default it is on and open to everyone.
    #[must_use]
    pub fn docs(mut self, docs: DocsConfig) -> Self {
        self.docs = docs;
        self
    }

    /// Serves a health endpoint at `path` (such as `/health`), for load balancers and
    /// orchestrators: `200` with `{"status": "ok", "checks": {"database": "ok"}}` when the
    /// database answers, along with each check of [`App::health_check`], and `503` with
    /// `"down"` for the checks that did not, within 2 seconds each. Once the server has been
    /// told to stop it answers `503` with `{"status": "stopping"}` (see
    /// [`App::shutdown_delay`]). It needs no login, is not counted by the rate limits, and is
    /// logged at `debug` while healthy. Off by default.
    ///
    /// ```ignore
    /// app.health("/health")
    /// ```
    #[must_use]
    pub fn health(mut self, path: impl Into<String>) -> Self {
        self.health_path = Some(path.into());
        self
    }

    /// A check of your own for the health endpoint ([`App::health`]), named `name` in its
    /// answer, such as a service the app cannot work without. Errors are logged, never
    /// shown.
    ///
    /// ```ignore
    /// app.health("/health").health_check("redis", move || {
    ///     let cache = cache.clone();
    ///     async move { cache.get::<String>("health").await.map(drop) }
    /// })
    /// ```
    #[must_use]
    pub fn health_check<F, Fut>(mut self, name: &str, check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), AdminError>> + Send + 'static,
    {
        self.health_checks
            .push((name.to_owned(), Arc::new(move || Box::pin(check()))));
        self
    }

    /// How long `serve` keeps taking requests after it is told to stop (Ctrl-C, or the
    /// termination signal), with the health endpoint answering `503`, before it stops taking
    /// new ones and finishes those in progress (default none). Behind a load balancer that
    /// checks every few seconds, a few times that interval lets it send requests elsewhere
    /// first, so that none reach a server that has closed.
    #[must_use]
    pub fn shutdown_delay(mut self, delay: Duration) -> Self {
        self.shutdown_delay = delay;
        self
    }

    /// Lets staff sign in as other accounts, to see and do what they would, for support.
    /// Off by default; it needs the built-in accounts.
    ///
    /// Staff need the permission `impersonate_user` on accounts (under Accounts in the
    /// permission forms); superusers have it. Nobody can sign in as a superuser, and only
    /// superusers as other staff. Each sign-in is a grant whose id the token carries, checked
    /// on every request: ending it, or taking the permission away, stops it at once. It
    /// lasts an hour by default ([`crate::Impersonation::lasts`]) and is never refreshed. Requests
    /// made under it have the account's permissions, cannot change its password, two-factor
    /// login or keys, and are recorded in the audit log with the member of staff
    /// ([`crate::Actor::impersonator`], [`crate::CurrentUser::impersonator`]).
    ///
    /// ```ignore
    /// app.impersonation(Impersonation::new().handoff_url("https://console.example.com/impersonate"))
    /// ```
    #[must_use]
    pub fn impersonation(mut self, impersonation: crate::Impersonation) -> Self {
        self.impersonation = Some(impersonation);
        self
    }

    /// Changes the documentation's settings as configured so far (from the settings, or
    /// [`App::docs`]), such as `app.docs_with(|docs| docs.viewer(DocsViewer::Scalar))`.
    ///
    /// [`DocsViewer::Scalar`]: crate::DocsViewer::Scalar
    #[must_use]
    pub fn docs_with(mut self, edit: impl FnOnce(DocsConfig) -> DocsConfig) -> Self {
        self.docs = edit(self.docs);
        self
    }

    /// Another document of the API, with pages of its own at `{mount}/docs`,
    /// `{mount}/redoc` and `{mount}/openapi.json`, its own title and its own password: for
    /// a public API and a console API documented apart, say. Name the paths it covers with
    /// [`DocsConfig::paths`] (and the main one's too, so it leaves them out):
    ///
    /// ```ignore
    /// app.docs(DocsConfig::new().paths(["/api/v1"]))
    ///     .docs_at(
    ///         "/console/v1",
    ///         DocsConfig::new()
    ///             .title("Console API")
    ///             .paths(["/console/v1"])
    ///             .protect("console", env("CONSOLE_DOCS_PASSWORD")?),
    ///     )
    /// ```
    #[must_use]
    pub fn docs_at(mut self, mount: impl Into<String>, docs: DocsConfig) -> Self {
        self.more_docs.push((mount.into(), docs));
        self
    }

    /// Sets how long a request may take before it is answered with `503` and abandoned;
    /// `None` for no limit. The default is 30 seconds.
    ///
    /// It applies to the admin, the API and your own routes, but not to file uploads and
    /// downloads, which take as long as the files are big. Only the time until the response
    /// starts is counted, so streamed responses are not cut short.
    #[must_use]
    pub fn request_timeout(mut self, limit: Option<Duration>) -> Self {
        self.request_timeout = limit;
        self
    }

    /// How long a new connection may take to send the headers of its first request before
    /// `serve` closes it; `None` for no limit. The default is 30 seconds.
    ///
    /// Without it, a client could open connections and send nothing, or its headers a byte at
    /// a time, and hold them for as long as it liked. Later requests on a kept-alive
    /// connection have [`App::idle_timeout`] instead.
    #[must_use]
    pub fn header_timeout(mut self, limit: Option<Duration>) -> Self {
        self.header_timeout = limit.filter(|limit| !limit.is_zero());
        self
    }

    /// How long a connection kept open after a request may wait for the next one, until its
    /// headers have arrived; `None` for no limit. The default is 620 seconds.
    ///
    /// Behind a load balancer, keep it longer than the balancer keeps its own idle connections
    /// to the app (60 seconds on AWS, 600 on Google Cloud), or it will now and then send a
    /// request down a connection the app has just closed, and answer it with `502`.
    #[must_use]
    pub fn idle_timeout(mut self, limit: Option<Duration>) -> Self {
        self.idle_timeout = limit.filter(|limit| !limit.is_zero());
        self
    }

    /// How long `serve`, once told to stop, waits for requests in progress before closing
    /// their connections anyway; `None` to wait for as long as they take. The default is 25
    /// seconds, within the 30 that Kubernetes allows before it kills the process.
    ///
    /// Whatever stops the server must allow at least this long: `docker stop` allows 10
    /// seconds unless given `--time`, and systemd 90 (`TimeoutStopSec`).
    #[must_use]
    pub fn shutdown_timeout(mut self, limit: Option<Duration>) -> Self {
        self.shutdown_timeout = limit.filter(|limit| !limit.is_zero());
        self
    }

    /// Most connections `serve` holds open at once (default 10,000). At the limit, connections
    /// with no request in progress for half a second (kept open for later requests, or never
    /// finishing one) are closed to make room; busy ones are left alone, and new connections
    /// wait until there is room.
    ///
    /// Each connection is an open file. On Unix, `serve` raises the process's open-file limit
    /// (`ulimit -n`, often 1024) as far as the system's ceiling allows, so that these
    /// connections fit beside the database pool and file uploads; where the ceiling is lower,
    /// it serves fewer connections and logs a warning saying so.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] for `0`, or for more than `u32::MAX`.
    pub fn max_connections(mut self, max: usize) -> Result<Self, AdminError> {
        self.max_connections = u32::try_from(max)
            .ok()
            .filter(|&max| max > 0)
            .ok_or_else(|| {
                AdminError::Config(format!(
                    "max_connections must be between 1 and {}, not {max}",
                    u32::MAX
                ))
            })?;
        Ok(self)
    }

    /// How long browsers should use only HTTPS for this site (the `Strict-Transport-Security`
    /// header, sent on every response); `None` to not send it. Default: a year. Browsers
    /// ignore it on plain-HTTP responses, so it does no harm while developing.
    #[must_use]
    pub fn hsts(mut self, max_age: Option<Duration>) -> Self {
        self.hsts = max_age.filter(|age| !age.is_zero());
        self
    }

    /// Whether REST API responses are compressed (gzip or Brotli, as the client asks).
    /// Default: on. Admin pages are never compressed: they hold a CSRF token next to text the
    /// visitor controls, which is what the BREACH attack on compressed HTTPS needs.
    #[must_use]
    pub fn compress_api(mut self, enabled: bool) -> Self {
        self.compress_api = enabled;
        self
    }

    /// Puts `prefix` in front of the names of the built-in tables (`auth_user`, `auth_group`,
    /// `storage_file`, ...), for a database that already has tables with those names; see
    /// [`crate::set_table_prefix`]. Call it before [`App::migrate`].
    ///
    /// # Errors
    /// [`AdminError::Config`] if the prefix is malformed or another one is already in use.
    pub fn table_prefix(self, prefix: &str) -> Result<Self, AdminError> {
        crate::set_table_prefix(prefix)?;
        Ok(self)
    }

    /// A management command of your own, run with `cargo run -- <name> [args...]` and listed
    /// in `--help` next to the built-in ones: for chores, reports, imports, rotating secrets
    /// and anything else run by hand or from a scheduler such as cron.
    ///
    /// ```ignore
    /// app.command("close_expired", "Close subscriptions whose period ended", |ctx| async move {
    ///     let closed = subscriptions::close_expired(&ctx.db).await?;
    ///     println!("closed {closed}");
    ///     Ok(())
    /// })
    /// ```
    ///
    /// The handler gets the database connection and the words typed after the name
    /// ([`CommandContext::args`]); parse them as you like, for example with `clap`. Logging is
    /// set up as for the built-in commands.
    ///
    /// # Panics
    /// If `name` is a built-in command, or was given twice: the program could not run then.
    #[must_use]
    pub fn command<F, Fut>(mut self, name: &str, about: &str, run: F) -> Self
    where
        F: Fn(CommandContext) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), AdminError>> + Send + 'static,
    {
        let taken = Cli::command()
            .get_subcommands()
            .any(|c| c.get_name() == name || c.get_all_aliases().any(|a| a == name))
            || self.commands.iter().any(|(n, _, _)| n == name);
        assert!(!taken, "the command `{name}` exists already");
        self.commands.push((
            name.to_owned(),
            about.to_owned(),
            Arc::new(move |context| Box::pin(run(context))),
        ));
        self
    }

    /// Turns on the audit log: every row a model saves or deletes, through the admin (forms,
    /// inline tables, bulk actions) or the REST API, gets an entry with the account, where the
    /// change came from, and each changed field's value before and after, written in the same
    /// transaction as the change. So do the superusers' changes to accounts and groups.
    /// Records have a **History** page in the admin, superusers an **Audit log** of every
    /// change, and the API answers `GET /api/<model>/<id>/history`. `migrate` adds the table
    /// it needs, `audit_entry`.
    ///
    /// Leave a model out with [`ModelOptions::not_audited`]; record changes your own code
    /// makes with [`crate::audit::record`]. Changes made with SeaORM directly, or through a
    /// [`crate::Resource`] of your own, are not recorded otherwise.
    #[must_use]
    pub fn audit_log(self) -> Self {
        self.audit.turn_on();
        self
    }

    /// Turns on the audit log ([`App::audit_log`]) and keeps its entries for `kept` (at
    /// least a day): a job, `audit_log_trim`, deletes older ones every hour, a few thousand
    /// at a time. Without it, entries are kept until you delete them.
    ///
    /// ```ignore
    /// app.audit_log_keep(Duration::from_secs(365 * 24 * 3600))
    /// ```
    ///
    /// # Panics
    /// If a job of your own is called `audit_log_trim`.
    #[must_use]
    pub fn audit_log_keep(self, kept: std::time::Duration) -> Self {
        let kept = kept.max(std::time::Duration::from_secs(24 * 3600));
        let days = kept.as_secs() / (24 * 3600);
        self.audit_log().job(
            crate::Job::every(
                "audit_log_trim",
                std::time::Duration::from_secs(3600),
                move |ctx| async move { crate::audit::trim(&ctx.db, kept).await.map(drop) },
            )
            .about(&format!(
                "Deletes audit log entries older than {days} day{}.",
                if days == 1 { "" } else { "s" }
            )),
        )
    }

    /// Whether the admin has its Data page (on by default), where superusers download the
    /// records of some models as one file and load such a file, as the `dump` and `load`
    /// commands do. Turn it off where records only ever come from the commands.
    #[must_use]
    pub fn data_page(mut self, enabled: bool) -> Self {
        self.data_page = enabled;
        self
    }

    /// Adds a page of the project's own to the admin, at `<admin>/pages/<slug>`, in the
    /// admin's layout and listed in its menu under *Pages*: reports, a sweep to run, a
    /// form for something that is not a model. See [`crate::AdminPage`].
    #[must_use]
    pub fn admin_page(mut self, page: crate::AdminPage) -> Self {
        self.pages.push(page);
        self
    }

    /// What the admin's home page shows above the models: figures, charts, tables, links,
    /// made for each visit by `dashboard`. Any staff account sees it, so check
    /// [`crate::PageRequest::has_permission`] before showing what not everyone may see.
    ///
    /// ```ignore
    /// app.dashboard(move |req| {
    ///     let db = db.clone();
    ///     async move {
    ///         let orders = order::Entity::find().count(&db).await?;
    ///         Ok(PageContent::new().stats([Stat::new("Orders", orders.to_string())]))
    ///     }
    /// })
    /// ```
    ///
    /// If it fails, the error is logged and the home page says the dashboard is unavailable;
    /// the rest of the page is shown as usual. Forms are not shown on the dashboard: link to
    /// an [`App::admin_page`] for those.
    #[must_use]
    pub fn dashboard<F, Fut>(mut self, dashboard: F) -> Self
    where
        F: Fn(crate::PageRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<crate::PageContent, AdminError>> + Send + 'static,
    {
        self.dashboard = Some(Arc::new(move |req| Box::pin(dashboard(req))));
        self
    }

    /// Adds a job: a chore that runs on a schedule, such as closing expired subscriptions
    /// every minute. Every server started with `serve` runs the jobs that are due, each run on
    /// one server at a time, and records each run; superusers see them on the admin's Jobs
    /// page and can run a job again from there. `migrate` adds the two tables jobs need.
    ///
    /// ```ignore
    /// use cadmus::Job;
    ///
    /// app.job(
    ///     Job::every("close_expired", Duration::from_secs(60), |ctx| async move {
    ///         subscriptions::close_expired(&ctx.db).await?;
    ///         Ok(())
    ///     })
    ///     .about("Close subscriptions whose period ended"),
    /// )
    /// ```
    ///
    /// See [`App::jobs_in_server`] to run them in processes of their own instead, and
    /// `cargo run -- runjob <name>` to run one at once.
    ///
    /// # Panics
    /// If the job's name is not made of letters, digits, `_` and `-`, or was given twice, or
    /// its period is zero or over a year, or its time limit zero or over a week: the program
    /// could not run then.
    #[must_use]
    pub fn job(mut self, job: crate::Job) -> Self {
        if let Err(error) = job.check() {
            panic!("{error}");
        }
        assert!(
            !self.jobs.iter().any(|j| j.name == job.name),
            "the job `{}` exists already",
            job.name
        );
        self.jobs.push(job);
        self
    }

    /// Whether `serve` runs the jobs (default `true`). Turn it off to serve requests only,
    /// with the jobs run by processes started with `cargo run -- jobs`.
    #[must_use]
    pub fn jobs_in_server(mut self, enabled: bool) -> Self {
        self.jobs_in_server = enabled;
        self
    }

    /// Adds a kind of one-off task, done in the background by the servers that run jobs:
    /// queue work for it with [`crate::tasks::queue`], from a handler, a model's hook or a
    /// job, on the transaction of the change it follows if there is one. A failed task is
    /// tried again later, and one that keeps failing is kept as dead for a superuser to look
    /// at on the admin's Tasks page. `migrate` adds the table tasks need (`job_task`).
    ///
    /// ```ignore
    /// use cadmus::Task;
    ///
    /// app.task(Task::new("send_welcome", |ctx| async move {
    ///     let user_id: i32 = ctx.payload()?;
    ///     welcome::send(&ctx.db, user_id).await
    /// }))
    /// // later, after a sign-up:
    /// cadmus::tasks::queue(&txn, "send_welcome", &user.id).await?;
    /// ```
    ///
    /// # Panics
    /// If the name is not made of letters, digits, `_` and `-`, or was given twice, or the
    /// task has no attempts or a time limit of zero or over a day.
    #[must_use]
    pub fn task(mut self, task: crate::Task) -> Self {
        if let Err(error) = task.check() {
            panic!("{error}");
        }
        assert!(
            !self.tasks.iter().any(|t| t.name == task.name),
            "the task `{}` exists already",
            task.name
        );
        self.tasks.push(task);
        self
    }

    /// How many tasks each server runs at once (default 8). Others wait in the queue.
    #[must_use]
    pub fn tasks_at_once(mut self, count: usize) -> Self {
        self.tasks_at_once = count.max(1);
        self
    }

    /// Runs the tasks that are due now, each to its end (attempts that fail are recorded and
    /// tried again later, as usual), and returns how many ran. For tests, and for running
    /// tasks from a scheduler of your own.
    ///
    /// # Errors
    /// If the task table cannot be read or written.
    pub async fn run_due_tasks(&self) -> Result<usize, AdminError> {
        match self.job_runner() {
            Some(jobs) => jobs.tasks.run_due().await,
            None => Ok(0),
        }
    }

    /// The project's jobs and tasks over its database, if it has any.
    fn job_runner(&self) -> Option<crate::jobs::Jobs> {
        (!self.jobs.is_empty() || !self.tasks.is_empty()).then(|| {
            crate::jobs::Jobs::new(
                self.db.clone(),
                self.jobs.clone(),
                self.tasks.clone(),
                self.tasks_at_once,
            )
        })
    }

    fn no_jobs() -> AdminError {
        AdminError::Config("the app has no jobs; add them with App::job".into())
    }

    /// Runs the job called `name` now, whatever its schedule, and records the run, as the
    /// `runjob` command does. The next scheduled run is a period after this one, as after
    /// any other.
    ///
    /// # Errors
    /// [`AdminError::NotFound`] for a job the app does not have, [`AdminError::Conflict`] if a
    /// server is running it at the moment, and the job's own error if it fails.
    pub async fn run_job(&self, name: &str) -> Result<(), AdminError> {
        let jobs = self.job_runner().ok_or_else(Self::no_jobs)?;
        jobs.run_now(name, "command line").await
    }

    /// Runs the jobs that are due now, or that a superuser asked for, each to its end, and
    /// returns their names: what a server does every few seconds. For tests, and for running
    /// jobs from a scheduler of your own.
    ///
    /// # Errors
    /// If the job tables cannot be read or written. A job that fails is recorded as failed,
    /// not returned as an error.
    pub async fn run_due_jobs(&self) -> Result<Vec<String>, AdminError> {
        let jobs = self.job_runner().ok_or_else(Self::no_jobs)?;
        jobs.run_due().await
    }

    /// Runs the jobs as they fall due, without serving requests, until Ctrl-C or the
    /// termination signal; then lets the runs in progress finish, for as long as
    /// [`App::shutdown_timeout`] allows. This is the `jobs` command.
    ///
    /// # Errors
    /// [`AdminError::Config`] if the app has no jobs.
    pub async fn run_jobs(self) -> Result<(), AdminError> {
        let jobs = self.job_runner().ok_or_else(Self::no_jobs)?;
        jobs.run_until(shutdown_signal(), self.shutdown_timeout)
            .await;
        Ok(())
    }

    /// Authentication of your own, such as API keys in a format of yours, tried before the
    /// built-in login tokens, API keys and admin cookie. The function sees each request that
    /// asks who it is from (the REST API, and your routes taking [`CurrentUser`]) and returns:
    ///
    /// - `Ok(Some(Authenticated::account(..)))`: the request is from that account, treated
    ///   like a request with one of its API keys. Add [`Authenticated::access`] to give it
    ///   permissions of its own (a key scoped to some models), and [`Authenticated::data`] to
    ///   hand the handler what you looked up, read with [`CurrentUser::data`].
    /// - `Ok(None)`: not one of yours; the built-in authentication decides.
    /// - `Err(..)`: refused, with that error, such as `403` for a key used from an address
    ///   it is not allowed from.
    ///
    /// Read credentials a browser does not send on its own, such as a header. A request
    /// accepted here is not asked for a CSRF token, so one recognised by a cookie could be
    /// sent by any site the visitor opens, logged in as them.
    ///
    /// ```ignore
    /// app.authenticate_with(move |request| {
    ///     let keys = keys.clone();
    ///     async move {
    ///         let Some(key) = request.headers.get("x-api-key").and_then(|v| v.to_str().ok()) else {
    ///             return Ok(None);
    ///         };
    ///         if !key.starts_with("sk_") {
    ///             return Ok(None);
    ///         }
    ///         let found = keys.check(key, request.address).await?; // your lookup
    ///         Ok(Some(Authenticated::account(found.owner).data(found)))
    ///     }
    /// })
    /// ```
    ///
    /// [`CurrentUser`]: crate::CurrentUser
    /// [`CurrentUser::data`]: crate::CurrentUser::data
    /// [`Authenticated::access`]: crate::Authenticated::access
    /// [`Authenticated::data`]: crate::Authenticated::data
    #[must_use]
    pub fn authenticate_with<F, Fut>(mut self, authenticate: F) -> Self
    where
        F: Fn(crate::AuthRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Option<crate::Authenticated>, AdminError>>
            + Send
            + 'static,
    {
        self.authenticate = Some(Arc::new(move |request| Box::pin(authenticate(request))));
        self
    }

    /// The shape of JSON error bodies, for an API whose clients expect their own.
    ///
    /// By default an error is `{"error": {"code", "message", "field"}}`. The function gets
    /// every error about to be sent as JSON (including `404` and `405` under the API path,
    /// requests under it that extractors such as `Json` refuse, and errors from your own
    /// handlers returning [`ApiError`]) and returns the body to send
    /// instead; status and headers stay as they are.
    ///
    /// ```
    /// # use cadmus::{App, AuthConfig};
    /// # use serde_json::json;
    /// # fn configure(app: App) -> App {
    /// app.error_format(|error| {
    ///     let mut body = error.details.clone();
    ///     body.insert("detail".into(), error.message.into());
    ///     body.insert("code".into(), error.code.into());
    ///     serde_json::Value::Object(body)
    /// })
    /// # }
    /// ```
    ///
    /// The API documentation still describes the built-in shape; change its `Error` schema
    /// with [`DocsConfig::extend`].
    ///
    /// [`ApiError`]: crate::ApiError
    /// [`DocsConfig::extend`]: crate::DocsConfig::extend
    #[must_use]
    pub fn error_format(
        mut self,
        format: impl Fn(&crate::ErrorReply<'_>) -> serde_json::Value + Send + Sync + 'static,
    ) -> Self {
        self.error_format = Some(Arc::new(format));
        self
    }

    /// A time limit of its own for requests whose path starts with `prefix` (whole segments:
    /// `/api/v1` covers `/api/v1/run` but not `/api/v10`), in place of the app-wide one;
    /// `None` for no limit. The longest matching prefix wins.
    ///
    /// The limit covers producing the response, not sending its body, so a streamed response
    /// (Server-Sent Events, a download) or a WebSocket that has been accepted is not cut short
    /// by it.
    ///
    /// ```
    /// # use cadmus::App;
    /// # use std::time::Duration;
    /// # fn configure(app: App) -> App {
    /// app.path_timeout("/api/v1", Some(Duration::from_secs(60)))
    ///     .path_timeout("/api/v1/ws", None)
    /// # }
    /// ```
    #[must_use]
    pub fn path_timeout(mut self, prefix: impl Into<String>, limit: Option<Duration>) -> Self {
        self.path_timeouts
            .push((prefix.into(), limit.filter(|l| !l.is_zero())));
        self
    }

    /// The largest request body accepted under paths starting with `prefix` (whole segments:
    /// `/api/v1` covers `/api/v1/x` but not `/api/v10`), in bytes; `None` for no limit. The
    /// longest matching prefix wins.
    ///
    /// A request that says its body is larger (`Content-Length`) is answered `413` at once,
    /// before anything reads it, in the area's error format (`too_large`); one that turns
    /// out larger is cut off at the limit, whether a handler takes it as `Json`, `Bytes` or
    /// `Multipart` (which then answer `413`) or reads the body as a stream, as a proxy does
    /// (which then gets an error). Paths without a rule keep the limits they have: 2 MiB for extractors in
    /// your routes, and the admin's and file uploads' own.
    ///
    /// ```
    /// # use cadmus::App;
    /// # fn configure(app: App) -> App {
    /// app.path_body_limit("/api", Some(1024 * 1024))
    ///     .path_body_limit("/api/v1/files", Some(25 * 1024 * 1024))
    /// # }
    /// ```
    #[must_use]
    pub fn path_body_limit(mut self, prefix: impl Into<String>, limit: Option<usize>) -> Self {
        self.path_body_limits.push((prefix.into(), limit));
        self
    }

    /// Turns compression on or off for responses whose path starts with `prefix`, whatever
    /// [`App::compress_api`] says; the longest matching prefix wins. Turn it off for paths
    /// that stream, so that nothing waits for a full compressed block before being sent.
    /// Admin pages are never compressed.
    #[must_use]
    pub fn path_compression(mut self, prefix: impl Into<String>, enabled: bool) -> Self {
        self.path_compression.push((prefix.into(), Some(enabled)));
        self
    }

    /// Whether people who open an API address in their browser are sent to the home page
    /// (default: yes, while there is a home page). Turn it off when some addresses under the
    /// API path are meant for browsers, such as links you hand out. Same as
    /// `api.browser_redirect` in the settings.
    #[must_use]
    pub fn browser_redirect(mut self, enabled: bool) -> Self {
        self.browser_redirect = enabled;
        self
    }

    /// How many requests each caller may make; see [`RateLimitSettings`]. On by default.
    ///
    /// [`RateLimitSettings`]: crate::settings::RateLimitSettings
    #[must_use]
    pub fn rate_limit(mut self, settings: crate::settings::RateLimitSettings) -> Self {
        let crate::settings::RateLimitSettings {
            enabled,
            anonymous,
            logged_in,
            admin,
            rules,
        } = settings;
        self.rate_limits = RateLimits {
            enabled,
            anonymous,
            logged_in,
            admin,
            rules,
            ..self.rate_limits.clone()
        };
        self
    }

    /// Decides whom each request counts against, before the built-in rules: return a
    /// [`RateKey`] to count it under that key, with its own allowance if you like, or `None`
    /// to count it as usual (by account, API key or address). For keys of your own, such as
    /// a customer's API keys sharing the allowance of the customer's plan:
    ///
    /// ```ignore
    /// app.rate_limit_by(move |request| {
    ///     let db = db.clone();
    ///     async move {
    ///         let key = request.headers.get("x-api-key")?.to_str().ok()?.to_owned();
    ///         let owner = plans::owner_of_key(&db, &key).await.ok()??; // your lookup
    ///         Some(RateKey::new(format!("owner:{}", owner.id)).rate(owner.plan_rate))
    ///     }
    /// })
    /// ```
    ///
    /// It runs for every request the limits apply to, so keep it quick: cache what it reads.
    ///
    /// [`RateKey`]: crate::RateKey
    #[must_use]
    pub fn rate_limit_by<F, Fut>(mut self, identify: F) -> Self
    where
        F: Fn(crate::RateRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<crate::RateKey>> + Send + 'static,
    {
        self.rate_limits.identify = Some(Arc::new(move |request| Box::pin(identify(request))));
        self
    }

    /// Every request also counts against an allowance of its client address, checked
    /// first, before any credential is looked at: a flood from one address is refused
    /// before it reaches an API key lookup, your [`App::rate_limit_by`] function or the
    /// database. The caller's own allowance (its account, key or plan) still applies after
    /// it. Not for the admin's pages, which have limits of their own, nor for requests whose
    /// address is unknown. Off by default.
    ///
    /// ```ignore
    /// app.rate_limit_per_address(Rate::per_minute(300))
    /// ```
    #[must_use]
    pub fn rate_limit_per_address(mut self, rate: crate::Rate) -> Self {
        self.rate_limits.per_address = Some(rate);
        self
    }

    /// The names of the headers that tell callers their allowance (default `RateLimit-Limit`,
    /// `RateLimit-Remaining` and `RateLimit-Reset`), such as `X-RateLimit-Limit`, ... for
    /// clients that expect those. Browser apps on other origins can read them too.
    ///
    /// # Errors
    /// [`AdminError::Config`] if a name is not a valid header name.
    pub fn rate_limit_headers(
        mut self,
        limit: &str,
        remaining: &str,
        reset: &str,
    ) -> Result<Self, AdminError> {
        let name = |text: &str| {
            axum::http::HeaderName::from_bytes(text.to_ascii_lowercase().as_bytes())
                .map_err(|_| AdminError::Config(format!("`{text}` is not a header name")))
        };
        self.rate_limits.headers = Arc::new([name(limit)?, name(remaining)?, name(reset)?]);
        Ok(self)
    }

    /// What happens while the [`RateLimitStore`] fails, as when a shared store's server is
    /// down: let requests through (the default), count in memory, or refuse them.
    ///
    /// [`RateLimitStore`]: crate::RateLimitStore
    #[must_use]
    pub fn rate_limit_store_down(mut self, then: crate::StoreDown) -> Self {
        self.rate_limits.store_down = then;
        self
    }

    /// Where request counters are kept (default: this process's memory, [`MemoryStore`]).
    /// With several instances behind a load balancer, give them a shared store, such as one
    /// over Redis, so that a caller's requests count together; see Rate limits in the guide.
    ///
    /// [`MemoryStore`]: crate::MemoryStore
    #[must_use]
    pub fn rate_limit_store(mut self, store: impl RateLimitStore + 'static) -> Self {
        self.rate_limits.store = Arc::new(store);
        self.rate_limits.leases = true;
        self
    }

    /// Where login attempts are counted (default: this process's memory). With several
    /// copies of the server, give them a shared store so that the limit of
    /// `auth.login_max_attempts` holds across all of them: [`DatabaseLoginStore`] uses the
    /// app's own database, and any store of your own can implement [`LoginAttemptStore`].
    ///
    /// [`DatabaseLoginStore`]: crate::DatabaseLoginStore
    /// [`LoginAttemptStore`]: crate::LoginAttemptStore
    #[must_use]
    pub fn login_attempt_store(mut self, store: impl crate::LoginAttemptStore + 'static) -> Self {
        self.login_store = Some(Arc::new(store));
        self
    }

    /// A permission policy of your own: code that decides who may do what to which record,
    /// for the admin, the REST API and [`crate::CurrentUser::can`]. Without one, the
    /// permissions given to accounts and groups decide, as before; a policy is handed what
    /// they say and can keep, widen or narrow it. See [`crate::Policy`].
    #[must_use]
    pub fn policy(mut self, policy: impl crate::Policy) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// Keeps cached values in `store` instead of what `cache.url` says (this process's memory
    /// by default), with keys starting with `prefix`.
    #[must_use]
    pub fn cache_store(mut self, store: impl crate::CacheStore, prefix: &str) -> Self {
        self.cache = crate::Cache::new(store, prefix);
        self
    }

    /// The app's cache, for jobs, tasks and commands; handlers take [`crate::Cache`] as an
    /// argument instead.
    #[must_use]
    pub fn cache(&self) -> crate::Cache {
        self.cache.clone()
    }

    /// What happens to logins while the [`LoginAttemptStore`] fails: count them in this
    /// process's memory (the default, [`StoreDown::Memory`]), refuse them
    /// ([`StoreDown::Refuse`]), or let them through uncounted ([`StoreDown::Allow`], which
    /// leaves passwords open to guessing for as long as the store is down).
    ///
    /// [`LoginAttemptStore`]: crate::LoginAttemptStore
    /// [`StoreDown::Memory`]: crate::StoreDown::Memory
    /// [`StoreDown::Refuse`]: crate::StoreDown::Refuse
    /// [`StoreDown::Allow`]: crate::StoreDown::Allow
    #[must_use]
    pub fn login_attempt_store_down(mut self, then: crate::StoreDown) -> Self {
        self.login_store_down = then;
        self
    }

    /// Lets pages served from these origins (e.g. `https://app.example.com`) call the app
    /// from a browser; `*` allows every origin. By default no cross-origin access is allowed.
    ///
    /// Browser clients send the bearer token; cookies are never accepted across origins.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if an entry is not an origin.
    pub fn cors_origins<I, S>(mut self, origins: I) -> Result<Self, AdminError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut all = Vec::new();
        for origin in origins {
            all.extend(server::parse_origins(origin.as_ref())?);
        }
        self.cors_origins = all;
        Ok(self)
    }

    /// Serves the metrics at `path` (e.g. `/metrics`) in the Prometheus text format: requests
    /// by route and status and how long they took, job runs, database connections, and the
    /// project's own (see [`crate::metrics`]). Same as `server.metrics_path` in the settings.
    /// Protect it with [`App::metrics_token`] unless only your network can reach it.
    #[must_use]
    pub fn metrics(mut self, path: impl Into<String>) -> Self {
        self.metrics_path = Some(path.into());
        self
    }

    /// The token scrapers must send, as `Authorization: Bearer <token>`, to read the metrics.
    /// Same as `server.metrics_token` in the settings.
    #[must_use]
    pub fn metrics_token(mut self, token: impl Into<String>) -> Self {
        self.metrics_token = Some(token.into());
        self
    }

    /// A cross-origin rule for paths starting with `prefix` (whole segments: `/api/v1` covers
    /// `/api/v1/x` but not `/api/v10`), in place of [`App::cors_origins`]; the longest
    /// matching prefix wins. See [`crate::Cors`].
    #[must_use]
    pub fn path_cors(mut self, prefix: impl Into<String>, rule: crate::Cors) -> Self {
        self.cors_paths.push((prefix.into(), rule));
        self
    }

    /// The keys that encrypt the models' encrypted fields
    /// ([`ModelOptions::encrypted_fields`]): the first encrypts, and every one decrypts, so
    /// to rotate, put a new key first, run the `reencrypt` command, then remove the old one.
    /// Each is at least 32 bytes (`cadmus secret` prints one). Keep them apart from the
    /// secret key, and back them up: without them, encrypted values are lost.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if there are none, or one is short or repeated.
    pub fn encryption_keys<S: AsRef<[u8]>>(
        self,
        keys: impl IntoIterator<Item = S>,
    ) -> Result<Self, AdminError> {
        self.cipher.set(crate::FieldCipher::new(keys)?);
        Ok(self)
    }

    /// What encrypts and decrypts encrypted fields, for jobs and commands of your own;
    /// `None` without [`App::encryption_keys`]. Routes take it as an extractor.
    #[must_use]
    pub fn field_cipher(&self) -> Option<crate::FieldCipher> {
        self.cipher.get()
    }

    /// Registers a SeaORM entity: its table is managed by `migrate`, and it appears in the
    /// admin and the REST API.
    #[must_use]
    pub fn model<E>(mut self, options: ModelOptions) -> Self
    where
        E: EntityTrait,
        E::Model: IntoActiveModel<E::ActiveModel>,
        E::ActiveModel: ActiveModelBehavior + Send,
    {
        // Link tables of many-to-many fields come after the model, as they point to it.
        let links: Vec<_> = options
            .many_to_many
            .iter()
            .map(|m| m.link.clone())
            .collect();
        let checks = options.checks.clone();
        let indexes = options.indexes.clone();
        let resource = SeaOrmResource::<E>::new(self.db.clone())
            .options(options)
            .audit(self.audit.clone())
            .cipher(self.cipher.clone());
        self.resources.push(Arc::new(resource));
        self.schema
            .push(Box::new(|builder| builder.register(E::default())));
        self.tables.push(Box::new(move || {
            let mut entity = table_of::<E>()?;
            let table = &mut entity.table;
            for (name, condition) in &checks {
                table.checks.push(crate::migrations::Check::new(
                    name.clone(),
                    condition.clone(),
                ));
            }
            for index in &indexes {
                if let Some(missing) = index.columns.iter().find(|c| table.find(c).is_none()) {
                    return Err(format!(
                        "index `{}` on `{}`: there is no column `{missing}`",
                        index.name, table.name
                    ));
                }
                table.indexes.push(index.clone());
            }
            Ok(entity)
        }));
        for link in links {
            let schema_link = link.clone();
            self.schema
                .push(Box::new(move |builder| schema_link.register(builder)));
            self.tables.push(Box::new(move || link.table()));
        }
        self
    }

    /// Keeps the project's tables with versioned migrations: `migrate` applies these (written
    /// by `makemigrations` into `src/migrations/`) instead of syncing tables to the models.
    ///
    /// ```ignore
    /// mod migrations;
    ///
    /// App::from_settings(settings).await?
    ///     .migrations(migrations::all())
    ///     .model::<post::Entity>(ModelOptions::new())
    /// ```
    #[must_use]
    pub fn migrations(mut self, migrations: Vec<Migration>) -> Self {
        self.migrations = Some(migrations);
        self
    }

    /// Registers a resource that is not a SeaORM entity (admin and API only; no table).
    #[must_use]
    pub fn resource(mut self, resource: impl Resource + 'static) -> Self {
        self.resources.push(Arc::new(resource));
        self
    }

    /// Adds your own axum routes next to the generated ones.
    ///
    /// They are public unless a handler takes [`crate::CurrentUser`], which answers `401` to
    /// requests that are not logged in and tells the handler who sent the rest.
    #[must_use]
    pub fn routes(mut self, routes: Router) -> Self {
        self.routes = self.routes.merge(routes);
        self
    }

    /// Adds your own routes, documented automatically in the API documentation next to the
    /// generated endpoints: what each handler takes and answers with is read from its
    /// arguments and return type. See [`crate::routing`].
    ///
    /// ```ignore
    /// use cadmus::routing::{ApiRoutes, get, post};
    ///
    /// app.api_routes(
    ///     ApiRoutes::new()
    ///         .tag("Quotes")
    ///         .route("/quotes", post(create_quote))
    ///         .route("/quotes/{id}", get(show_quote).delete(cancel_quote)),
    /// )
    /// ```
    ///
    /// As with [`App::routes`], they are public unless a handler takes
    /// [`crate::CurrentUser`].
    #[must_use]
    pub fn api_routes(mut self, routes: crate::routing::ApiRoutes) -> Self {
        let (router, documented) = routes.into_parts();
        self.routes = self.routes.merge(router);
        self.documented.extend(documented);
        self
    }

    /// Brings the database up to date: applies the built-in tables' migrations, then the
    /// project's (see [`App::migrations`]). A project without migrations has its tables
    /// created or extended to match the models instead, as with SeaORM's schema sync.
    ///
    /// # Errors
    /// Returns [`AdminError::Migration`] if a migration fails (it is rolled back where the
    /// database allows), and [`AdminError::Db`] if the database cannot be reached.
    pub async fn migrate(&self) -> Result<(), AdminError> {
        for event in self.migrate_to(None, false).await? {
            if matches!(event, MigrationEvent::Unmigrated(_)) {
                tracing::warn!("{event}");
            } else {
                tracing::info!("{event}");
            }
        }
        Ok(())
    }

    /// Like [`App::migrate`], but moves the project to `target`: a migration name or its
    /// number (`0002`), whose later migrations are rolled back, or `zero` to roll back all.
    /// With `fake`, the project's migrations are recorded or forgotten without running them.
    ///
    /// # Errors
    /// As [`App::migrate`]; also [`AdminError::Config`] for an unknown target.
    pub async fn migrate_to(
        &self,
        target: Option<&str>,
        fake: bool,
    ) -> Result<Vec<MigrationEvent>, AdminError> {
        // One `migrate` at a time, even when every copy of the server runs it at startup.
        let lock = crate::migrations::lock::MigrationLock::take(&self.db, self.migration_lock_wait)
            .await?;
        let result = lock.guard(self.migrate_locked(target, fake)).await;
        lock.release().await;
        result
    }

    /// Writes an audit entry for a change a command made to an account, if the log is on.
    async fn command_change(
        &self,
        username: &str,
        action: &str,
        details: &[(&str, serde_json::Value)],
    ) {
        if self.audit.is_on() {
            crate::login_log::account_change(&self.db, username, action, details, None, "system")
                .await;
        }
    }

    /// How long `migrate` waits for another `migrate` to finish before giving up (default
    /// ten minutes). While one runs, it holds a lock in the database (the table
    /// `cadmus_migration_lock`); if it stops without letting go, the lock expires after a
    /// minute.
    #[must_use]
    pub fn migration_lock_wait(mut self, wait: std::time::Duration) -> Self {
        self.migration_lock_wait = wait;
        self
    }

    async fn migrate_locked(
        &self,
        target: Option<&str>,
        fake: bool,
    ) -> Result<Vec<MigrationEvent>, AdminError> {
        let mut events = Vec::new();
        runner::ensure_history(&self.db).await?;
        for app in self.builtin_apps() {
            let migrations = app.migrations.len();
            runner::forward(&self.db, &app, migrations, false, &mut events).await?;
        }
        let Some(list) = &self.migrations else {
            if target.is_some() || fake {
                return Err(AdminError::Config(
                    "the project has no migrations; run makemigrations first".into(),
                ));
            }
            if !self.schema.is_empty() {
                let mut builder = self.db.get_schema_builder();
                for step in &self.schema {
                    builder = step(builder);
                }
                builder.sync(&self.db).await?;
                events.push(MigrationEvent::Synced);
            }
            return Ok(events);
        };
        check_names(list)?;
        let keep = match target {
            None => list.len(),
            Some(target) => find_target(list, target)?,
        };
        let app = AppMigrations {
            label: "app",
            migrations: list,
            legacy: None,
        };
        runner::backward(&self.db, &app, keep, fake, &mut events).await?;
        runner::forward(&self.db, &app, keep, fake, &mut events).await?;
        if keep == list.len() {
            let changes = self.pending_changes()?;
            if !changes.is_empty() {
                events.push(MigrationEvent::Unmigrated(changes));
            }
        }
        Ok(events)
    }

    /// The built-in apps with migrations: accounts always, uploads when configured.
    fn builtin_apps(&self) -> Vec<AppMigrations<'static>> {
        let leak =
            |list: Vec<Migration>| -> &'static [Migration] { Box::leak(list.into_boxed_slice()) };
        let db = self.db.clone();
        let auth_sync: LegacySync<'static> = Box::new(move || {
            let db = db.clone();
            Box::pin(async move {
                crate::users::register_schema(db.get_schema_builder())
                    .sync(&db)
                    .await
            })
        });
        let mut apps = vec![AppMigrations {
            label: "auth",
            migrations: leak(builtin::auth()),
            legacy: Some((crate::tables::name("auth_user"), auth_sync)),
        }];
        if self.uploads.is_some() {
            let db = self.db.clone();
            let uploads_sync: LegacySync<'static> = Box::new(move || {
                let db = db.clone();
                Box::pin(async move {
                    Uploads::register_schema(db.get_schema_builder())
                        .sync(&db)
                        .await
                })
            });
            apps.push(AppMigrations {
                label: "uploads",
                migrations: leak(builtin::uploads()),
                legacy: Some((crate::tables::name("storage_file"), uploads_sync)),
            });
        }
        if !self.jobs.is_empty() || !self.tasks.is_empty() {
            apps.push(AppMigrations {
                label: "jobs",
                migrations: leak(builtin::jobs()),
                legacy: None,
            });
        }
        if self.audit.is_on() {
            apps.push(AppMigrations {
                label: "audit",
                migrations: leak(builtin::audit()),
                legacy: None,
            });
        }
        apps
    }

    /// Writes a model file into `models_dir` for each table of the database that has no
    /// model (or for the tables named in `only`), and registers it in `models_dir/mod.rs` at
    /// its `// cadmus:` markers, as `cadmus generate model` does. Existing files are left
    /// alone. Returns the tables it wrote models for. This is the `inspectdb` command.
    ///
    /// # Errors
    /// [`AdminError::NotFound`] for a table in `only` that does not exist,
    /// [`AdminError::Config`] if `mod.rs` is missing or has lost its markers, and
    /// [`AdminError::Db`] or [`AdminError::Io`] if reading the schema or writing fails.
    pub async fn inspect_tables(
        &self,
        models_dir: &std::path::Path,
        only: &[String],
    ) -> Result<Vec<String>, AdminError> {
        self.inspectdb(Some(models_dir), only).await
    }

    /// `inspectdb`: with no `dir`, prints the models instead of writing them.
    async fn inspectdb(
        &self,
        dir: Option<&std::path::Path>,
        only: &[String],
    ) -> Result<Vec<String>, AdminError> {
        let mut known: Vec<String> = crate::tables::BUILT_IN
            .iter()
            .map(|base| crate::tables::name(base).to_owned())
            .collect();
        known.push(crate::migrations::runner::HISTORY.to_owned());
        known.push(crate::migrations::lock::LOCK.to_owned());
        let modelled: Vec<String> = self
            .model_tables()?
            .into_iter()
            .map(|t| t.table.name)
            .collect();
        let all = crate::inspect::tables(&self.db).await?;
        for name in only {
            if !all.iter().any(|t| &t.name == name) {
                return Err(AdminError::NotFound(format!("table `{name}`")));
            }
        }
        let chosen: Vec<_> = all
            .into_iter()
            .filter(|t| {
                if only.is_empty() {
                    !known.contains(&t.name) && !modelled.contains(&t.name)
                } else {
                    only.contains(&t.name)
                }
            })
            .collect();
        if chosen.is_empty() {
            println!("no tables without a model");
            return Ok(Vec::new());
        }
        let mut models = modelled.clone();
        models.extend(chosen.iter().map(|t| t.name.clone()));

        let index = dir.map(|dir| dir.join("mod.rs"));
        let mut registry = match &index {
            None => None,
            Some(index) => Some(std::fs::read_to_string(index).map_err(|_| {
                AdminError::Config(format!(
                    "{} not found: run this in a project made by `cadmus new`, or use --dry-run",
                    index.display()
                ))
            })?),
        };
        if let (Some(text), Some(index)) = (&registry, &index)
            && (!text.contains(MODULES_MARKER) || !text.contains(MODELS_MARKER))
        {
            return Err(AdminError::Config(format!(
                "{} has lost its `// cadmus:` marker comments",
                index.display()
            )));
        }
        let mut written = Vec::new();
        for table in &chosen {
            let valid_module = table
                .name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase())
                && table
                    .name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !valid_module {
                println!("skipped `{}`: not a valid module name", table.name);
                continue;
            }
            let crate::inspect::Model {
                code,
                options,
                notes,
            } = crate::inspect::render(table, &models);
            let registration = format!(
                ".model::<{}::Entity>(cadmus::ModelOptions::new(){options})",
                table.name
            );
            let (Some(text), Some(dir)) = (registry.as_mut(), dir) else {
                println!(
                    "// ---- src/models/{}.rs\n{code}\n// ---- registered in src/models/mod.rs\n    {registration}\n",
                    table.name
                );
                continue;
            };
            let path = dir.join(format!("{}.rs", table.name));
            if path.exists() {
                println!("skipped `{}`: {} exists", table.name, path.display());
                continue;
            }
            std::fs::write(&path, code)?;
            *text = text.replacen(
                MODULES_MARKER,
                &format!("pub mod {};\n{MODULES_MARKER}", table.name),
                1,
            );
            *text = text.replacen(
                MODELS_MARKER,
                &format!("{registration}\n    {MODELS_MARKER}"),
                1,
            );
            println!("wrote {}", path.display());
            for note in notes {
                println!("  check: {note}");
            }
            written.push(table.name.clone());
        }
        if let (Some(text), Some(index)) = (registry, index)
            && !written.is_empty()
        {
            std::fs::write(index, text)?;
        }
        Ok(written)
    }

    /// The registered models' tables, leaving out the built-in ones.
    fn model_tables(&self) -> Result<Vec<EntityTable>, AdminError> {
        let mut builtin_names: Vec<String> = Vec::new();
        for tables in [
            builtin::auth_tables(),
            builtin::upload_tables(),
            builtin::job_tables(),
            builtin::audit_tables(),
        ] {
            builtin_names.extend(
                tables
                    .map_err(AdminError::Migration)?
                    .into_iter()
                    .map(|t| t.table.name),
            );
        }
        let mut tables: Vec<EntityTable> = Vec::new();
        for step in &self.tables {
            let table = step().map_err(AdminError::Migration)?;
            if !builtin_names.contains(&table.table.name)
                && !tables.iter().any(|t| t.table.name == table.table.name)
            {
                tables.push(table);
            }
        }
        Ok(tables)
    }

    fn model_changes(&self, questions: &mut dyn Questions) -> Result<Vec<Operation>, AdminError> {
        let state = State::after(self.migrations.as_deref().unwrap_or_default())
            .map_err(AdminError::Migration)?;
        diff(&state, &self.model_tables()?, questions).map_err(AdminError::Migration)
    }

    /// The changes to the models that no migration makes yet, one line each; empty when the
    /// migrations are up to date.
    ///
    /// # Errors
    /// Returns [`AdminError::Migration`] if a model or migration cannot be read.
    pub fn pending_changes(&self) -> Result<Vec<String>, AdminError> {
        Ok(describe(&self.model_changes(&mut Detect)?))
    }

    /// Writes a migration for the model changes into `dir` (normally `src/migrations`) and
    /// rewrites its `mod.rs`, as `makemigrations` does without asking questions: nothing is
    /// taken as renamed. Returns `None` when there is nothing to do.
    ///
    /// # Errors
    /// Returns [`AdminError::Migration`] if the change needs an answer (a value for existing
    /// rows) or the files in `dir` are not the migrations the app was built with, and
    /// [`AdminError::Io`] if the files cannot be written.
    pub fn make_migration(
        &self,
        dir: impl AsRef<std::path::Path>,
        name: Option<&str>,
    ) -> Result<Option<NewMigration>, AdminError> {
        self.make(dir.as_ref(), name, false, &mut Answers::new(true))
    }

    fn make(
        &self,
        dir: &std::path::Path,
        name: Option<&str>,
        empty: bool,
        questions: &mut dyn Questions,
    ) -> Result<Option<NewMigration>, AdminError> {
        let registered = self.migrations.as_deref().unwrap_or_default();
        let loaded: Vec<String> = registered
            .iter()
            .map(|m| format!("m{}", m.name()))
            .collect();
        let on_disk = migration_modules(dir)?;
        if on_disk != loaded {
            let message = if self.migrations.is_none() {
                format!(
                    "{} has migrations, but the app does not load them: add `mod migrations;` \
                     to main.rs and `.migrations(migrations::all())` to the App",
                    dir.display()
                )
            } else {
                format!(
                    "the files in {} ({}) are not the migrations the app was built with ({}); \
                     check that its mod.rs lists every file, and build again",
                    dir.display(),
                    on_disk.join(", "),
                    loaded.join(", ")
                )
            };
            return Err(AdminError::Migration(message));
        }
        check_names(registered)?;
        let operations = if empty {
            Vec::new()
        } else {
            self.model_changes(questions)?
        };
        if operations.is_empty() && !empty {
            return Ok(None);
        }
        let number = registered
            .iter()
            .filter_map(Migration::number)
            .max()
            .unwrap_or(0)
            + 1;
        let suffix = match name {
            Some(name) => slug(name),
            None => auto_name(registered.is_empty(), &operations),
        };
        let full = format!("{number:04}_{suffix}");
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("m{full}.rs"));
        std::fs::write(&path, render_migration(&full, &operations))?;
        let mut modules = loaded;
        modules.push(format!("m{full}"));
        std::fs::write(dir.join("mod.rs"), render_list(&modules))?;
        Ok(Some(NewMigration {
            name: full,
            path,
            changes: describe(&operations),
        }))
    }

    /// The records of these models (all of them if `models` is empty) as a JSON document,
    /// as the `dump` command writes it: each column as stored, encrypted values still
    /// sealed. Models come after those their foreign keys point to. The built-in accounts
    /// and groups are not models here, so they are never in it.
    ///
    /// # Errors
    /// [`AdminError::Config`] for a name that is not a model, and [`AdminError::Db`] if the
    /// database cannot be read.
    pub async fn dump_data(&self, models: &[String]) -> Result<serde_json::Value, AdminError> {
        crate::dump::dump(&self.resources, models).await
    }

    /// Writes a document made by [`App::dump_data`] (or the `dump` command), as the `load`
    /// command does: in one transaction, a row whose primary key exists replaces it, the
    /// others are added with their keys. Returns what was written to each model. With
    /// `check`, everything is undone at the end.
    ///
    /// Rows go straight to the tables: save hooks do not run and the audit log does not
    /// record them. Encrypted values open only with the key that sealed them, so the
    /// database loaded into needs that key among its `encryption_keys`.
    ///
    /// # Errors
    /// [`AdminError::BadInput`] if the document is not a dump or a row is refused (the field
    /// is `model.column`), [`AdminError::Config`] for a model the app does not have.
    pub async fn load_data(
        &self,
        document: &serde_json::Value,
        check: bool,
    ) -> Result<Vec<(String, crate::Loaded)>, AdminError> {
        Ok(
            crate::dump::load(&self.db, &self.resources, document, check)
                .await?
                .into_iter()
                .map(|m| (m.model, m.loaded))
                .collect(),
        )
    }

    /// The OpenAPI description of the REST API as JSON, as served at `openapi.json`. Use it
    /// to generate clients without starting the server.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the configuration is inconsistent, or if the
    /// documentation is turned off.
    pub fn openapi(&self) -> Result<serde_json::Value, AdminError> {
        self.admin()?
            .openapi()
            .cloned()
            .ok_or_else(|| AdminError::Config("the API documentation is turned off".into()))
    }

    /// The groups `auth.signup_groups` names that the built-in accounts do not have.
    async fn missing_signup_groups(&self) -> Result<Vec<String>, AdminError> {
        let wanted = &self.auth.methods.signup_groups;
        if wanted.is_empty() || !self.builtin_users {
            return Ok(Vec::new());
        }
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let existing: Vec<String> = crate::users::group::Entity::find()
            .filter(crate::users::group::Column::Name.is_in(wanted.iter().cloned()))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|g| g.name)
            .collect();
        Ok(wanted
            .iter()
            .filter(|name| !existing.contains(name))
            .cloned()
            .collect())
    }

    /// The admin and API as configured so far.
    fn admin(&self) -> Result<Admin, AdminError> {
        self.admin_with(self.docs.clone())
    }

    /// The admin and API, with these documentation settings.
    fn admin_with(&self, docs: DocsConfig) -> Result<Admin, AdminError> {
        let mut builder = Admin::builder()
            .mailer_shared(self.mailer.clone())
            .email_templates(Arc::clone(&self.email_templates))
            .settings(self.settings.clone())
            .docs(docs)
            .auth_shared(self.auth.clone(), Arc::clone(&self.users))
            .rate_limits(self.rate_limits.clone())
            .login_store(self.login_store.clone(), self.login_store_down)
            .policy(self.policy.clone())
            .error_format_shared(self.error_format.clone())
            .authenticate_shared(self.authenticate.clone())
            .jobs(self.job_runner())
            .audit(self.audit.is_on().then(|| self.db.clone()))
            .data(self.data_page.then(|| self.db.clone()))
            .documented(self.documented.clone())
            .cipher(self.cipher.clone())
            .pages_shared(self.pages.clone(), self.dashboard.clone());
        for (mount, more) in &self.more_docs {
            builder = builder.docs_at(mount.clone(), more.clone());
        }
        if let Some(impersonation) = &self.impersonation {
            builder = builder.impersonation(impersonation.clone());
        }
        if let Some(base) = &self.admin_base {
            builder = builder.base_path(base.clone());
        }
        if let Some(base) = &self.api_base {
            builder = builder.api_base_path(base.clone());
        }
        if let Some(uploads) = &self.uploads {
            builder = builder.uploads(uploads.clone());
        }
        if self.builtin_users {
            builder = builder.accounts(self.db.clone());
        }
        for resource in &self.resources {
            builder = builder.register_shared(Arc::clone(resource));
        }
        builder.build()
    }

    /// The complete router: admin, REST API and your own routes.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the configuration is inconsistent (see
    /// [`crate::AdminBuilder::build`]).
    pub fn router(&self) -> Result<Router, AdminError> {
        let admin = self.admin()?;

        // From the inside out. The time limit covers everything except file transfers.
        let mut router = admin.page_routes();
        if self.home.is_enabled() {
            let home = Arc::new(Home::new(
                self.home.clone(),
                Arc::clone(&admin.state),
                self.db.clone(),
            ));
            // A fallback rather than a route, so that a `/` route of the application wins.
            router = router.fallback(move |request| home::fallback(Arc::clone(&home), request));
        }
        let mut router = router.merge(admin.identify(self.routes.clone()));
        if self.request_timeout.is_some() || !self.path_timeouts.is_empty() {
            let limits = Arc::new(server::PathRules {
                default: self.request_timeout,
                rules: self.path_timeouts.clone(),
            });
            router = router.layer(middleware::from_fn_with_state(limits, server::timeout));
        }
        if let Some(uploads) = admin.upload_routes() {
            router = router.merge(uploads);
        }
        if !self.path_body_limits.is_empty() {
            let limits = Arc::new(server::PathRules {
                default: None,
                rules: self
                    .path_body_limits
                    .iter()
                    .map(|(prefix, limit)| (prefix.clone(), Some(*limit)))
                    .collect(),
            });
            router = router.layer(middleware::from_fn_with_state(limits, server::body_limit));
        }
        // Handlers and the route cache find the cache here.
        router = router.layer(axum::Extension(self.cache.clone()));
        // Errors, including the time limit's, are put into the format of their area.
        router = admin.handle_errors(router);
        // Outside the error handling, so that the allowance headers survive it; a refusal is
        // put into the format of its area here.
        router = router.layer(middleware::from_fn_with_state(
            Arc::clone(&admin.state),
            rate_limit::middleware,
        ));
        // Outside that, so that what is compressed is what is sent.
        let compressing = self.compress_api
            || self
                .path_compression
                .iter()
                .any(|(_, on)| *on == Some(true));
        if compressing {
            let rules = Arc::new(server::CompressionRules {
                api_base: base_path(self.api_base.clone(), "/api")?,
                admin_base: admin.state.base.clone(),
                api: self.compress_api,
                paths: server::PathRules {
                    default: None,
                    rules: self.path_compression.clone(),
                },
            });
            router = router
                .layer(middleware::from_fn_with_state(rules, server::mark_api))
                .layer(server::compression());
        }
        if let Some(max_age) = self.hsts {
            let value =
                axum::http::HeaderValue::from_str(&format!("max-age={}", max_age.as_secs()))
                    .expect("digits are a valid header value");
            router = router.layer(middleware::from_fn_with_state(value, server::hsts));
        }
        // Outside that, so that error responses carry the cross-origin headers too and
        // preflight requests are answered before anything asks for a login.
        let everywhere = crate::Cors::with_origins(self.cors_origins.clone());
        if !self.cors_paths.is_empty() {
            let rules =
                crate::cors::rules(&everywhere, &self.cors_paths, &self.rate_limits.headers)?;
            router = router.layer(middleware::from_fn_with_state(
                Arc::new(rules),
                crate::cors::by_path,
            ));
        } else if let Some(layer) = everywhere.layer(&self.rate_limits.headers)? {
            router = router.layer(layer);
        }
        // Outside the rate limits and the cross-origin rules, so scrapers are never refused
        // by them; requests are counted with what those layers answered.
        if let Some(path) = &self.metrics_path {
            let admin_base = &admin.state.base;
            let api_base = base_path(self.api_base.clone(), "/api")?;
            let under = |base: &str| path == base || path.starts_with(&format!("{base}/"));
            if !path.starts_with('/') || under(admin_base) || under(&api_base) {
                return Err(AdminError::Config(format!(
                    "metrics path `{path}`: it must start with `/` and be outside the admin and \
                     the API"
                )));
            }
            if self.metrics_token.is_none() {
                tracing::warn!(
                    %path,
                    "the metrics can be read by anyone who can reach the server; set a token \
                     (server.metrics_token) unless only your network can"
                );
            }
            crate::metrics::started();
            let endpoint = Arc::new(crate::metrics::Endpoint::new(
                self.metrics_token.as_deref(),
                self.db.clone(),
            ));
            router = router
                .route(
                    path,
                    axum::routing::get(crate::metrics::serve).with_state(endpoint),
                )
                .layer(middleware::from_fn(crate::metrics::http));
        }
        // After the metrics, so that probes are not counted; outside the rate limits, so
        // that a load balancer asking often is never refused.
        if let Some(path) = &self.health_path {
            let admin_base = &admin.state.base;
            let api_base = base_path(self.api_base.clone(), "/api")?;
            let under = |base: &str| path == base || path.starts_with(&format!("{base}/"));
            if !path.starts_with('/') || under(admin_base) || under(&api_base) {
                return Err(AdminError::Config(format!(
                    "health path `{path}`: it must start with `/` and be outside the admin and \
                     the API"
                )));
            }
            let health = Arc::new(crate::health::Health {
                db: self.db.clone(),
                stopping: Arc::clone(&self.stopping),
                checks: self.health_checks.clone(),
            });
            router = router.route(
                path,
                axum::routing::get(crate::health::serve).with_state(health),
            );
        }
        if self.home.is_enabled() && self.browser_redirect {
            let api = base_path(self.api_base.clone(), "/api")?;
            let mut pages: Vec<String> = if self.docs.is_enabled() {
                ["docs", "redoc", "openapi.json"]
                    .iter()
                    .map(|page| format!("{api}/{page}"))
                    .collect()
            } else {
                Vec::new()
            };
            for (mount, more) in &self.more_docs {
                if more.is_enabled() {
                    let mount = mount.trim_end_matches('/');
                    pages.extend(
                        ["docs", "redoc", "openapi.json"]
                            .iter()
                            .map(|page| format!("{mount}/{page}")),
                    );
                }
            }
            let rules = Arc::new(server::BrowserRedirect {
                api_base: api,
                pages,
            });
            router = router.layer(middleware::from_fn_with_state(
                rules,
                server::browser_redirect,
            ));
        }
        // Outermost, to log the response that is actually sent; the request id around it, so
        // that this line and every other one for the request carry it.
        Ok(router
            .layer(middleware::from_fn(server::access_log))
            .layer(middleware::from_fn(crate::request_id::middleware)))
    }

    /// Serves the app until Ctrl-C.
    ///
    /// # Errors
    /// Returns [`AdminError::Io`] if the address cannot be bound or the server fails.
    pub async fn serve(self) -> Result<(), AdminError> {
        let router = self.router()?;
        let listener = crate::connections::listen(&self.bind).await?;
        println!("listening on http://{}", listener.local_addr()?);
        let limits = crate::connections::Limits {
            max: crate::connections::fit_connections(self.max_connections),
            header_timeout: self.header_timeout,
            idle_timeout: self.idle_timeout,
            shutdown_timeout: self.shutdown_timeout,
        };
        let stopping = Arc::clone(&self.stopping);
        let delay = self.shutdown_delay;
        let shutdown = futures_util::FutureExt::shared(Box::pin(async move {
            shutdown_signal().await;
            stopping.store(true, std::sync::atomic::Ordering::Relaxed);
            if !delay.is_zero() {
                println!(
                    "still taking requests for {}, with the health endpoint answering 503",
                    crate::jobs::humantime(delay)
                );
                tokio::time::sleep(delay).await;
            }
        }));
        let jobs = self
            .job_runner()
            .filter(|_| self.jobs_in_server)
            .map(|jobs| tokio::spawn(jobs.run_until(shutdown.clone(), self.shutdown_timeout)));
        crate::connections::serve(listener, router, limits, shutdown).await;
        if let Some(jobs) = jobs {
            let _ = jobs.await;
        }
        Ok(())
    }

    /// Runs the management command given on the command line
    /// (`serve`, `makemigrations`, `migrate`, `showmigrations`, `inspectdb`, `sqlmigrate`, `createsuperuser`,
    /// `changepassword`, `promote`, `totp`, `apikey`, `openapi`, `routes`, `check`, `runjob`,
    /// `jobs`).
    ///
    /// # Errors
    /// Returns whatever the chosen command fails with.
    pub async fn run(self) -> Result<(), AdminError> {
        self.run_from(std::env::args_os()).await
    }

    /// [`App::run`] with these arguments instead of the command line's; the first is the
    /// program's name, as in `std::env::args`.
    ///
    /// # Errors
    /// Returns whatever the chosen command fails with. Malformed arguments and `--help` print
    /// their message and end the process, as on the command line.
    pub async fn run_from<I, T>(self, args: I) -> Result<(), AdminError>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut cli = Cli::command();
        for (name, about, _) in &self.commands {
            // clap keeps `&'static str` names; these few live as long as the process anyway.
            let name: &'static str = Box::leak(name.clone().into_boxed_str());
            let about: &'static str = Box::leak(about.clone().into_boxed_str());
            cli = cli.subcommand(
                clap::Command::new(name).about(about).arg(
                    clap::Arg::new("args")
                        .num_args(0..)
                        .trailing_var_arg(true)
                        .allow_hyphen_values(true),
                ),
            );
        }
        let matches = cli.get_matches_from(args);
        if let Some((name, sub)) = matches.subcommand()
            && let Some((_, _, run)) = self.commands.iter().find(|(n, _, _)| n == name)
        {
            init_logging(self.log_level)?;
            #[cfg(feature = "otel")]
            let _flush = crate::telemetry::Flush;
            let args = sub
                .get_many::<String>("args")
                .map(|values| values.cloned().collect())
                .unwrap_or_default();
            return run(CommandContext {
                db: self.db.clone(),
                args,
            })
            .await;
        }
        let command = Cli::from_arg_matches(&matches)
            .unwrap_or_else(|e| e.exit())
            .command;
        init_logging(self.log_level)?;
        #[cfg(feature = "otel")]
        let _flush = crate::telemetry::Flush;
        match command {
            Command::Serve { bind } => {
                // Not fatal: the groups can be made in the admin once it runs.
                match self.missing_signup_groups().await {
                    Ok(missing) if !missing.is_empty() => tracing::warn!(
                        groups = %missing.join(", "),
                        "auth.signup_groups names groups that do not exist yet; add them on the admin's Groups page"
                    ),
                    _ => {}
                }
                match bind {
                    Some(address) => self.bind(address).serve().await,
                    None => self.serve().await,
                }
            }
            Command::Migrate { target, fake } => {
                let events = self.migrate_to(target.as_deref(), fake).await?;
                let quiet = events
                    .iter()
                    .all(|e| matches!(e, MigrationEvent::Unmigrated(_)));
                for event in &events {
                    println!("{event}");
                }
                if quiet {
                    println!("no migrations to apply");
                }
                Ok(())
            }
            Command::Inspectdb { tables, dry_run } => {
                let dir = (!dry_run).then(|| {
                    migrations_dir()
                        .parent()
                        .map_or_else(
                            || std::path::PathBuf::from("src"),
                            std::path::Path::to_path_buf,
                        )
                        .join("models")
                });
                let written = self.inspectdb(dir.as_deref(), &tables).await?;
                if !written.is_empty() {
                    println!();
                    println!(
                        "Next, describe the tables in a first migration without changing them:"
                    );
                    println!("  cargo run -- makemigrations --name initial");
                    println!("  cargo run -- migrate 0001 --fake");
                }
                Ok(())
            }
            Command::Makemigrations {
                name,
                empty,
                check,
                no_input,
            } => {
                if check {
                    let changes = self.pending_changes()?;
                    if changes.is_empty() {
                        println!("no changes");
                        return Ok(());
                    }
                    for change in &changes {
                        println!("  {change}");
                    }
                    return Err(AdminError::Migration(
                        "the models have changes that no migration makes yet".into(),
                    ));
                }
                let dir = migrations_dir();
                let made = self.make(&dir, name.as_deref(), empty, &mut Answers::new(no_input))?;
                let Some(made) = made else {
                    println!("no changes");
                    return Ok(());
                };
                println!("wrote {}", made.path.display());
                for change in &made.changes {
                    println!("  {change}");
                }
                if self.migrations.is_none() {
                    println!();
                    println!("to use it, add to main.rs:");
                    println!("  mod migrations;");
                    println!("and to the App: .migrations(migrations::all())");
                }
                println!("next: cargo run -- migrate");
                Ok(())
            }
            Command::Showmigrations => {
                let has_history = runner::has_table(&self.db, runner::HISTORY, &[]).await;
                let project = self.migrations.clone().unwrap_or_default();
                let mut apps: Vec<(&str, Vec<Migration>)> = self
                    .builtin_apps()
                    .into_iter()
                    .map(|a| (a.label, a.migrations.to_vec()))
                    .collect();
                apps.push(("app", project));
                for (label, migrations) in apps {
                    let done = if has_history {
                        runner::applied(&self.db, label).await?
                    } else {
                        std::collections::BTreeSet::new()
                    };
                    println!("{label}");
                    if migrations.is_empty() {
                        println!("  (no migrations)");
                    }
                    for migration in &migrations {
                        let mark = if done.contains(migration.name()) {
                            "X"
                        } else {
                            " "
                        };
                        println!("  [{mark}] {}", migration.name());
                    }
                }
                Ok(())
            }
            Command::Sqlmigrate { name, backwards } => {
                let list = self.migrations.as_deref().unwrap_or_default();
                let keep = find_target(list, &name)?;
                if keep == 0 {
                    return Err(AdminError::Config(format!("no migration named `{name}`")));
                }
                let sql = runner::sql_of(list, keep - 1, self.db.get_database_backend(), backwards)
                    .map_err(AdminError::Migration)?;
                for statement in sql {
                    println!("{statement}");
                }
                Ok(())
            }
            Command::Createsuperuser {
                username,
                email,
                password_stdin,
            } => {
                // Without password login the account logs in through another site, matched by
                // its e-mail address, so it gets a password nobody knows.
                let methods = &self.auth.methods;
                let password = if methods.password || password_stdin {
                    read_password(password_stdin)?
                } else {
                    if email.is_none() {
                        return Err(AdminError::BadInput {
                            field: "email".into(),
                            message: "password login is turned off, so give the address the \
                                      account logs in with: --email you@example.com"
                                .into(),
                        });
                    }
                    rand::random::<[u8; 32]>()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect()
                };
                create_superuser(&self.db, &username, &password).await?;
                if let Some(email) = email {
                    set_email(&self.db, &username, &email).await?;
                }
                self.command_change(
                    &username,
                    "create",
                    &[("is_superuser", serde_json::json!(true))],
                )
                .await;
                println!("created superuser `{username}`");
                if !methods.password {
                    let names: Vec<&str> =
                        methods.providers.iter().map(|p| p.label.as_str()).collect();
                    println!(
                        "it logs in with {} using that e-mail address",
                        names.join(" or ")
                    );
                }
                Ok(())
            }
            Command::Changepassword {
                username,
                password_stdin,
            } => {
                let password = read_password(password_stdin)?;
                change_password(&self.db, &username, &password).await?;
                self.command_change(
                    &username,
                    "update",
                    &[("password", serde_json::json!(crate::audit::HIDDEN))],
                )
                .await;
                println!("password changed for `{username}`");
                Ok(())
            }
            Command::Totp { username, disable } => {
                if disable {
                    disable_totp(&self.db, &username).await?;
                    self.command_change(
                        &username,
                        "update",
                        &[("two_factor", serde_json::json!(false))],
                    )
                    .await;
                    println!("two-factor authentication is off for `{username}`");
                    return Ok(());
                }
                let secret = enable_totp(&self.db, &username).await?;
                self.command_change(
                    &username,
                    "update",
                    &[("two_factor", serde_json::json!(true))],
                )
                .await;
                let uri = totp_uri(&self.settings.site_title, &username, &secret);
                if let Ok(code) = qrcode::QrCode::new(&uri) {
                    let picture = code
                        .render::<qrcode::render::unicode::Dense1x2>()
                        .quiet_zone(true)
                        .build();
                    println!("{picture}");
                }
                println!("two-factor authentication is on for `{username}`");
                println!(
                    "scan the code above with an authenticator app, or enter the key by hand:"
                );
                println!("  key: {secret}");
                println!("  uri: {uri}");
                let codes = crate::users::new_recovery_codes(&self.db, &username).await?;
                println!();
                println!("recovery codes: each logs in once if the phone is lost. Keep them safe;");
                println!("they are not shown again (new ones can be made on the two-factor page):");
                for code in codes {
                    println!("  {code}");
                }
                Ok(())
            }
            Command::Apikey {
                username,
                name,
                days,
                read_only,
            } => {
                let key = crate::users::new_api_key(
                    &self.db,
                    &username,
                    &name,
                    (days > 0).then_some(days),
                    read_only,
                )
                .await?;
                self.command_change(
                    &username,
                    "api_key_created",
                    &[
                        ("name", serde_json::json!(name.trim())),
                        ("read_only", serde_json::json!(read_only)),
                    ],
                )
                .await;
                println!("API key for `{username}` (shown only now; it is not stored):");
                println!("  {key}");
                println!("send it as: Authorization: Bearer {key}");
                if !self.auth.api_keys {
                    println!("note: auth.api_keys is off in the settings, so it does not work yet");
                }
                Ok(())
            }
            Command::Promote { username } => {
                promote(&self.db, &username).await?;
                self.command_change(
                    &username,
                    "update",
                    &[("is_superuser", serde_json::json!(true))],
                )
                .await;
                println!("`{username}` is now a superuser");
                Ok(())
            }
            Command::Openapi => {
                let document = self.openapi()?;
                let text = serde_json::to_string_pretty(&document)
                    .map_err(|e| AdminError::Config(format!("cannot print the document: {e}")))?;
                println!("{text}");
                Ok(())
            }
            Command::Routes => {
                drop(self.router()?);
                let admin_base = base_path(self.admin_base.clone(), "/admin")?;
                let api = base_path(self.api_base.clone(), "/api")?;
                let mut lines: Vec<(String, String)> = Vec::new();
                let mut add = |method: &str, path: String| lines.push((method.to_owned(), path));
                if self.home.is_enabled() {
                    add("GET", "/".into());
                }
                // The admin's pages.
                add("GET", format!("{admin_base}/"));
                add("GET", format!("{admin_base}/login"));
                let methods = &self.auth.methods;
                for provider in &methods.providers {
                    add("GET", format!("{admin_base}/auth/{}/start", provider.name));
                    add(
                        "GET",
                        format!("{admin_base}/auth/{}/callback", provider.name),
                    );
                }
                for resource in &self.resources {
                    add("GET", format!("{admin_base}/{}", resource.slug()));
                }
                if !self.jobs.is_empty() {
                    add("GET", format!("{admin_base}/system/jobs"));
                }
                if !self.tasks.is_empty() {
                    add("GET", format!("{admin_base}/system/tasks"));
                }
                if self.audit.is_on() {
                    add("GET", format!("{admin_base}/system/audit"));
                }
                if self.data_page && !self.resources.is_empty() {
                    add("GET", format!("{admin_base}/system/data"));
                }
                if self.docs.is_enabled() {
                    add("GET", format!("{api}/docs"));
                    add("GET", format!("{api}/redoc"));
                    add("GET", format!("{api}/openapi.json"));
                }
                // Everything under the API, as the documentation describes it (built here
                // even when the documentation pages are turned off).
                for (mount, more) in &self.more_docs {
                    if more.is_enabled() {
                        let mount = mount.trim_end_matches('/');
                        add("GET", format!("{mount}/docs"));
                        add("GET", format!("{mount}/redoc"));
                        add("GET", format!("{mount}/openapi.json"));
                    }
                }
                let documented = self.admin_with(self.docs.clone().enabled(true).unfiltered())?;
                if let Some(paths) = documented
                    .openapi()
                    .and_then(|doc| doc["paths"].as_object())
                {
                    for (path, item) in paths {
                        let Some(item) = item.as_object() else {
                            continue;
                        };
                        for method in ["get", "post", "put", "patch", "delete"] {
                            if item.contains_key(method) {
                                add(&method.to_ascii_uppercase(), path.clone());
                            }
                        }
                    }
                }
                for (method, path) in lines {
                    println!("{method:<6} {path}");
                }
                Ok(())
            }
            Command::Check => {
                drop(self.router()?);
                // Before the first `migrate` there are no account tables to look in.
                let missing = self.missing_signup_groups().await.unwrap_or_default();
                // A warning, not a failure: a new database has no groups until someone adds
                // them, and a deployment that runs `check` first must not stop on that.
                if !missing.is_empty() {
                    println!(
                        "warning: auth.signup_groups names groups that do not exist yet: {}; \
                         new accounts are not put in them until they are added on the admin's \
                         Groups page",
                        missing.join(", ")
                    );
                }
                println!("configuration is valid ({} models)", self.resources.len());
                Ok(())
            }
            Command::Runjob { name } => {
                self.run_job(&name).await?;
                println!("{name} succeeded");
                Ok(())
            }
            Command::Jobs => self.run_jobs().await,
            Command::Reencrypt => {
                let mut total = 0;
                for resource in &self.resources {
                    let rewritten = resource.reencrypt().await?;
                    if rewritten > 0 {
                        println!("{}: {rewritten} values encrypted again", resource.slug());
                    }
                    total += rewritten;
                }
                println!("{total} values encrypted again; every value is now under the first key");
                Ok(())
            }
            Command::Dump { models, output } => {
                let document = self.dump_data(&models).await?;
                let mut text = serde_json::to_string_pretty(&document)
                    .map_err(|e| AdminError::Config(format!("cannot write the dump: {e}")))?;
                text.push('\n');
                match output {
                    Some(path) => {
                        std::fs::write(&path, text)?;
                        let rows: usize = document["models"]
                            .as_array()
                            .map(|m| {
                                m.iter()
                                    .map(|m| m["rows"].as_array().map_or(0, Vec::len))
                                    .sum()
                            })
                            .unwrap_or(0);
                        println!("wrote {rows} rows to {}", path.display());
                    }
                    None => print!("{text}"),
                }
                Ok(())
            }
            Command::Load { file, check } => {
                let text = if file.as_os_str() == "-" {
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text)?;
                    text
                } else {
                    std::fs::read_to_string(&file)?
                };
                let document: serde_json::Value =
                    serde_json::from_str(&text).map_err(|e| AdminError::BadInput {
                        field: "dump".into(),
                        message: format!("not JSON: {e}"),
                    })?;
                let report = crate::dump::load(&self.db, &self.resources, &document, check).await?;
                for line in crate::dump::summary(&report) {
                    println!("{line}");
                }
                if check {
                    println!("it loads; nothing was kept (--check)");
                }
                Ok(())
            }
        }
    }
}

/// Finishes when the server should stop: on Ctrl-C, or on the termination signal that
/// `docker stop`, systemd and Kubernetes send. Requests in progress then complete.
async fn shutdown_signal() {
    // If a handler cannot be installed, keep serving rather than exit.
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    futures_util::future::select(Box::pin(interrupt), Box::pin(terminate)).await;
    println!("shutting down: finishing requests in progress");
}

/// Where `makemigrations` writes: `src/migrations` of the crate being run.
/// Where `inspectdb` adds model modules and registrations in src/models/mod.rs, as
/// `cadmus generate model` does.
const MODULES_MARKER: &str = "// cadmus:modules";
const MODELS_MARKER: &str = "// cadmus:models";

fn migrations_dir() -> std::path::PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| std::path::PathBuf::from("."), std::path::PathBuf::from)
        .join("src")
        .join("migrations")
}

/// The migration modules in `dir` (`m0001_initial`, ...), in order.
fn migration_modules(dir: &std::path::Path) -> Result<Vec<String>, AdminError> {
    let mut modules = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(modules),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(module) = name.strip_suffix(".rs")
            && module.starts_with('m')
            && module[1..].starts_with(|c: char| c.is_ascii_digit())
        {
            modules.push(module.to_owned());
        }
    }
    modules.sort();
    Ok(modules)
}

/// Migration names must start with a number, each higher than the last.
fn check_names(migrations: &[Migration]) -> Result<(), AdminError> {
    let mut last = 0;
    for migration in migrations {
        let Some(number) = migration.number() else {
            return Err(AdminError::Migration(format!(
                "migration `{}` must start with its number, like 0002_post_slug",
                migration.name()
            )));
        };
        if number <= last {
            return Err(AdminError::Migration(format!(
                "migration `{}` is out of order: each must have a higher number than the last",
                migration.name()
            )));
        }
        last = number;
    }
    Ok(())
}

/// How many migrations stay applied when moving to `target`.
fn find_target(migrations: &[Migration], target: &str) -> Result<usize, AdminError> {
    if target == "zero" {
        return Ok(0);
    }
    if let Some(i) = migrations.iter().position(|m| m.name() == target) {
        return Ok(i + 1);
    }
    let matches: Vec<usize> = migrations
        .iter()
        .enumerate()
        .filter(|(_, m)| m.name().starts_with(&format!("{target}_")))
        .map(|(i, _)| i)
        .collect();
    match matches[..] {
        [i] => Ok(i + 1),
        [] => Err(AdminError::Config(format!("no migration named `{target}`"))),
        _ => Err(AdminError::Config(format!(
            "`{target}` matches several migrations; give the whole name"
        ))),
    }
}

/// A name for a migration file: lower case letters, digits and underscores.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed: String = out.trim_matches('_').chars().take(50).collect();
    if trimmed.is_empty() {
        "changes".into()
    } else {
        trimmed
    }
}

/// A migration name made up from its changes.
fn auto_name(initial: bool, operations: &[Operation]) -> String {
    if initial {
        return "initial".into();
    }
    let name = match operations {
        [Operation::CreateTable(t)] => t.name.clone(),
        [Operation::DropTable(t)] => format!("delete_{}", t.name),
        [Operation::RenameTable { to, .. }] => format!("rename_{to}"),
        [Operation::AddColumn { table, column, .. }] => format!("{table}_{}", column.name),
        [Operation::DropColumn { table, column }] => format!("remove_{table}_{}", column.name),
        [Operation::RenameColumn { table, to, .. }] => format!("rename_{table}_{to}"),
        [Operation::AlterColumn { table, to, .. }] => format!("alter_{table}_{}", to.name),
        _ => format!("auto_{}", chrono::Utc::now().format("%Y%m%d_%H%M")),
    };
    slug(&name)
}

/// The checks of [`App::with_settings`] that need no database, run before connecting.
fn check_settings(settings: &Settings) -> Result<(), AdminError> {
    if settings.database.url.is_empty() {
        return Err(AdminError::Config(
            "database.url is empty: set it in settings.rs, e.g. `url: env(\"DATABASE_URL\")?`"
                .into(),
        ));
    }
    if settings.secret_key.is_empty() {
        return Err(AdminError::Config(
            "secret_key is empty: set it in settings.rs, e.g. `secret_key: env(\"SECRET_KEY\")?`"
                .into(),
        ));
    }
    check_database_url("database.url", &settings.database.url)?;
    AuthConfig::new(settings.secret_key.clone())
        .map_err(|e| setting_error("secret_key", e))?
        .previous_secrets(settings.previous_secret_keys.clone())
        .map_err(|e| setting_error("previous_secret_keys", e))?;
    if !settings.encryption_keys.is_empty() {
        crate::FieldCipher::new(&settings.encryption_keys)
            .map_err(|e| setting_error("encryption_keys", e))?;
    }
    settings.admin.ui()?;
    base_path(Some(settings.admin.path.clone()), "/admin")
        .map_err(|e| setting_error("admin.path", e))?;
    base_path(Some(settings.api.path.clone()), "/api").map_err(|e| setting_error("api.path", e))?;
    for origin in &settings.server.cors_origins {
        server::parse_origins(origin).map_err(|e| setting_error("server.cors_origins", e))?;
    }
    Ok(())
}

/// Checks that the database `url` names is one this build can talk to: the drivers are
/// Cargo features, chosen when the project is compiled.
fn check_database_url(setting: &str, url: &str) -> Result<(), AdminError> {
    let scheme = url
        .split_once(':')
        .map_or("", |(scheme, _)| scheme)
        .to_ascii_lowercase();
    let (feature, built) = match scheme.as_str() {
        "sqlite" => ("sqlite", cfg!(feature = "sqlite")),
        "postgres" | "postgresql" => ("postgres", cfg!(feature = "postgres")),
        "mysql" => ("mysql", cfg!(feature = "mysql")),
        "mariadb" => {
            return Err(AdminError::Config(format!(
                "{setting}: MariaDB uses mysql:// addresses, e.g. mysql://user:password@host/name"
            )));
        }
        _ => {
            return Err(AdminError::Config(format!(
                "{setting}: `{scheme}` is not a supported database; use sqlite://, \
                 postgres:// or mysql:// (MariaDB too)"
            )));
        }
    };
    if built {
        return Ok(());
    }
    Err(AdminError::Config(format!(
        "{setting} is a {feature} address, but cadmus was built without its `{feature}` \
         feature. In Cargo.toml: cadmus = {{ ..., features = [\"{feature}\"] }} (or run \
         `cadmus add {feature}`)"
    )))
}

/// Prefixes a configuration error with the setting it is about.
fn setting_error(setting: &str, error: AdminError) -> AdminError {
    match error {
        AdminError::Config(message) => AdminError::Config(format!("{setting}: {message}")),
        other => other,
    }
}

/// Prints the framework's log messages (failed requests, panics, rejected logins) to standard
/// error. Does nothing if the application has already installed a `tracing` subscriber.
///
/// `LOG_LEVEL` is `error`, `warn`, `info` (default), `debug` or `trace`. SQL statements are
/// logged from `debug` up.
fn init_logging(configured: Option<tracing::Level>) -> Result<(), AdminError> {
    use tracing::Level;
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let level = match (configured, std::env::var("LOG_LEVEL")) {
        (Some(level), _) => level,
        (None, Ok(text)) => text.parse::<Level>().map_err(|_| {
            AdminError::Config("LOG_LEVEL must be error, warn, info, debug or trace".into())
        })?,
        (None, Err(_)) => Level::INFO,
    };
    let sql = if level >= Level::DEBUG {
        level
    } else {
        Level::WARN
    };
    let filter = tracing_subscriber::filter::Targets::new()
        .with_default(level)
        .with_target("sqlx", sql);
    let json = match std::env::var("LOG_FORMAT") {
        Ok(format) if format.eq_ignore_ascii_case("json") => true,
        Ok(format) if format.eq_ignore_ascii_case("text") || format.is_empty() => false,
        Ok(_) => return Err(AdminError::Config("LOG_FORMAT must be text or json".into())),
        Err(_) => false,
    };
    let output = if json {
        // One object per line, with the request id of the span the line was written in.
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(std::io::stderr)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            // Colour only when a person is looking, not in a log file.
            .with_ansi(std::io::stderr().is_terminal())
            .boxed()
    };
    // Spans sent to an OpenTelemetry collector, if the OTEL_* variables ask for it.
    #[cfg(feature = "otel")]
    let traces = crate::telemetry::layer::<tracing_subscriber::Registry>()?;
    #[cfg(not(feature = "otel"))]
    let traces: Option<
        Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>,
    > = None;
    // Spans of SQL queries and calls to other servers are for traces: kept out of the log,
    // and not even made, when no traces are sent.
    let tracing = traces.is_some();
    let calls = tracing_subscriber::filter::filter_fn(move |meta| {
        tracing
            || !(meta.is_span()
                && (meta.target().starts_with("sea_orm")
                    || meta.target() == crate::client_spans::TARGET))
    });
    // Fails only when a subscriber is already installed, which is the application's choice.
    let _ = tracing_subscriber::registry()
        .with(traces)
        .with(output)
        .with(filter)
        .with(calls)
        .try_init();
    Ok(())
}

/// How long a pooled connection may sit unused before it is checked (pinged) on its next use.
pub(crate) const CHECK_IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Checks only connections that have sat unused for a while, rather than every connection
/// on every use: a check is a round trip to the database, which would double the round trips
/// of every query. Connections a server, proxy or firewall dropped are idle ones.
fn check_idle_only(options: &mut ConnectOptions) {
    options.test_before_acquire_if_idle_for(CHECK_IDLE_AFTER);
}

/// Connection-pool settings from the environment.
fn pool_options(url: String) -> Result<ConnectOptions, AdminError> {
    let number = |key: &str| -> Result<Option<u64>, AdminError> {
        match std::env::var(key) {
            Ok(text) => text
                .parse::<u64>()
                .map(Some)
                .map_err(|_| AdminError::Config(format!("{key} must be a non-negative integer"))),
            Err(_) => Ok(None),
        }
    };
    let mut options = ConnectOptions::new(url);
    check_idle_only(&mut options);
    if let Some(max) = number("DB_MAX_CONNECTIONS")? {
        options.max_connections(u32::try_from(max).unwrap_or(u32::MAX));
    }
    if let Some(min) = number("DB_MIN_CONNECTIONS")? {
        options.min_connections(u32::try_from(min).unwrap_or(u32::MAX));
    }
    if let Some(secs) = number("DB_ACQUIRE_TIMEOUT_SECS")? {
        options.acquire_timeout(std::time::Duration::from_secs(secs));
    }
    Ok(options)
}

#[derive(Parser)]
#[command(about = "Management commands", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server.
    Serve {
        /// Listen address, overriding APP_BIND.
        #[arg(long)]
        bind: Option<String>,
    },
    /// Apply the migrations the database has not had yet (or, with a target, roll back to it).
    Migrate {
        /// Move the project's migrations to this one (a name or number such as 0002), rolling
        /// back later ones; `zero` rolls back all of them.
        target: Option<String>,
        /// Record or forget migrations without running them, for tables changed by hand.
        #[arg(long)]
        fake: bool,
    },
    /// Write a migration for the changes to the models, into src/migrations.
    Makemigrations {
        /// Name the migration (default: made up from the changes).
        #[arg(long)]
        name: Option<String>,
        /// Write a migration with no changes, to fill in by hand.
        #[arg(long)]
        empty: bool,
        /// Write nothing; fail if the models have changes without a migration (for CI).
        #[arg(long)]
        check: bool,
        /// Ask nothing: assume nothing was renamed.
        #[arg(long)]
        no_input: bool,
    },
    /// Write models for tables the database already has, into src/models.
    Inspectdb {
        /// Only these tables (default: every table without a model).
        tables: Vec<String>,
        /// Print the models instead of writing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// List the migrations and whether the database has had each.
    Showmigrations,
    /// Print the SQL a project migration runs on this database.
    Sqlmigrate {
        /// The migration's name or number.
        name: String,
        /// The SQL that rolls it back instead.
        #[arg(long)]
        backwards: bool,
    },
    /// Create a superuser: an account that can do everything, including managing accounts.
    Createsuperuser {
        /// Login name.
        #[arg(long)]
        username: String,
        /// E-mail address; the account can log in with it too.
        #[arg(long)]
        email: Option<String>,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Change an account's password.
    Changepassword {
        /// Login name.
        #[arg(long)]
        username: String,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Turn two-factor authentication on for an account and print the code to scan.
    Totp {
        /// Login name.
        #[arg(long)]
        username: String,
        /// Turn it off instead, e.g. after a device was lost.
        #[arg(long)]
        disable: bool,
    },
    /// Make an API key for an account, for programs calling the REST API as it.
    Apikey {
        /// Login name of the account the key acts as.
        #[arg(long)]
        username: String,
        /// What uses the key, e.g. "deploy script".
        #[arg(long)]
        name: String,
        /// Days until it expires; 0 for never.
        #[arg(long, default_value_t = 90)]
        days: u32,
        /// Only allow reading: no adding, changing or deleting.
        #[arg(long)]
        read_only: bool,
    },
    /// Make an existing account an active superuser.
    Promote {
        /// Login name.
        #[arg(long)]
        username: String,
    },
    /// Print the OpenAPI description of the REST API as JSON.
    Openapi,
    /// List the generated URLs.
    Routes,
    /// Validate the configuration without starting the server.
    Check,
    /// Run one of the project's jobs now, whatever its schedule.
    Runjob {
        /// The job's name.
        name: String,
    },
    /// Run the project's jobs as they fall due, without serving requests.
    Jobs,
    /// Encrypt every encrypted field's value again with the first encryption key: after
    /// adding a key, before removing an old one, or after encrypting a column with values.
    Reencrypt,
    /// Write the records of some models (default: all of them) as JSON, to copy them to
    /// another database with `load`.
    Dump {
        /// Only these models, by URL name.
        models: Vec<String>,
        /// Write to this file instead of standard output.
        #[arg(long, short)]
        output: Option<std::path::PathBuf>,
    },
    /// Write the records of a file made by `dump`: rows whose primary key exists are
    /// replaced, the others added. All or nothing.
    Load {
        /// The file, or `-` for standard input.
        file: std::path::PathBuf,
        /// Check that it loads, then undo it: nothing is kept.
        #[arg(long)]
        check: bool,
    },
}

fn read_password(from_stdin: bool) -> Result<String, AdminError> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\n', '\r']).to_owned());
    }
    let first = rpassword::prompt_password("Password: ")?;
    let second = rpassword::prompt_password("Password (again): ")?;
    if first != second {
        return Err(AdminError::BadInput {
            field: "password".into(),
            message: "the two passwords do not match".into(),
        });
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools_check_only_connections_that_sat_unused() {
        let options = pool_options("sqlite::memory:".into()).unwrap();
        assert!(
            !options.get_test_before_acquire(),
            "no round trip before every query"
        );
        assert_eq!(
            options.get_test_before_acquire_if_idle_for(),
            Some(CHECK_IDLE_AFTER)
        );
    }
}
