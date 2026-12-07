//! Settings: the whole project's configuration ([`Settings`]), and the look of the admin
//! ([`UiSettings`]).

use std::path::PathBuf;

use serde::Serialize;

use crate::error::AdminError;

/// Colour scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    /// Follow the browser/OS preference.
    #[default]
    Auto,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

/// A link added to the navigation bar.
#[derive(Debug, Clone, Serialize)]
pub struct NavLink {
    /// Link text.
    pub label: String,
    /// Target URL.
    pub url: String,
}

/// Look-and-feel settings. Build in code, or load with [`UiSettings::from_env`].
#[derive(Debug, Clone, Serialize)]
pub struct UiSettings {
    pub(crate) site_title: String,
    pub(crate) accent_color: String,
    pub(crate) logo_url: Option<String>,
    pub(crate) theme: Theme,
    pub(crate) custom_css_url: Option<String>,
    pub(crate) footer_text: Option<String>,
    pub(crate) page_size: u64,
    pub(crate) nav_links: Vec<NavLink>,
    /// Whether pages load their typeface from Google Fonts; otherwise the system's is used.
    pub(crate) web_fonts: bool,
    #[serde(skip)]
    pub(crate) template_dir: Option<PathBuf>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            site_title: "Administration".to_owned(),
            accent_color: "#4f46e5".to_owned(),
            logo_url: None,
            theme: Theme::Auto,
            custom_css_url: None,
            footer_text: None,
            page_size: 25,
            nav_links: Vec::new(),
            web_fonts: true,
            template_dir: None,
        }
    }
}

impl UiSettings {
    /// Default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads settings from the environment; unset variables keep their defaults.
    ///
    /// | Variable | Meaning |
    /// |---|---|
    /// | `ADMIN_SITE_TITLE` | Title in the header and browser tab |
    /// | `ADMIN_ACCENT_COLOR` | Hex colour, e.g. `#0a7f5a` |
    /// | `ADMIN_LOGO_URL` | Image shown next to the title |
    /// | `ADMIN_THEME` | `auto`, `light` or `dark` |
    /// | `ADMIN_CUSTOM_CSS_URL` | Extra stylesheet loaded after the built-in one |
    /// | `ADMIN_FOOTER_TEXT` | Text in the page footer |
    /// | `ADMIN_PAGE_SIZE` | Rows per list page |
    /// | `ADMIN_NAV_LINKS` | Extra links: `Label=/url,Other=https://…` |
    /// | `ADMIN_TEMPLATE_DIR` | Directory whose files override built-in templates |
    /// | `ADMIN_WEB_FONTS` | `false` uses the system typeface instead of loading Fira Sans from Google Fonts |
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a variable is set to an invalid value.
    pub fn from_env() -> Result<Self, AdminError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Same as [`UiSettings::from_env`] but reads from `lookup`, so tests need no real environment.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a value is invalid.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, AdminError> {
        let mut settings = Self::default();
        if let Some(v) = lookup("ADMIN_SITE_TITLE") {
            settings.site_title = v;
        }
        if let Some(v) = lookup("ADMIN_ACCENT_COLOR") {
            settings = settings.accent_color(&v)?;
        }
        settings.logo_url = lookup("ADMIN_LOGO_URL");
        if let Some(v) = lookup("ADMIN_THEME") {
            settings.theme = match v.to_ascii_lowercase().as_str() {
                "auto" => Theme::Auto,
                "light" => Theme::Light,
                "dark" => Theme::Dark,
                other => {
                    return Err(AdminError::Config(format!(
                        "ADMIN_THEME must be auto, light or dark, got `{other}`"
                    )));
                }
            };
        }
        settings.custom_css_url = lookup("ADMIN_CUSTOM_CSS_URL");
        settings.footer_text = lookup("ADMIN_FOOTER_TEXT");
        if let Some(v) = lookup("ADMIN_PAGE_SIZE") {
            settings.page_size = v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                AdminError::Config("ADMIN_PAGE_SIZE must be a positive integer".into())
            })?;
        }
        if let Some(v) = lookup("ADMIN_NAV_LINKS") {
            for pair in v.split(',').filter(|p| !p.trim().is_empty()) {
                let (label, url) = pair.split_once('=').ok_or_else(|| {
                    AdminError::Config("ADMIN_NAV_LINKS entries must look like Label=/url".into())
                })?;
                settings = settings.nav_link(label.trim(), url.trim());
            }
        }
        if let Some(v) = lookup("ADMIN_WEB_FONTS") {
            settings.web_fonts = match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => {
                    return Err(AdminError::Config(
                        "ADMIN_WEB_FONTS must be true or false".into(),
                    ));
                }
            };
        }
        settings.template_dir = lookup("ADMIN_TEMPLATE_DIR").map(PathBuf::from);
        Ok(settings)
    }

    /// Sets the title shown in the header and browser tab.
    #[must_use]
    pub fn site_title(mut self, title: impl Into<String>) -> Self {
        self.site_title = title.into();
        self
    }

    /// Sets the accent colour.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] unless `color` is `#rgb` or `#rrggbb`; the value is written
    /// into a stylesheet, so anything else is refused rather than escaped.
    pub fn accent_color(mut self, color: &str) -> Result<Self, AdminError> {
        let hex = color.strip_prefix('#').unwrap_or("");
        if !(matches!(hex.len(), 3 | 6) && hex.chars().all(|c| c.is_ascii_hexdigit())) {
            return Err(AdminError::Config(format!(
                "accent colour must be #rgb or #rrggbb, got `{color}`"
            )));
        }
        self.accent_color = color.to_owned();
        Ok(self)
    }

    /// Loads Fira Sans from Google Fonts (the default), or uses the system typeface, which
    /// makes no request to another site.
    #[must_use]
    pub fn web_fonts(mut self, enabled: bool) -> Self {
        self.web_fonts = enabled;
        self
    }

    /// Sets the logo image URL.
    #[must_use]
    pub fn logo_url(mut self, url: impl Into<String>) -> Self {
        self.logo_url = Some(url.into());
        self
    }

    /// Sets the colour scheme.
    #[must_use]
    pub fn theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Loads an extra stylesheet after the built-in one.
    #[must_use]
    pub fn custom_css_url(mut self, url: impl Into<String>) -> Self {
        self.custom_css_url = Some(url.into());
        self
    }

    /// Sets the footer text.
    #[must_use]
    pub fn footer_text(mut self, text: impl Into<String>) -> Self {
        self.footer_text = Some(text.into());
        self
    }

    /// Sets the default rows per list page.
    #[must_use]
    pub fn page_size(mut self, rows: u64) -> Self {
        self.page_size = rows.max(1);
        self
    }

    /// Adds a link to the navigation bar.
    #[must_use]
    pub fn nav_link(mut self, label: impl Into<String>, url: impl Into<String>) -> Self {
        self.nav_links.push(NavLink {
            label: label.into(),
            url: url.into(),
        });
        self
    }

    /// Overrides built-in templates with same-named files from `dir`
    /// (`base.html`, `login.html`, `index.html`, `list.html`, `form.html`).
    #[must_use]
    pub fn template_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.template_dir = Some(dir.into());
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Project settings
// ---------------------------------------------------------------------------------------------

pub use std::time::Duration;

pub use crate::rate_limit::{Rate, RateRule};
/// How much the server logs: `LogLevel::ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE`.
pub use tracing::Level as LogLevel;

/// Every setting of a project in one value.
///
/// A project generated by `cadmus new` fills it in `src/settings.rs` and starts with
/// [`crate::App::from_settings`]. Set what you need and leave the rest to
/// `..Default::default()`; secrets come from the environment through [`env()`]:
///
/// ```no_run
/// use cadmus::AdminError;
/// use cadmus::settings::*;
///
/// fn settings() -> Result<Settings, AdminError> {
///     Ok(Settings {
///         secret_key: env("SECRET_KEY")?,
///         database: DatabaseSettings {
///             url: env("DATABASE_URL")?,
///             ..Default::default()
///         },
///         admin: AdminSettings {
///             site_title: "Shop".into(),
///             ..Default::default()
///         },
///         ..Default::default()
///     })
/// }
/// ```
///
/// Values are checked when the app is built, so a mistake stops the server at start-up with a
/// message naming the setting.
#[derive(Clone)]
pub struct Settings {
    /// Signs login tokens. At least 32 bytes; keep it secret and out of the code, e.g.
    /// `env("SECRET_KEY")?`. `cadmus secret` prints a new one.
    pub secret_key: String,
    /// Secret keys used before `secret_key`, to change it without logging anyone out
    /// (default: none). Logins, admin cookies and e-mailed links they signed keep working
    /// until they expire; everything new is signed with `secret_key`. Remove an old key once
    /// `auth.token_lifetime` (an hour by default) and the longest e-mailed link have passed.
    /// E.g. `env_list("PREVIOUS_SECRET_KEYS")`.
    pub previous_secret_keys: Vec<String>,
    /// Keys that encrypt the models' encrypted fields (default: none). The first encrypts and
    /// every one decrypts; to rotate, put a new key first, run `reencrypt`, then remove the
    /// old one. Keep them apart from `secret_key` and backed up: without them, encrypted
    /// values are lost. E.g. `env_list("ENCRYPTION_KEYS")`.
    pub encryption_keys: Vec<String>,
    /// Where the data lives.
    pub database: DatabaseSettings,
    /// Listening, time limits, cross-origin access and proxies.
    pub server: ServerSettings,
    /// Login sessions, two-factor and attempt limits.
    pub auth: AuthSettings,
    /// The admin's address and look.
    pub admin: AdminSettings,
    /// The REST API.
    pub api: ApiSettings,
    /// The API documentation pages.
    pub docs: DocsSettings,
    /// The public status page at `/`.
    pub home: HomeSettings,
    /// File uploads.
    pub uploads: UploadSettings,
    /// Sending e-mail: login links and password resets.
    pub mail: MailSettings,
    /// How much is logged. SQL statements are logged from `DEBUG` up.
    pub log_level: LogLevel,
    /// How many requests each caller may make.
    pub rate_limit: RateLimitSettings,
    /// Where cached values are kept.
    pub cache: CacheSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            secret_key: String::new(),
            previous_secret_keys: Vec::new(),
            encryption_keys: Vec::new(),
            database: DatabaseSettings::default(),
            server: ServerSettings::default(),
            auth: AuthSettings::default(),
            admin: AdminSettings::default(),
            api: ApiSettings::default(),
            docs: DocsSettings::default(),
            home: HomeSettings::default(),
            uploads: UploadSettings::default(),
            mail: MailSettings::default(),
            log_level: LogLevel::INFO,
            rate_limit: RateLimitSettings::default(),
            cache: CacheSettings::default(),
        }
    }
}

// Hand-written so the secret key can never reach a log line.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("secret_key", &"<hidden>")
            .field("previous_secret_keys", &self.previous_secret_keys.len())
            .field("encryption_keys", &self.encryption_keys.len())
            .field("database", &self.database)
            .field("server", &self.server)
            .field("auth", &self.auth)
            .field("admin", &self.admin)
            .field("api", &self.api)
            .field("docs", &self.docs)
            .field("home", &self.home)
            .field("uploads", &self.uploads)
            .field("mail", &self.mail)
            .field("log_level", &self.log_level)
            .field("cache", &self.cache)
            .finish()
    }
}

/// Database connection settings.
#[derive(Clone, Default)]
pub struct DatabaseSettings {
    /// e.g. `sqlite://db.sqlite3?mode=rwc` or `postgres://user:password@host/name`. Usually
    /// `env("DATABASE_URL")?`, since it often holds a password.
    pub url: String,
    /// Most connections kept open (default: the driver's).
    pub max_connections: Option<u32>,
    /// Fewest connections kept open (default: the driver's).
    pub min_connections: Option<u32>,
    /// How long a request waits for a free connection (default: the driver's).
    pub acquire_timeout: Option<Duration>,
    /// Put in front of the names of Cadmus's built-in tables (default: nothing), for a
    /// database that already has an `auth_user` or `auth_group` of its own: with
    /// `"cadmus_"` they are `cadmus_auth_user`, ... See [`crate::set_table_prefix`].
    pub table_prefix: String,
}

// The URL usually holds a password.
impl std::fmt::Debug for DatabaseSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = self.url.split_once(':').map_or("", |(scheme, _)| scheme);
        f.debug_struct("DatabaseSettings")
            .field("url", &format_args!("{scheme}:<hidden>"))
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("table_prefix", &self.table_prefix)
            .finish()
    }
}

/// How the server listens and which requests it accepts.
#[derive(Debug, Clone)]
pub struct ServerSettings {
    /// Address and port `serve` listens on (default `127.0.0.1:3000`; `0.0.0.0:3000` to be
    /// reachable from other machines).
    pub bind: String,
    /// Longest a request may take before it is answered with `503`; `None` for no limit
    /// (default 30 seconds). File transfers are not limited.
    pub request_timeout: Option<Duration>,
    /// Longest a new connection may take to send its first request's headers before it is
    /// closed; `None` for no limit (default 30 seconds).
    pub header_timeout: Option<Duration>,
    /// Longest a connection kept open after a request may wait for the next one; `None` for
    /// no limit (default 620 seconds). Behind a load balancer, keep it longer than the
    /// balancer's own idle timeout (60 seconds on AWS, 600 on Google Cloud).
    pub idle_timeout: Option<Duration>,
    /// Most connections open at once (default 10,000). At the limit, connections idle for half
    /// a second are closed to make room, and new ones wait; busy ones are left alone. On Unix
    /// the server raises its open-file limit to fit them, as far as the system allows, and
    /// takes fewer if it cannot.
    pub max_connections: usize,
    /// How long shutting down waits for requests in progress before closing their
    /// connections anyway; `None` to wait for as long as they take (default 25 seconds).
    pub shutdown_timeout: Option<Duration>,
    /// Origins whose pages may call the app from a browser, e.g. `https://app.example.com`,
    /// or `*` for all (default: none).
    pub cors_origins: Vec<String>,
    /// Behind a reverse proxy, the header it puts the client's address in, e.g.
    /// `X-Forwarded-For`; login limits then count per client rather than per proxy.
    pub client_ip_header: Option<String>,
    /// How many proxies of yours, one behind the other, add an entry to that header
    /// (default 1): 2 behind a CDN and then a load balancer.
    pub client_ip_proxies: usize,
    /// The address people reach the site at, e.g. `https://shop.example.com` (or
    /// `http://localhost:3000` on your machine). Needed by login methods that send people to
    /// another site and back, such as Google.
    pub public_url: Option<String>,
    /// How long browsers should use only HTTPS for the site (HSTS); `None` to not send the
    /// header (default a year). Browsers ignore it on plain-HTTP responses.
    pub hsts: Option<Duration>,
    /// Compress REST API responses with gzip or Brotli when the client accepts them
    /// (default `true`). Admin pages are never compressed (see Deploying).
    pub compress_api: bool,
    /// Where Prometheus (or another scraper) reads the metrics, e.g. `/metrics`; `None` for
    /// no metrics endpoint (default).
    pub metrics_path: Option<String>,
    /// The token scrapers send as `Authorization: Bearer <token>` to read the metrics;
    /// `None` lets anyone who can reach the server read them.
    pub metrics_token: Option<String>,
}

/// How long a new connection has for its first request's headers, by default.
pub(crate) const HEADER_TIMEOUT_DEFAULT: Duration = Duration::from_secs(30);
/// How long a kept-alive connection may wait for its next request, by default: longer than
/// common load balancers keep idle connections to the app (Google Cloud's 600 seconds).
pub(crate) const IDLE_TIMEOUT_DEFAULT: Duration = Duration::from_secs(620);
/// Most connections open at once, by default: below the usual open-file limit of 1024.
pub(crate) const MAX_CONNECTIONS_DEFAULT: u32 = 10_000;
/// How long shutting down waits for requests in progress, by default: within the 30 seconds
/// Kubernetes allows before it kills the process.
pub(crate) const SHUTDOWN_TIMEOUT_DEFAULT: Duration = Duration::from_secs(25);

/// A year: how long browsers keep to HTTPS by default.
pub(crate) const HSTS_DEFAULT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3000".to_owned(),
            request_timeout: Some(Duration::from_secs(30)),
            header_timeout: Some(HEADER_TIMEOUT_DEFAULT),
            idle_timeout: Some(IDLE_TIMEOUT_DEFAULT),
            max_connections: MAX_CONNECTIONS_DEFAULT as usize,
            shutdown_timeout: Some(SHUTDOWN_TIMEOUT_DEFAULT),
            cors_origins: Vec::new(),
            client_ip_header: None,
            client_ip_proxies: 1,
            public_url: None,
            hsts: Some(HSTS_DEFAULT),
            compress_api: true,
            metrics_path: None,
            metrics_token: None,
        }
    }
}

/// Login sessions and their protection.
#[derive(Debug, Clone)]
pub struct AuthSettings {
    /// How people log in, in the order the login page offers them (default: password only).
    ///
    /// ```no_run
    /// # use cadmus::settings::*;
    /// # fn f() -> Result<Vec<AuthMethod>, cadmus::AdminError> { Ok(
    /// vec![
    ///     AuthMethod::Password,
    ///     AuthMethod::Google(OAuthClient::from_env("GOOGLE")?),
    ///     AuthMethod::Facebook(OAuthClient::from_env("FACEBOOK")?),
    /// ]
    /// # ) }
    /// ```
    pub methods: Vec<AuthMethod>,
    /// Whether someone without an account may get one by logging in through another site
    /// (default: no, only existing accounts may log in).
    pub signup: Signup,
    /// Groups that accounts created by [`Signup`] are put in, by name. New accounts are staff
    /// without permissions of their own, so these groups decide what they may do.
    pub signup_groups: Vec<String>,
    /// How long a login lasts (default 1 hour). For apps this is the access token's
    /// lifetime; they stay logged in with refresh tokens (see `refresh_lifetime`).
    pub token_lifetime: Duration,
    /// How long an app stays logged in through refresh tokens without logging in again
    /// (default 30 days). Each refresh gives a new token; zero turns refresh tokens off.
    pub refresh_lifetime: Duration,
    /// The longest an app stays logged in from when it logged in, however often it
    /// refreshes (default zero: no limit, so an app used at least once every
    /// `refresh_lifetime` stays logged in for ever). E.g. 90 days.
    pub login_max_lifetime: Duration,
    /// Refuse accounts without two-factor authentication (default `false`).
    pub totp_required: bool,
    /// Send the login cookie over HTTPS only (default `true`). Turn it off only on your own
    /// machine, where the server speaks plain HTTP.
    pub cookie_secure: bool,
    /// Login attempts allowed per account in one lockout period; `0` for no limit (default 5).
    pub login_max_attempts: u32,
    /// Length of the lockout period (default 5 minutes).
    pub login_lockout: Duration,
    /// Whether accounts may make API keys for programs calling the REST API (default
    /// `true`). Turned off, existing keys stop working.
    pub api_keys: bool,
    /// The app people log in to through the REST API: where e-mailed links point and which
    /// addresses providers may send people back to.
    pub app: AppSettings,
}

/// The app (a web or mobile front end) whose users log in through the REST API.
#[derive(Debug, Clone, Default)]
pub struct AppSettings {
    /// Where the app is, e.g. `https://app.example.com`. E-mailed login links, sign-up
    /// confirmations and password resets for API users point here (see `links`); the
    /// endpoints that send them are off until it is set.
    pub url: Option<String>,
    /// Addresses of the app that providers may send people back to with a code, for
    /// `POST /api/auth/<provider>` with `code` and `redirect_uri`. Exact matches only; each
    /// must also be registered with the provider.
    pub redirect_uris: Vec<String>,
    /// Paths in the app for each e-mailed link; `{token}` is replaced by the token.
    pub links: AppLinks,
}

/// Where in the app each e-mailed link goes, as paths under [`AppSettings::url`] (or full
/// addresses). `{token}` is replaced by the link's token, which the app then sends back to
/// the API.
#[derive(Debug, Clone)]
pub struct AppLinks {
    /// A login link: send the token to `POST /api/auth/link/verify` (default
    /// `/login/link?token={token}`).
    pub login: String,
    /// A sign-up confirmation: send it to `POST /api/auth/register/verify` (default
    /// `/register/verify?token={token}`).
    pub register: String,
    /// A password reset: send it with the new password to `POST /api/auth/password/reset`
    /// (default `/password/reset?token={token}`).
    pub reset: String,
}

impl Default for AppLinks {
    fn default() -> Self {
        Self {
            login: "/login/link?token={token}".into(),
            register: "/register/verify?token={token}".into(),
            reset: "/password/reset?token={token}".into(),
        }
    }
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            methods: vec![AuthMethod::Password],
            signup: Signup::Closed,
            signup_groups: Vec::new(),
            token_lifetime: Duration::from_secs(3600),
            refresh_lifetime: Duration::from_secs(30 * 24 * 3600),
            login_max_lifetime: Duration::ZERO,
            totp_required: false,
            cookie_secure: true,
            login_max_attempts: 5,
            login_lockout: Duration::from_secs(300),
            api_keys: true,
            app: AppSettings::default(),
        }
    }
}

/// A way to log in.
///
/// Logging in through another site matches the account by the e-mail address that site
/// vouches for, and remembers the link, so later logins work even if the address changes.
/// Each site needs an app registered with it; its *redirect URI* is
/// `<server.public_url><admin.path>/auth/<name>/callback`, e.g.
/// `https://shop.example.com/admin/auth/google/callback`.
#[derive(Debug, Clone)]
pub enum AuthMethod {
    /// Username or e-mail address and password. Adds "Forgot your password?", which e-mails
    /// a link to choose a new one.
    Password,
    /// A login link e-mailed to the account's address, valid once for 15 minutes. Sent with
    /// [`MailSettings`]; needs `server.public_url` for the link.
    MagicLink,
    /// Sign in with Google (OpenID Connect).
    Google(OAuthClient),
    /// Sign in with a Microsoft account (OpenID Connect).
    Microsoft {
        /// The registered app.
        client: OAuthClient,
        /// `common` (work, school and personal accounts), `organizations`, `consumers`, or
        /// your directory's ID to admit only its members. With one directory its e-mail
        /// addresses are trusted; with the shared ones, only if the app is set up to send
        /// the optional `xms_edov` claim.
        tenant: String,
    },
    /// Sign in with GitHub. The account's primary, verified e-mail address is used.
    GitHub(OAuthClient),
    /// Log in with Facebook.
    Facebook(OAuthClient),
    /// Any other OpenID Connect provider: Okta, Auth0, Keycloak, GitLab, Apple, …
    Oidc(OidcProvider),
}

impl AuthMethod {
    /// The name used in URLs, e.g. `google`.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Password => "password",
            Self::MagicLink => "magic-link",
            Self::Google(_) => "google",
            Self::Microsoft { .. } => "microsoft",
            Self::GitHub(_) => "github",
            Self::Facebook(_) => "facebook",
            Self::Oidc(provider) => &provider.name,
        }
    }
}

/// An app registered with another site, which lets this one ask it who is logging in.
#[derive(Clone)]
pub struct OAuthClient {
    /// The app's public identifier.
    pub client_id: String,
    /// The app's secret; keep it in the environment. It may be empty for an OpenID Connect
    /// provider (Google, Microsoft, `oidc`) that apps log in with by sending its ID tokens to
    /// `POST /api/auth/<name>`, as with a single-tenant directory or Firebase: see
    /// [`OAuthClient::without_secret`].
    pub client_secret: String,
    /// Other client IDs of yours whose ID tokens are accepted at `POST /api/auth/<name>`,
    /// such as the iOS and Android apps' own IDs at Google. `client_id` always is.
    pub audiences: Vec<String>,
}

impl OAuthClient {
    /// An app with this identifier and secret.
    #[must_use]
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            audiences: Vec::new(),
        }
    }

    /// An app registered without a secret, for an OpenID Connect provider that apps log in
    /// with by sending its ID tokens (or a code they got with PKCE) to
    /// `POST /api/auth/<name>`. The provider's sign-in button and redirects on the admin's
    /// login page are off, as they need a secret.
    #[must_use]
    pub fn without_secret(client_id: impl Into<String>) -> Self {
        Self::new(client_id, String::new())
    }

    /// Also accepts ID tokens issued to these client IDs (see [`OAuthClient::audiences`]).
    #[must_use]
    pub fn audiences<I, S>(mut self, client_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.audiences.extend(
            client_ids
                .into_iter()
                .map(Into::into)
                .map(|id: String| id.trim().to_owned())
                .filter(|id| !id.is_empty()),
        );
        self
    }

    /// Reads `<PREFIX>_CLIENT_ID` and `<PREFIX>_CLIENT_SECRET` from the environment, e.g.
    /// `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` for `from_env("GOOGLE")`, and the
    /// optional `<PREFIX>_AUDIENCES`: other client IDs, separated by commas, whose ID tokens
    /// are accepted too.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] naming the variable that is missing.
    pub fn from_env(prefix: &str) -> Result<Self, AdminError> {
        let audiences = env_opt(&format!("{prefix}_AUDIENCES")).unwrap_or_default();
        Ok(Self::new(
            env(&format!("{prefix}_CLIENT_ID"))?,
            env(&format!("{prefix}_CLIENT_SECRET"))?,
        )
        .audiences(audiences.split(',')))
    }

    /// Like [`OAuthClient::from_env`], but `None` while `<PREFIX>_CLIENT_ID` is unset or
    /// empty, so a provider can be listed before its app is registered:
    ///
    /// ```ignore
    /// if let Some(client) = OAuthClient::from_env_if_set("GOOGLE")? {
    ///     methods.push(AuthMethod::Google(client));
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the client ID is set but the secret is not.
    pub fn from_env_if_set(prefix: &str) -> Result<Option<Self>, AdminError> {
        if env_opt(&format!("{prefix}_CLIENT_ID")).is_none() {
            return Ok(None);
        }
        Self::from_env(prefix).map(Some)
    }
}

// Hand-written so the secret can never reach a log line.
impl std::fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClient")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<hidden>")
            .field("audiences", &self.audiences)
            .finish()
    }
}

/// An OpenID Connect provider not built in.
#[derive(Debug, Clone)]
pub struct OidcProvider {
    /// Used in URLs: lowercase letters, digits and `-`, e.g. `okta`.
    pub name: String,
    /// Shown on the login button: "Continue with `label`".
    pub label: String,
    /// The provider's issuer URL, e.g. `https://acme.okta.com`; its settings are read from
    /// `<issuer>/.well-known/openid-configuration`.
    pub issuer: String,
    /// The registered app.
    pub client: OAuthClient,
    /// Whether the provider's e-mail addresses may be trusted when it does not say they
    /// were verified (no `email_verified` claim). Only for providers whose users cannot
    /// choose their own address, such as your company's directory.
    pub trust_email: bool,
}

impl OidcProvider {
    /// A provider named `name` (in URLs) and `label` (on the button).
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        label: impl Into<String>,
        issuer: impl Into<String>,
        client: OAuthClient,
    ) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            issuer: issuer.into(),
            client,
            trust_email: false,
        }
    }
}

/// Who may get an account by logging in through another site.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Signup {
    /// Nobody: only existing accounts may log in (the default). Give people an account with
    /// their e-mail address first, on the Users page.
    #[default]
    Closed,
    /// People whose verified address is at one of these domains, e.g. `acme.com`.
    Domains(Vec<String>),
    /// Anyone with a verified address.
    Open,
}

/// The admin's address and look.
#[derive(Debug, Clone)]
pub struct AdminSettings {
    /// URL prefix (default `/admin`).
    pub path: String,
    /// Title in the header and browser tab (default "Administration").
    pub site_title: String,
    /// Accent colour, `#rgb` or `#rrggbb` (default `#4f46e5`).
    pub accent_color: String,
    /// Image shown next to the title.
    pub logo_url: Option<String>,
    /// Light, dark, or the visitor's preference (default).
    pub theme: Theme,
    /// Extra stylesheet loaded after the built-in one.
    pub custom_css_url: Option<String>,
    /// Text in the page footer.
    pub footer_text: Option<String>,
    /// Rows per list page (default 25).
    pub page_size: u64,
    /// Extra links in the navigation.
    pub nav_links: Vec<NavLink>,
    /// Load Fira Sans from Google Fonts (default); `false` uses the system typeface and makes
    /// no request to another site.
    pub web_fonts: bool,
    /// Directory whose files replace the built-in templates of the same name.
    pub template_dir: Option<PathBuf>,
}

impl Default for AdminSettings {
    fn default() -> Self {
        let ui = UiSettings::default();
        Self {
            path: "/admin".to_owned(),
            site_title: ui.site_title,
            accent_color: ui.accent_color,
            logo_url: ui.logo_url,
            theme: ui.theme,
            custom_css_url: ui.custom_css_url,
            footer_text: ui.footer_text,
            page_size: ui.page_size,
            nav_links: ui.nav_links,
            web_fonts: ui.web_fonts,
            template_dir: ui.template_dir,
        }
    }
}

impl AdminSettings {
    /// The look, checked.
    pub(crate) fn ui(&self) -> Result<UiSettings, AdminError> {
        if self.page_size == 0 {
            return Err(AdminError::Config(
                "admin.page_size must be at least 1".into(),
            ));
        }
        let accent = UiSettings::default()
            .accent_color(&self.accent_color)
            .map_err(|e| AdminError::Config(format!("admin.accent_color: {}", config_text(e))))?
            .accent_color;
        Ok(UiSettings {
            site_title: self.site_title.clone(),
            accent_color: accent,
            logo_url: self.logo_url.clone(),
            theme: self.theme,
            custom_css_url: self.custom_css_url.clone(),
            footer_text: self.footer_text.clone(),
            page_size: self.page_size,
            nav_links: self.nav_links.clone(),
            web_fonts: self.web_fonts,
            template_dir: self.template_dir.clone(),
        })
    }
}

/// The REST API.
#[derive(Debug, Clone)]
pub struct ApiSettings {
    /// URL prefix (default `/api`).
    pub path: String,
    /// Send people who open an API address in their browser to the home page (default
    /// `true`). Turn it off when some addresses under the API path are meant to be opened
    /// in a browser, such as links handed out to people.
    pub browser_redirect: bool,
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self {
            path: "/api".to_owned(),
            browser_redirect: true,
        }
    }
}

/// The API documentation at `<api path>/docs`, `/redoc` and `/openapi.json`.
#[derive(Clone)]
pub struct DocsSettings {
    /// Serve the documentation (default `true`).
    pub enabled: bool,
    /// Set together with `password` to ask for them before showing the documentation.
    pub username: Option<String>,
    /// See `username`; usually `Some(env("DOCS_PASSWORD")?)`.
    pub password: Option<String>,
    /// Title of the API (default: the site title followed by "API").
    pub title: Option<String>,
    /// Version shown in the documentation (default `0.1.0`).
    pub version: String,
    /// Introduction shown at the top; Markdown.
    pub description: Option<String>,
    /// Where Swagger UI's script is loaded from, to host it yourself (default: jsDelivr).
    pub swagger_js_url: Option<String>,
    /// Where Swagger UI's stylesheet is loaded from (default: jsDelivr).
    pub swagger_css_url: Option<String>,
    /// Where ReDoc's script is loaded from (default: jsDelivr).
    pub redoc_js_url: Option<String>,
}

impl Default for DocsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            username: None,
            password: None,
            title: None,
            version: "0.1.0".to_owned(),
            description: None,
            swagger_js_url: None,
            swagger_css_url: None,
            redoc_js_url: None,
        }
    }
}

// Hand-written so the password can never reach a log line.
impl std::fmt::Debug for DocsSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocsSettings")
            .field("enabled", &self.enabled)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .field("title", &self.title)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// The public status page at `/`.
#[derive(Debug, Clone)]
pub struct HomeSettings {
    /// Serve the page (default `true`); it also sends browsers that open an API URL there.
    pub enabled: bool,
    /// Name shown on the page (default: the site title).
    pub title: Option<String>,
    /// One line under the name.
    pub tagline: Option<String>,
}

impl Default for HomeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            title: None,
            tagline: None,
        }
    }
}

/// How many requests each caller may make; over the limit, requests are answered with `429
/// Too Many Requests` and a `Retry-After` header.
///
/// A caller is an account that is logged in (with a token or the admin's cookie), an API
/// key, or, for everyone else, the client's address (see `server.client_ip_header` behind a
/// proxy). Each has its own allowance, which may be used all at once and refills evenly.
/// Responses carry `RateLimit-Limit`, `RateLimit-Remaining` and `RateLimit-Reset`.
///
/// ```ignore
/// rate_limit: RateLimitSettings {
///     anonymous: env_or("RATE_LIMIT_ANONYMOUS", Rate::per_minute(120))?,
///     rules: vec![RateRule::new("/api/orders", Rate::per_minute(10)).methods(["POST"])],
///     ..Default::default()
/// },
/// ```
///
/// Counters are kept in memory, per process; see [`crate::App::rate_limit_store`] for
/// several instances. Login attempts have their own, stricter limit
/// (`auth.login_max_attempts`).
#[derive(Clone, Debug)]
pub struct RateLimitSettings {
    /// `false` turns request limits off (default `true`).
    pub enabled: bool,
    /// For callers that are not logged in, per address (default 120 a minute).
    pub anonymous: Rate,
    /// For each account that is logged in, and each API key (default 600 a minute).
    pub logged_in: Rate,
    /// For the admin's pages, per caller. `None` (the default) leaves them unlimited for
    /// staff who logged in, while callers who have not (the login page) count as
    /// `anonymous`. The REST API and your own routes always count.
    pub admin: Option<Rate>,
    /// Limits for some paths instead of the ones above; the first that matches is used, and
    /// each has its own counter. Models can also have one: [`crate::ModelOptions::rate_limit`].
    pub rules: Vec<RateRule>,
}

impl Default for RateLimitSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            anonymous: Rate::per_minute(120),
            logged_in: Rate::per_minute(600),
            admin: None,
            rules: Vec::new(),
        }
    }
}

/// Sending e-mail. Until `url` is set, messages are written to the log instead, so on your
/// own machine login links can be copied from the terminal.
#[derive(Clone, Default)]
pub struct MailSettings {
    /// The SMTP server, e.g. `smtps://user:password@smtp.example.com` (TLS, port 465) or
    /// `smtp://user:password@smtp.example.com:587?tls=required` (STARTTLS). It holds a
    /// password, so usually `env_opt("MAIL_URL")`.
    pub url: Option<String>,
    /// Who messages come from, e.g. `Shop <noreply@shop.example.com>`. Required with `url`.
    pub from: Option<String>,
}

// The URL holds a password.
impl std::fmt::Debug for MailSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailSettings")
            .field("url", &self.url.as_ref().map(|_| "<hidden>"))
            .field("from", &self.from)
            .finish()
    }
}

/// The cache ([`crate::Cache`]): this process's memory until `url` names a Redis server.
#[derive(Clone)]
pub struct CacheSettings {
    /// `memory://` (the default when unset) or a Redis server: `redis://host:6379/0`, or
    /// `rediss://user:password@host:6380` for TLS (with the `redis` feature). Usually
    /// `env_opt("CACHE_URL")`, as it can hold a password.
    pub url: Option<String>,
    /// Put before every key, so that several apps can share one Redis (default `cadmus:`).
    pub prefix: String,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            url: None,
            prefix: "cadmus:".into(),
        }
    }
}

// The URL can hold a password.
impl std::fmt::Debug for CacheSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheSettings")
            .field("url", &self.url.as_ref().map(|_| "<hidden>"))
            .field("prefix", &self.prefix)
            .finish()
    }
}

/// File uploads. Off until `storage_url` is set.
#[derive(Debug, Clone)]
pub struct UploadSettings {
    /// Where files are kept: `file:///absolute/path`, `s3://bucket/prefix`,
    /// `az://container/prefix` or `gs://bucket/prefix`. The backend's credentials
    /// (`AWS_ACCESS_KEY_ID`, …) are read from the environment.
    pub storage_url: Option<String>,
    /// Largest file accepted, in bytes (default 1 GiB).
    pub max_file_bytes: u64,
    /// Largest chunk of a resumable upload, in bytes (default 8 MiB).
    pub max_chunk_bytes: u64,
    /// How long a resumable upload is kept after it last changed (default a day): an
    /// unfinished one is then removed with its pieces, a finished one forgets its file.
    pub expire_after: Duration,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            storage_url: None,
            max_file_bytes: crate::uploads::DEFAULT_MAX_FILE_BYTES,
            max_chunk_bytes: crate::uploads::DEFAULT_MAX_CHUNK_BYTES as u64,
            expire_after: crate::uploads::DEFAULT_EXPIRE_AFTER,
        }
    }
}

/// Loads `.env` from the working directory once, without overriding variables already set.
/// A missing file is normal in production, where the platform sets the variables.
fn load_dotenv() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = dotenvy::dotenv();
    });
}

/// Reads a required environment variable (after loading `.env`).
///
/// # Errors
/// Returns [`AdminError::Config`] naming the variable if it is unset or empty.
pub fn env(key: &str) -> Result<String, AdminError> {
    env_opt(key).ok_or_else(|| AdminError::Config(format!("{key} is not set (add it to .env)")))
}

/// Reads an optional environment variable (after loading `.env`); empty counts as unset.
#[must_use]
pub fn env_opt(key: &str) -> Option<String> {
    load_dotenv();
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

/// Reads a list from an environment variable (after loading `.env`): its entries separated
/// by commas, with spaces around them trimmed and empty ones skipped. Unset gives an empty
/// list.
#[must_use]
pub fn env_list(key: &str) -> Vec<String> {
    env_opt(key).map(|v| split_list(&v)).unwrap_or_default()
}

/// The entries of a comma-separated list, trimmed, without empty ones.
pub(crate) fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Reads an environment variable as any type that parses from text (`bool`, numbers,
/// [`LogLevel`], `String`, …), or returns `default` when it is unset.
///
/// Booleans also accept `1`/`0` and `yes`/`no`.
///
/// # Errors
/// Returns [`AdminError::Config`] naming the variable if it is set but does not parse.
pub fn env_or<T: std::str::FromStr + 'static>(key: &str, default: T) -> Result<T, AdminError> {
    let Some(text) = env_opt(key) else {
        return Ok(default);
    };
    let normalised = if std::any::TypeId::of::<T>() == std::any::TypeId::of::<bool>() {
        match text.trim().to_ascii_lowercase().as_str() {
            "1" | "yes" | "true" | "on" => "true".to_owned(),
            "0" | "no" | "false" | "off" => "false".to_owned(),
            _ => text.clone(),
        }
    } else {
        text.trim().to_owned()
    };
    normalised
        .parse::<T>()
        .map_err(|_| AdminError::Config(format!("{key} has an invalid value `{text}`")))
}

/// The message of a configuration error, without its prefix.
fn config_text(error: AdminError) -> String {
    match error {
        AdminError::Config(message) => message,
        other => other.to_string(),
    }
}
