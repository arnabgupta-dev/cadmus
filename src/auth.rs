//! Authentication: password + optional TOTP second factor, issuing a signed JWT that is
//! accepted either as an `HttpOnly` cookie (browser) or a `Bearer` token (API clients).

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::Argon2;
use argon2::password_hash::PasswordHasher;
use async_trait::async_trait;
use axum::extract::{ConnectInfo, FromRequestParts, OptionalFromRequestParts};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::Digest;

use crate::AdminState;
use crate::access::{Access, Action};
use crate::error::{AdminError, ApiError};

pub(crate) const COOKIE: &str = "admin_token";
const MIN_SECRET_BYTES: usize = 32;
const TOTP_STEP_SECS: u64 = 30;

/// Authentication settings. Build in code, or load with [`AuthConfig::from_env`].
#[derive(Clone)]
pub struct AuthConfig {
    jwt_secret: Vec<u8>,
    /// Secrets used before `jwt_secret`: what they signed is still accepted, never signed.
    previous_secrets: Vec<Vec<u8>>,
    pub(crate) token_ttl_secs: u64,
    /// How long an app's login lasts through refresh tokens; `0` for no refresh tokens.
    pub(crate) refresh_ttl_secs: u64,
    /// The longest an app's login lasts from when it logged in, however often it is
    /// refreshed; `0` for no limit.
    pub(crate) login_max_secs: u64,
    pub(crate) totp_required: bool,
    pub(crate) cookie_secure: bool,
    pub(crate) login_max_attempts: u32,
    pub(crate) login_lockout_secs: u64,
    pub(crate) client_ip_header: Option<HeaderName>,
    /// How many proxies of the app's own add an entry to `client_ip_header`.
    pub(crate) client_ip_proxies: usize,
    /// How people may log in: password, other sites, or both.
    pub(crate) methods: Arc<crate::oauth::Methods>,
    /// Whether the REST API accepts API keys.
    pub(crate) api_keys: bool,
}

// Hand-written so the signing secret can never reach a log line.
impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthConfig")
            .field("jwt_secret", &"<redacted>")
            .field("previous_secrets", &self.previous_secrets.len())
            .field("token_ttl_secs", &self.token_ttl_secs)
            .field("refresh_ttl_secs", &self.refresh_ttl_secs)
            .field("login_max_secs", &self.login_max_secs)
            .field("totp_required", &self.totp_required)
            .field("cookie_secure", &self.cookie_secure)
            .field("login_max_attempts", &self.login_max_attempts)
            .field("login_lockout_secs", &self.login_lockout_secs)
            .field("client_ip_header", &self.client_ip_header)
            .field("client_ip_proxies", &self.client_ip_proxies)
            .field("password_login", &self.methods.password)
            .field("api_keys", &self.api_keys)
            .field(
                "providers",
                &self
                    .methods
                    .providers
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl AuthConfig {
    /// Creates a config that signs tokens with `jwt_secret` (HS256).
    ///
    /// Defaults: 1-hour tokens, TOTP optional per user, `Secure` cookies, and at most 5 login
    /// attempts per account in 5 minutes.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the secret is shorter than 32 bytes.
    pub fn new(jwt_secret: impl Into<Vec<u8>>) -> Result<Self, AdminError> {
        let jwt_secret = jwt_secret.into();
        if jwt_secret.len() < MIN_SECRET_BYTES {
            return Err(AdminError::Config(format!(
                "the JWT secret must be at least {MIN_SECRET_BYTES} bytes"
            )));
        }
        Ok(Self {
            jwt_secret,
            previous_secrets: Vec::new(),
            token_ttl_secs: 3600,
            refresh_ttl_secs: 30 * 24 * 3600,
            login_max_secs: 0,
            totp_required: false,
            cookie_secure: true,
            login_max_attempts: 5,
            login_lockout_secs: 300,
            client_ip_header: None,
            client_ip_proxies: 1,
            methods: Arc::new(crate::oauth::Methods::password_only()),
            api_keys: true,
        })
    }

    /// Reads the config from the environment.
    ///
    /// | Variable | Meaning |
    /// |---|---|
    /// | `ADMIN_JWT_SECRET` | **Required.** Token signing secret, at least 32 bytes |
    /// | `ADMIN_JWT_PREVIOUS_SECRETS` | Secrets used before it, separated by commas: tokens they signed keep working (see [`AuthConfig::previous_secrets`]) |
    /// | `ADMIN_JWT_TTL_SECS` | Token lifetime in seconds (default 3600) |
    /// | `ADMIN_LOGIN_MAX_LIFETIME_SECS` | The longest an app's login lasts through refresh tokens, from when it logged in; `0` for no limit (default 0) |
    /// | `ADMIN_TOTP_REQUIRED` | `true` refuses users without a TOTP secret (default `false`) |
    /// | `ADMIN_COOKIE_SECURE` | `false` allows the cookie over plain HTTP, for local development only (default `true`) |
    /// | `ADMIN_LOGIN_MAX_ATTEMPTS` | Login attempts allowed per account in one lockout period; `0` disables the limit (default 5) |
    /// | `ADMIN_LOGIN_LOCKOUT_SECS` | Length of the lockout period in seconds (default 300) |
    /// | `ADMIN_CLIENT_IP_HEADER` | Header your reverse proxy sets to the client's address, e.g. `X-Forwarded-For` (default: use the connection's address) |
    /// | `ADMIN_CLIENT_IP_PROXIES` | How many proxies of yours, one behind the other, add to that header (default 1) |
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a variable is missing or invalid.
    pub fn from_env() -> Result<Self, AdminError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Same as [`AuthConfig::from_env`] but reads from `lookup`.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a value is missing or invalid.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, AdminError> {
        let secret = lookup("ADMIN_JWT_SECRET")
            .ok_or_else(|| AdminError::Config("ADMIN_JWT_SECRET is not set".into()))?;
        let mut config = Self::new(secret)?;
        if let Some(v) = lookup("ADMIN_JWT_PREVIOUS_SECRETS") {
            config = config.previous_secrets(crate::settings::split_list(&v))?;
        }
        if let Some(v) = lookup("ADMIN_LOGIN_MAX_LIFETIME_SECS") {
            config.login_max_secs = v.parse().map_err(|_| {
                AdminError::Config(
                    "ADMIN_LOGIN_MAX_LIFETIME_SECS must be a non-negative integer".into(),
                )
            })?;
        }
        if let Some(v) = lookup("ADMIN_JWT_TTL_SECS") {
            config.token_ttl_secs = v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                AdminError::Config("ADMIN_JWT_TTL_SECS must be a positive integer".into())
            })?;
        }
        if let Some(v) = lookup("ADMIN_TOTP_REQUIRED") {
            config.totp_required = parse_bool("ADMIN_TOTP_REQUIRED", &v)?;
        }
        if let Some(v) = lookup("ADMIN_COOKIE_SECURE") {
            config.cookie_secure = parse_bool("ADMIN_COOKIE_SECURE", &v)?;
        }
        if let Some(v) = lookup("ADMIN_LOGIN_MAX_ATTEMPTS") {
            config.login_max_attempts = v.parse().map_err(|_| {
                AdminError::Config("ADMIN_LOGIN_MAX_ATTEMPTS must be a non-negative integer".into())
            })?;
        }
        if let Some(v) = lookup("ADMIN_LOGIN_LOCKOUT_SECS") {
            config.login_lockout_secs =
                v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                    AdminError::Config("ADMIN_LOGIN_LOCKOUT_SECS must be a positive integer".into())
                })?;
        }
        if let Some(v) = lookup("ADMIN_CLIENT_IP_HEADER").filter(|v| !v.is_empty()) {
            config = config.client_ip_header(&v)?;
        }
        if let Some(v) = lookup("ADMIN_CLIENT_IP_PROXIES") {
            let count = v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| {
                AdminError::Config("ADMIN_CLIENT_IP_PROXIES must be a positive integer".into())
            })?;
            config = config.client_ip_proxies(count);
        }
        Ok(config)
    }

    /// Sets the token lifetime in seconds.
    #[must_use]
    pub fn token_ttl_secs(mut self, secs: u64) -> Self {
        self.token_ttl_secs = secs.max(1);
        self
    }

    /// How long an app's login lasts through refresh tokens (default 30 days); `0` turns
    /// refresh tokens off, so API logins end with their access token.
    #[must_use]
    pub fn refresh_ttl_secs(mut self, secs: u64) -> Self {
        self.refresh_ttl_secs = secs;
        self
    }

    /// The longest an app's login lasts from when it logged in, however often its refresh
    /// token is traded for a new one; `0` (the default) for no limit, so a login used at
    /// least once every [`AuthConfig::refresh_ttl_secs`] lasts for ever.
    #[must_use]
    pub fn login_max_lifetime_secs(mut self, secs: u64) -> Self {
        self.login_max_secs = secs;
        self
    }

    /// Secrets used before the current one. Login tokens, admin cookies and e-mailed links
    /// they signed are still accepted until they expire; everything new is signed with the
    /// current secret. So to change the secret without logging anyone out, make the old one
    /// the previous secret, and remove it once the longest-lived of those has expired
    /// (`token_ttl_secs`, or the longest e-mailed link, whichever is longer).
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a secret is shorter than 32 bytes.
    pub fn previous_secrets<S: Into<Vec<u8>>>(
        mut self,
        secrets: impl IntoIterator<Item = S>,
    ) -> Result<Self, AdminError> {
        let secrets: Vec<Vec<u8>> = secrets.into_iter().map(Into::into).collect();
        if secrets.iter().any(|s| s.len() < MIN_SECRET_BYTES) {
            return Err(AdminError::Config(format!(
                "each previous secret must be at least {MIN_SECRET_BYTES} bytes"
            )));
        }
        self.previous_secrets = secrets;
        Ok(self)
    }

    /// The current secret, then the previous ones.
    fn secrets(&self) -> impl Iterator<Item = &[u8]> {
        std::iter::once(self.jwt_secret.as_slice())
            .chain(self.previous_secrets.iter().map(Vec::as_slice))
    }

    /// Refuses logins from users that have no TOTP secret.
    #[must_use]
    pub fn totp_required(mut self, required: bool) -> Self {
        self.totp_required = required;
        self
    }

    /// Limits login attempts: at most `max_attempts` per account, and four times that per
    /// client address, in any `lockout_secs` seconds. `max_attempts == 0` removes the limit.
    #[must_use]
    pub fn login_limit(mut self, max_attempts: u32, lockout_secs: u64) -> Self {
        self.login_max_attempts = max_attempts;
        self.login_lockout_secs = lockout_secs.max(1);
        self
    }

    /// Names the header that carries the client's address when the app runs behind a reverse
    /// proxy, e.g. `X-Forwarded-For`. Each proxy adds the address it was reached from at the
    /// end, so the entry used is the one your own proxies added: the last, or with
    /// [`AuthConfig::client_ip_proxies`] more than one, that many from the end. Without this,
    /// the address of the connection is used, and behind a proxy that is the proxy's.
    ///
    /// Only set this if the proxy always sets the header: otherwise clients can send it
    /// themselves and pick the address they are counted under.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if `name` is not a valid header name.
    pub fn client_ip_header(mut self, name: &str) -> Result<Self, AdminError> {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AdminError::Config(format!("`{name}` is not a valid header name")))?;
        self.client_ip_header = Some(name);
        Ok(self)
    }

    /// How many proxies of yours, one behind the other, add an entry to
    /// [`AuthConfig::client_ip_header`] (default 1). Behind a CDN and then a load balancer, it
    /// is 2: the load balancer adds the CDN's address, and the client's is the entry before.
    /// Set it to more than there are, and clients can pick the address they are counted under;
    /// set it to fewer, and everyone is counted as one of your proxies.
    ///
    /// `0` counts as 1.
    #[must_use]
    pub fn client_ip_proxies(mut self, count: usize) -> Self {
        self.client_ip_proxies = count.max(1);
        self
    }

    /// The address a request came from, for rate limiting.
    pub(crate) fn client_ip(&self, parts: &Parts) -> Option<IpAddr> {
        let forwarded = self.client_ip_header.as_ref().and_then(|name| {
            // Several lines of the header make one list, in order.
            let entries: Vec<&str> = parts
                .headers
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .collect();
            // The entry the furthest of your proxies added. With fewer entries than proxies,
            // the request did not pass them all, and each entry is one of theirs: the first
            // is still the furthest.
            let entry = match entries.len().checked_sub(self.client_ip_proxies) {
                Some(index) => entries.get(index),
                None => entries.first(),
            };
            forwarded_address(entry?)
        });
        forwarded.or_else(|| {
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|peer| peer.0.ip())
        })
    }

    /// Whether the REST API accepts API keys, which accounts make on their API keys page
    /// (default `true`). Turned off, existing keys stop working and the page is hidden.
    #[must_use]
    pub fn api_keys(mut self, enabled: bool) -> Self {
        self.api_keys = enabled;
        self
    }

    /// Controls the cookie's `Secure` flag; turn off only for local HTTP development.
    #[must_use]
    pub fn cookie_secure(mut self, secure: bool) -> Self {
        self.cookie_secure = secure;
        self
    }

    /// Signs a login token for `username`, whose password hash is `password_hash`.
    pub(crate) fn issue(&self, username: &str, password_hash: &str) -> Result<String, AdminError> {
        let now = unix_now();
        let claims = Claims {
            pw: fingerprint(password_hash),
            sub: username.to_owned(),
            iat: now,
            exp: now + self.token_ttl_secs,
            csrf: rand::random::<[u8; 16]>()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            imp: None,
        };
        jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&self.jwt_secret)
                .map_err(|e| AdminError::Config(format!("could not create signing key: {e}")))?,
        )
        .map_err(|e| AdminError::Config(format!("could not sign token: {e}")))
    }

    /// Signs a login token for `username` that a member of staff uses while signed in as
    /// it, under the impersonation `grant`, until `exp`. It is signed with a key of its own,
    /// so that a server that knows nothing of impersonation refuses it rather than taking it
    /// for an ordinary login.
    pub(crate) fn issue_impersonation(
        &self,
        username: &str,
        password_hash: &str,
        grant: &str,
        exp: u64,
    ) -> Result<String, AdminError> {
        let claims = Claims {
            pw: fingerprint(password_hash),
            sub: username.to_owned(),
            iat: unix_now(),
            exp,
            csrf: rand::random::<[u8; 16]>()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            imp: Some(grant.to_owned()),
        };
        self.seal(IMPERSONATION_PURPOSE, &claims)
    }

    /// Sets the login methods (see [`crate::settings::AuthSettings::methods`]).
    pub(crate) fn with_methods(mut self, methods: crate::oauth::Methods) -> Self {
        self.methods = Arc::new(methods);
        self
    }

    /// A key for one purpose, derived from the secret, so a token made for one purpose (such
    /// as a login in progress) can never pass for another (such as a session).
    fn purpose_key(secret: &[u8], purpose: &str) -> Vec<u8> {
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(secret).expect("HMAC accepts keys of any length");
        // An earlier name of the framework. Changing it would sign everything differently.
        mac.update(b"heraapi:");
        mac.update(purpose.as_bytes());
        mac.finalize().into_bytes().to_vec()
    }

    /// Signs `claims` (which must include `exp`) for `purpose`.
    pub(crate) fn seal<T: Serialize>(
        &self,
        purpose: &str,
        claims: &T,
    ) -> Result<String, AdminError> {
        jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            claims,
            &EncodingKey::from_secret(&Self::purpose_key(&self.jwt_secret, purpose))
                .map_err(|e| AdminError::Config(format!("could not create signing key: {e}")))?,
        )
        .map_err(|e| AdminError::Config(format!("could not sign token: {e}")))
    }

    /// Reads claims signed by [`AuthConfig::seal`] for `purpose`, if they are unexpired.
    pub(crate) fn open<T: serde::de::DeserializeOwned>(
        &self,
        purpose: &str,
        token: &str,
    ) -> Option<T> {
        self.secrets()
            .find_map(|secret| decode(&Self::purpose_key(secret, purpose), token))
    }

    /// The claims of a login token: an ordinary one, or one of a member of staff signed in
    /// as another account, which carries its grant. The grant is not checked here.
    pub(crate) fn verify(&self, token: &str) -> Option<Claims> {
        if let Some(claims) = self
            .secrets()
            .find_map(|secret| decode::<Claims>(secret, token))
        {
            // Only a token signed for impersonation may name a grant.
            return claims.imp.is_none().then_some(claims);
        }
        self.open::<Claims>(IMPERSONATION_PURPOSE, token)
            .filter(|claims| claims.imp.is_some())
    }
}

/// The claims of `token` if `key` signed it and it is unexpired.
fn decode<T: serde::de::DeserializeOwned>(key: &[u8], token: &str) -> Option<T> {
    // `Validation::new` pins the algorithm and checks `exp`.
    let key = DecodingKey::from_secret(key).ok()?;
    jsonwebtoken::decode::<T>(token, &key, &Validation::new(Algorithm::HS256))
        .ok()
        .map(|data| data.claims)
}

fn parse_bool(key: &str, value: &str) -> Result<bool, AdminError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(AdminError::Config(format!("{key} must be true or false"))),
    }
}

/// Login request body (form or JSON).
#[derive(Deserialize)]
pub(crate) struct Credentials {
    pub(crate) username: String,
    pub(crate) password: String,
    #[serde(default)]
    pub(crate) totp: Option<String>,
}

/// What tokens of staff signed in as another account are signed for.
const IMPERSONATION_PURPOSE: &str = "impersonation";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Claims {
    pub(crate) sub: String,
    iat: u64,
    exp: u64,
    /// Random per-token value echoed by forms; proves a POST came from our own page.
    csrf: String,
    /// Fingerprint of the password hash the token was issued under: changing the password
    /// ends every login made with the old one. Missing in tokens from before 0.1.5, which
    /// are then refused.
    #[serde(default)]
    pw: String,
    /// The impersonation grant this token was issued under, for a member of staff signed in
    /// as the account; checked on every request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) imp: Option<String>,
}

/// An account allowed into the admin.
#[derive(Clone)]
pub struct AdminUser {
    /// Login name.
    pub username: String,
    /// Argon2 hash in PHC string format (see [`hash_password`]).
    pub password_hash: String,
    /// Base32 TOTP secret; `None` means no second factor for this user.
    pub totp_secret: Option<String>,
}

/// Where admin accounts come from. Implement this over your own users table;
/// [`EnvUserStore`] covers the single-operator case.
#[async_trait]
pub trait UserStore: Send + Sync {
    /// Looks up an account by login name.
    ///
    /// Also asked on every authenticated request: a login ends when the `password_hash`
    /// returned here is no longer the one it was made with.
    async fn find(&self, username: &str) -> Result<Option<AdminUser>, AdminError>;

    /// What the account may do, or `None` if it may no longer use the site at all.
    ///
    /// Called on every authenticated request, so the answer is always current.
    ///
    /// The default lets every account [`UserStore::find`] returns log in but do nothing
    /// ([`Access::none`]), and logs a warning once: a store that forgets this method fails
    /// closed. Override it to say what each account may do; return [`Access::superuser`] for
    /// accounts that may do everything.
    ///
    /// # Errors
    /// Whatever the lookup fails with; the request is then answered with a `500`.
    async fn access(&self, username: &str) -> Result<Option<Access>, AdminError> {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "the account store does not implement UserStore::access, so accounts may log \
                 in but do nothing; implement it to grant permissions"
            );
        });
        Ok(self.find(username).await?.map(|_| Access::none()))
    }

    /// The account named exactly `username`, and what it may do: [`UserStore::find`] and
    /// [`UserStore::access`] together, as every authenticated request asks.
    ///
    /// The default asks [`UserStore::find`], then [`UserStore::access`]. Override it when the
    /// store can answer both with one lookup.
    ///
    /// # Errors
    /// Whatever the lookups fail with; the request is then answered with a `500`.
    async fn find_with_access(
        &self,
        username: &str,
    ) -> Result<Option<(AdminUser, Option<Access>)>, AdminError> {
        let Some(user) = self.find(username).await? else {
            return Ok(None);
        };
        if user.username != username {
            return Ok(None);
        }
        let access = self.access(username).await?;
        Ok(Some((user, access)))
    }

    /// Called after each successful login with the account's username, e.g. to record the
    /// time. The default does nothing.
    ///
    /// # Errors
    /// Whatever the store fails with; the login is then refused with a `500`.
    async fn logged_in(&self, _username: &str) -> Result<(), AdminError> {
        Ok(())
    }

    /// Stores a new hash of the account's password, made by Cadmus after a login with a hash
    /// in an older format, such as `pbkdf2_sha256$...`. Return `true` if it was
    /// stored. The default stores nothing and returns `false`, so the old hash stays.
    ///
    /// Storing it ends the account's other logins, as a password change does, since login
    /// tokens are bound to the hash.
    ///
    /// # Errors
    /// Whatever the store fails with; it is logged and the login goes ahead.
    async fn set_password_hash(&self, _username: &str, _hash: &str) -> Result<bool, AdminError> {
        Ok(false)
    }

    /// Records that the account logged in with the authenticator code of time step `step`,
    /// and says whether that is allowed: `false` if this step or a later one was already
    /// used, which means the code is being replayed.
    ///
    /// Cadmus also remembers the codes it accepted, in memory, so with one process each code
    /// works once even with the default, which allows everything. Several processes share
    /// no memory: override it, storing the last step per account, to make codes single-use
    /// across all of them and across restarts.
    ///
    /// # Errors
    /// Whatever the store fails with; the login is then refused with a `500`.
    async fn accept_totp_step(&self, _username: &str, _step: u64) -> Result<bool, AdminError> {
        Ok(true)
    }

    /// Uses up the account's recovery code with this digest, and says whether there was one.
    /// Recovery codes stand in for an authenticator code once each, after a lost phone. The
    /// default has none.
    ///
    /// # Errors
    /// Whatever the store fails with; the login is then refused with a `500`.
    async fn use_recovery_code(&self, _username: &str, _digest: &str) -> Result<bool, AdminError> {
        Ok(false)
    }

    /// The account owning the API key with this digest, if the key exists and has not
    /// expired. The account's permissions still come from [`UserStore::access`], so a
    /// deactivated account's keys stop working. The default has no keys.
    ///
    /// # Errors
    /// Whatever the store fails with; the request is then answered with a `500`.
    async fn api_key(&self, _digest: &str) -> Result<Option<ApiKeyOwner>, AdminError> {
        Ok(None)
    }

    /// The account owning the API key with this digest, and what it may do:
    /// [`UserStore::api_key`] and [`UserStore::access`] together, as every request made with
    /// a key asks.
    ///
    /// The default asks [`UserStore::api_key`], then [`UserStore::access`]. Override it when
    /// the store can answer both with one lookup of the account.
    ///
    /// # Errors
    /// Whatever the lookups fail with; the request is then answered with a `500`.
    async fn api_key_with_access(
        &self,
        digest: &str,
    ) -> Result<Option<(ApiKeyOwner, Option<Access>)>, AdminError> {
        let Some(owner) = self.api_key(digest).await? else {
            return Ok(None);
        };
        let access = self.access(&owner.username).await?;
        Ok(Some((owner, access)))
    }
}

/// The account an API key belongs to, as [`UserStore::api_key`] finds it.
#[derive(Clone, Debug)]
pub struct ApiKeyOwner {
    /// Login name of the account the key acts as.
    pub username: String,
    /// The key may only read: adding, changing and deleting are refused.
    pub read_only: bool,
}

/// A single admin account defined by environment variables.
#[derive(Clone)]
pub struct EnvUserStore {
    user: AdminUser,
    /// The time step of the last authenticator code that was accepted.
    last_totp_step: Arc<AtomicU64>,
}

impl EnvUserStore {
    /// Reads `ADMIN_USERNAME`, `ADMIN_PASSWORD_HASH` (Argon2 PHC string) and, optionally,
    /// `ADMIN_TOTP_SECRET` (base32).
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a variable is missing or malformed.
    pub fn from_env() -> Result<Self, AdminError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Same as [`EnvUserStore::from_env`] but reads from `lookup`.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if a value is missing or malformed.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, AdminError> {
        let required =
            |key: &str| lookup(key).ok_or_else(|| AdminError::Config(format!("{key} is not set")));
        Self::new(AdminUser {
            username: required("ADMIN_USERNAME")?,
            password_hash: required("ADMIN_PASSWORD_HASH")?,
            totp_secret: lookup("ADMIN_TOTP_SECRET"),
        })
    }

    /// Wraps one account, validating its hash and TOTP secret up front.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the hash is not a PHC string or the secret is not base32.
    pub fn new(user: AdminUser) -> Result<Self, AdminError> {
        if !crate::passwords::is_known(&user.password_hash) {
            return Err(AdminError::Config(
                "the password hash is not an Argon2 PHC string or a supported PBKDF2 hash".into(),
            ));
        }
        if let Some(secret) = &user.totp_secret {
            decode_secret(secret)
                .ok_or_else(|| AdminError::Config("the TOTP secret is not valid base32".into()))?;
        }
        Ok(Self {
            user,
            last_totp_step: Arc::new(AtomicU64::new(0)),
        })
    }
}

#[async_trait]
impl UserStore for EnvUserStore {
    async fn find(&self, username: &str) -> Result<Option<AdminUser>, AdminError> {
        Ok((username == self.user.username).then(|| self.user.clone()))
    }

    /// The one operator may do everything.
    async fn access(&self, username: &str) -> Result<Option<Access>, AdminError> {
        Ok((username == self.user.username).then(Access::superuser))
    }

    async fn accept_totp_step(&self, _username: &str, step: u64) -> Result<bool, AdminError> {
        Ok(self.last_totp_step.fetch_max(step, Ordering::SeqCst) < step)
    }
}

/// [`hash_password`] on the blocking thread pool, for use from async code. At most as many
/// passwords are hashed or checked at once as the machine has processors, since each takes
/// about 19 MiB while it runs; the others wait their turn.
///
/// # Errors
/// Returns [`AdminError::Config`] if hashing fails, and a `503` [`AdminError::Custom`]
/// (`busy`) if no turn came within 10 seconds.
pub async fn hash_password_async(password: &str) -> Result<String, AdminError> {
    let password = password.to_owned();
    crate::passwords::in_turn(move || hash_password(&password)).await?
}

/// Hashes a password with Argon2id for storage in `ADMIN_PASSWORD_HASH` or your users table.
///
/// # Errors
/// Returns [`AdminError::Config`] if hashing fails.
pub fn hash_password(password: &str) -> Result<String, AdminError> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|e| AdminError::Config(format!("could not hash password: {e}")))
}

#[cfg(test)]
fn password_matches(password: &str, stored: &str) -> bool {
    crate::passwords::verify(password, stored).matches()
}

/// An address as proxies write it: `192.0.2.1` or `2001:db8::1`, with or without a port
/// (`192.0.2.1:4711`, `[2001:db8::1]:4711`), which some proxies add.
fn forwarded_address(entry: &str) -> Option<IpAddr> {
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| entry.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

/// The longest login name looked up: an e-mail address is at most 254 characters long.
pub(crate) const LONGEST_LOGIN_NAME: usize = 254;

/// Text someone typed, for the logs: control characters (a line break that would start a
/// made-up log line) are written as escapes, and it is cut to [`LONGEST_LOGIN_NAME`].
pub(crate) struct Typed<'a>(pub(crate) &'a str);

impl std::fmt::Display for Typed<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write as _;
        for c in cut(self.0, LONGEST_LOGIN_NAME).chars() {
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                f.write_char(c)?;
            }
        }
        Ok(())
    }
}

/// The start of `text`, at most `bytes` long, cut between characters.
pub(crate) fn cut(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut end = bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A valid hash of nothing in particular, to spend the same time on a login for an unknown
/// account as for a real one. Otherwise the response time would reveal which names exist.
fn decoy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash_password("no account has this password").unwrap_or_default())
}

/// Checks a username (or e-mail address) and password, counting the attempt against the
/// login limits. The account if they match, with the key its attempts are counted under:
/// call [`crate::limit::Limiter::succeeded`] with it once the whole login has passed.
///
/// A wrong name and a wrong password get the same [`AdminError::Unauthorized`]. Too many
/// attempts for one account or from one address get [`AdminError::RateLimited`] instead,
/// whether or not the password was right.
pub(crate) async fn check_password(
    state: &AdminState,
    credentials: &Credentials,
    address: Option<IpAddr>,
    place: crate::login_log::Place,
) -> Result<(AdminUser, String), AdminError> {
    if !state.auth.methods.password {
        return Err(AdminError::Forbidden(
            "password login is turned off on this site".into(),
        ));
    }
    let whole = credentials.username.trim();
    // No account has a longer name or address; cut, it is neither looked up nor kept whole
    // in the attempt counts and the audit log.
    let typed = cut(whole, LONGEST_LOGIN_NAME);
    // Look the account up first, so that its username and its e-mail address share one
    // attempt count; a name that matches nothing is counted as typed.
    let user = if typed.len() < whole.len() {
        None
    } else {
        state.users.find(typed).await?
    };
    let key = user
        .as_ref()
        .map_or_else(|| typed.to_lowercase(), |u| u.username.clone());
    if let Err(refused) = state.limiter.attempt_noting(&key, address).await {
        // Recorded once per lock-out, not at every attempt made while it lasts.
        if refused.first {
            tracing::warn!(login = %Typed(typed), ?address, "login attempts exhausted");
            crate::login_log::note(state, crate::login_log::Event::LockedOut, &key, place).await;
        }
        return Err(AdminError::RateLimited {
            retry_after_secs: refused.retry_after,
        });
    }

    // Argon2 is deliberately slow; run it on the blocking pool so it cannot stall other
    // requests. The decoy hash too: the first use makes it.
    let candidate = credentials.password.clone();
    let stored = user.as_ref().map(|u| u.password_hash.clone());
    let verdict = crate::passwords::in_turn(move || match &stored {
        Some(hash) => crate::passwords::verify(&candidate, hash),
        None => crate::passwords::verify(&candidate, decoy_hash()),
    })
    .await?;
    let Some(mut user) = user.filter(|_| verdict.matches()) else {
        crate::login_log::note(state, crate::login_log::Event::WrongPassword, &key, place).await;
        return Err(AdminError::Unauthorized);
    };
    if verdict == crate::passwords::Verdict::Outdated {
        upgrade_hash(state, &mut user, &credentials.password).await;
    }
    Ok((user, key))
}

/// Replaces a hash in an older format (such as PBKDF2) with an Argon2 one, now that
/// the password is known. A failure is logged and the login goes ahead with the old hash.
async fn upgrade_hash(state: &AdminState, user: &mut AdminUser, password: &str) {
    let upgraded = match hash_password_async(password).await {
        Ok(hash) => match state.users.set_password_hash(&user.username, &hash).await {
            Ok(true) => Some(hash),
            Ok(false) => None,
            Err(error) => {
                tracing::warn!(username = %user.username, %error, "could not store the upgraded password hash");
                None
            }
        },
        Err(error) => {
            tracing::warn!(username = %user.username, %error, "could not upgrade the password hash");
            None
        }
    };
    if let Some(hash) = upgraded {
        tracing::info!(username = %user.username, "password hash upgraded to Argon2");
        // The login token is signed with what the account now holds.
        user.password_hash = hash;
    }
}

/// Whether the account may use the admin: active and staff.
pub(crate) async fn may_use_admin(state: &AdminState, username: &str) -> Result<bool, AdminError> {
    Ok(state
        .users
        .access(username)
        .await?
        .is_some_and(|access| access.is_staff()))
}

/// The admin's password login: password, then the authenticator code typed with it. Signs a
/// login token for a staff account; others get [`AdminError::Forbidden`].
pub(crate) async fn login(
    state: &AdminState,
    credentials: &Credentials,
    address: Option<IpAddr>,
) -> Result<String, AdminError> {
    let (user, key) = check_password(state, credentials, address, "admin").await?;
    match &user.totp_secret {
        Some(secret) => {
            let code = credentials.totp.as_deref().unwrap_or_default();
            if !second_factor(state, &user.username, secret, code).await? {
                crate::login_log::note(
                    state,
                    crate::login_log::Event::WrongCode,
                    &user.username,
                    "admin",
                )
                .await;
                return Err(AdminError::Unauthorized);
            }
        }
        None if state.auth.totp_required => return Err(AdminError::Unauthorized),
        None => {}
    }
    state.limiter.succeeded(&key, address).await;
    // Only after both factors, so the answer says nothing to someone guessing passwords.
    if !may_use_admin(state, &user.username).await? {
        return Err(AdminError::Forbidden(
            "this account cannot use the admin".into(),
        ));
    }
    state.users.logged_in(&user.username).await?;
    crate::login_log::note(
        state,
        crate::login_log::Event::LoggedIn,
        &user.username,
        "admin",
    )
    .await;
    state.auth.issue(&user.username, &user.password_hash)
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn decode_secret(base32_secret: &str) -> Option<Vec<u8>> {
    let cleaned: String = base32_secret
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .collect();
    base32::decode(
        base32::Alphabet::Rfc4648 { padding: false },
        &cleaned.to_ascii_uppercase(),
    )
    .filter(|bytes| !bytes.is_empty())
}

/// RFC 4226 HOTP value (6 digits) for `counter`.
fn hotp(secret: &[u8], counter: u64) -> Option<u32> {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).ok()?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest.last()? & 0x0f);
    let chunk: [u8; 4] = digest.get(offset..offset + 4)?.try_into().ok()?;
    Some((u32::from_be_bytes(chunk) & 0x7fff_ffff) % 1_000_000)
}

/// Verifies an RFC 6238 code (SHA-1, 6 digits, 30 s step), accepting one step of clock drift
/// either way.
///
/// `now_unix` is a parameter so the check is deterministic under test.
#[must_use]
pub fn verify_totp(base32_secret: &str, code: &str, now_unix: u64) -> bool {
    totp_step(base32_secret, code, now_unix).is_some()
}

/// Whether `password` is the account's current password. Counts as a login attempt, so a
/// stolen session cannot be used to guess the password without limit.
///
/// # Errors
/// [`AdminError::RateLimited`] after too many wrong guesses.
pub(crate) async fn confirm_password(
    state: &AdminState,
    username: &str,
    password: &str,
) -> Result<bool, AdminError> {
    state
        .limiter
        .attempt(username, None)
        .await
        .map_err(|retry_after_secs| AdminError::RateLimited { retry_after_secs })?;
    let Some(user) = state.users.find(username).await? else {
        return Ok(false);
    };
    let (candidate, hash) = (password.to_owned(), user.password_hash);
    let matches =
        crate::passwords::in_turn(move || crate::passwords::verify(&candidate, &hash).matches())
            .await?;
    if matches {
        state.limiter.succeeded(username, None).await;
    }
    Ok(matches)
}

/// Characters of recovery codes: no `0`/`o`, `1`/`l`/`i`, which are easy to misread.
const RECOVERY_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
const RECOVERY_CHARS: usize = 16;
/// How many recovery codes an account gets at a time.
pub(crate) const RECOVERY_CODES: usize = 10;

const API_KEY_PREFIX: &str = "cadmus_";
const API_KEY_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Random characters in a key: 40 of 62 is about 238 bits.
const API_KEY_CHARS: usize = 40;

/// A new API key, and the start of it that is shown to tell keys apart.
pub(crate) fn new_api_key() -> (String, String) {
    let random: String = (0..API_KEY_CHARS)
        .map(|_| char::from(API_KEY_ALPHABET[rand::random_range(0..API_KEY_ALPHABET.len())]))
        .collect();
    let key = format!("{API_KEY_PREFIX}{random}");
    let prefix = key[..API_KEY_PREFIX.len() + 8].to_owned();
    (key, prefix)
}

/// What is stored for an API key, or `None` if it is not shaped like one. The key is long and
/// random, so a plain hash is enough; no slow password hash is needed.
pub(crate) fn api_key_digest(key: &str) -> Option<String> {
    let random = key.strip_prefix(API_KEY_PREFIX)?;
    if random.len() != API_KEY_CHARS || !random.bytes().all(|b| API_KEY_ALPHABET.contains(&b)) {
        return None;
    }
    // "heraapi" is an earlier name of the framework; changing it would invalidate every stored key.
    let digest = sha2::Sha256::digest(format!("heraapi-api-key:{key}").as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// A fresh set of recovery codes, as shown to the person: `xxxx-xxxx-xxxx-xxxx`.
pub(crate) fn new_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODES)
        .map(|_| {
            let chars: Vec<char> = (0..RECOVERY_CHARS)
                .map(|_| {
                    char::from(RECOVERY_ALPHABET[rand::random_range(0..RECOVERY_ALPHABET.len())])
                })
                .collect();
            chars
                .chunks(4)
                .map(|group| group.iter().collect::<String>())
                .collect::<Vec<_>>()
                .join("-")
        })
        .collect()
}

/// What is stored of a recovery code; `None` if `typed` cannot be one. Codes carry about 79
/// random bits, so a plain SHA-256 cannot be reversed by guessing.
pub(crate) fn recovery_digest(typed: &str) -> Option<String> {
    let normalised: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if normalised.len() != RECOVERY_CHARS
        || !normalised.bytes().all(|b| RECOVERY_ALPHABET.contains(&b))
    {
        return None;
    }
    // "heraapi" is an earlier name of the framework; changing it would invalidate every stored
    // recovery code.
    let digest = sha2::Sha256::digest(format!("heraapi-recovery:{normalised}").as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Checks the second factor of a login: a current authenticator code, used once, or one of
/// the account's recovery codes, which is used up.
pub(crate) async fn second_factor(
    state: &AdminState,
    username: &str,
    secret: &str,
    typed: &str,
) -> Result<bool, AdminError> {
    if let Some(step) = totp_step(secret, typed, unix_now()) {
        // Each code works once, so one read over a shoulder or off the wire is useless. This
        // process remembers the codes it took even if the store does not.
        let fresh = state.used_steps.accept(username, secret, step)
            && state.users.accept_totp_step(username, step).await?;
        if !fresh {
            tracing::warn!(%username, "authenticator code reused");
        }
        return Ok(fresh);
    }
    if let Some(digest) = recovery_digest(typed)
        && state.users.use_recovery_code(username, &digest).await?
    {
        tracing::warn!(%username, "logged in with a recovery code");
        return Ok(true);
    }
    Ok(false)
}

/// The current time step, for code that needs to compare against [`totp_step`].
pub(crate) fn totp_step_now(base32_secret: &str, code: &str) -> Option<u64> {
    totp_step(base32_secret, code, unix_now())
}

/// The time step `code` is valid for, if it is valid now.
fn totp_step(base32_secret: &str, code: &str, now_unix: u64) -> Option<u64> {
    let secret = decode_secret(base32_secret)?;
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let step = now_unix / TOTP_STEP_SECS;
    let mut matched = None;
    for counter in [step.saturating_sub(1), step, step.saturating_add(1)] {
        if let Some(expected) = hotp(&secret, counter) {
            // No early exit: every candidate is compared so timing does not depend on which matched.
            if constant_time_eq(format!("{expected:06}").as_bytes(), code.as_bytes()) {
                matched = Some(counter);
            }
        }
    }
    matched
}

/// A new random TOTP secret, base32-encoded as authenticator apps expect.
pub(crate) fn new_totp_secret() -> String {
    base32::encode(
        base32::Alphabet::Rfc4648 { padding: false },
        &rand::random::<[u8; 20]>(),
    )
}

/// Whether `base32_secret` is long enough to be used as a TOTP secret (at least 80 bits).
pub(crate) fn totp_secret_is_strong(base32_secret: &str) -> bool {
    decode_secret(base32_secret).is_some_and(|bytes| bytes.len() >= 10)
}

/// The `otpauth://` address an authenticator app reads from a QR code. `issuer` is the name
/// the app shows next to the account, usually the site's title.
#[must_use]
pub fn totp_uri(issuer: &str, username: &str, base32_secret: &str) -> String {
    let mut uri = url::Url::parse("otpauth://totp/").expect("a constant, valid URL");
    uri.set_path(&format!("{issuer}:{username}"));
    uri.query_pairs_mut()
        .append_pair("secret", base32_secret)
        .append_pair("issuer", issuer);
    uri.into()
}

/// A short digest of `value`, for telling whether a secret (such as a password hash) changed
/// without carrying the secret itself.
pub(crate) fn fingerprint(value: &str) -> String {
    sha2::Sha256::digest(value.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The login token and the API key a request carries, if any. An API key comes as a Bearer
/// token or in `X-API-Key`; a Bearer token that is not an API key is a login token.
pub(crate) fn credentials(headers: &HeaderMap) -> (Option<&str>, Option<&str>) {
    let bearer = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let api_key = bearer
        .filter(|token| token.starts_with(API_KEY_PREFIX))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));
    let token = bearer.filter(|_| api_key.is_none());
    (token, api_key)
}

/// Whether `access` has the permission `name` on `model`; a read-only API key has only
/// `view`.
fn permitted(access: &Access, read_only: bool, model: &str, name: &str) -> bool {
    (!read_only || name == Action::View.as_str()) && access.has_permission(model, name)
}

fn require_permission(
    access: &Access,
    read_only: bool,
    model: &str,
    name: &str,
) -> Result<(), AdminError> {
    if permitted(access, read_only, model, name) {
        return Ok(());
    }
    if read_only && access.has_permission(model, name) {
        return Err(AdminError::Forbidden(
            "this API key is read-only: it can view but do nothing else".into(),
        ));
    }
    Err(AdminError::Forbidden(format!(
        "you do not have the `{name}` permission on `{model}`"
    )))
}

/// An API key the rate limiter has already looked up, kept on the request so that the
/// handler does not look it up again.
#[derive(Clone)]
pub(crate) struct CheckedApiKey {
    pub(crate) digest: String,
    pub(crate) owner: Option<ApiKeyOwner>,
}

/// Logs out the login `claims` belong to: its token is refused from now on, here, though it
/// has not expired.
pub(crate) fn end_login(state: &AdminState, claims: &Claims) {
    // The CSRF token is drawn at random for each login, so it names one.
    state.ended_logins.end(&claims.csrf, claims.exp);
}

/// The verified claims of the admin cookie, without reading the account.
pub(crate) fn cookie_claims(headers: &HeaderMap, state: &AdminState) -> Option<Claims> {
    let jar = CookieJar::from_headers(headers);
    jar.get(COOKIE)
        .and_then(|cookie| state.auth.verify(cookie.value()))
}

/// An authenticated request. Extracting it is what protects a handler.
#[derive(Clone)]
pub(crate) struct Session {
    pub(crate) username: String,
    pub(crate) access: Access,
    csrf: String,
    via_cookie: bool,
    /// When the login happened (seconds since 1970); `0` for API keys.
    issued_at: u64,
    /// Authenticated by a read-only API key: only viewing is allowed.
    read_only: bool,
    /// Authenticated by an API key rather than a login.
    api_key: bool,
    /// What the app's own authentication attached, for [`CurrentUser::data`].
    data: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// The app's permission policy, if it has one.
    pub(crate) policy: Option<crate::policy::Shared>,
    /// For a member of staff signed in as this account: the grant, and their username.
    impersonation: Option<(String, String)>,
}

/// A request as the function given to [`crate::App::authenticate_with`] sees it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthRequest {
    /// The request method.
    pub method: axum::http::Method,
    /// The path, without the query string.
    pub path: String,
    /// The request headers, where the credentials are.
    pub headers: HeaderMap,
    /// The client's address, as the app works it out (see `server.client_ip_header`).
    pub address: Option<IpAddr>,
}

/// Who a request is from, as decided by the function given to
/// [`crate::App::authenticate_with`]: it is then treated like a request with an API key of
/// that account.
#[derive(Clone)]
pub struct Authenticated {
    username: String,
    access: Option<Access>,
    read_only: bool,
    data: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for Authenticated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authenticated")
            .field("username", &self.username)
            .field("access", &self.access)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl Authenticated {
    /// The request is from the account `username`, with the permissions
    /// [`UserStore::access`] gives it (an account it does not know is refused).
    #[must_use]
    pub fn account(username: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            access: None,
            read_only: false,
            data: None,
        }
    }

    /// Permissions for this request instead of the account's, such as those of a key scoped
    /// to some models. `username` need not be an account then.
    #[must_use]
    pub fn access(mut self, access: Access) -> Self {
        self.access = Some(access);
        self
    }

    /// Only viewing is allowed, as with a read-only API key.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Something of yours for the handlers, such as the key's id and scopes; read it with
    /// [`CurrentUser::data`].
    #[must_use]
    pub fn data<T: Send + Sync + 'static>(mut self, data: T) -> Self {
        self.data = Some(Arc::new(data));
        self
    }
}

pub(crate) type AuthenticateFn = Arc<
    dyn Fn(
            AuthRequest,
        )
            -> futures_util::future::BoxFuture<'static, Result<Option<Authenticated>, AdminError>>
        + Send
        + Sync,
>;

/// How long after logging in an account counts as having just proved who it is, for
/// changes that would otherwise ask for the password again.
const FRESH_LOGIN_SECS: u64 = 15 * 60;

impl Session {
    /// Authenticated by an API key rather than a login.
    pub(crate) fn is_api_key(&self) -> bool {
        self.api_key
    }

    /// The member of staff signed in as this account, if one is.
    pub(crate) fn impersonator(&self) -> Option<&str> {
        self.impersonation.as_ref().map(|(_, staff)| staff.as_str())
    }

    /// The impersonation grant this request was made under, if any.
    pub(crate) fn grant(&self) -> Option<&str> {
        self.impersonation.as_ref().map(|(grant, _)| grant.as_str())
    }

    /// Refuses cookie sessions: the JSON API has no CSRF token, so it only accepts credentials
    /// a browser cannot attach on its own.
    pub(crate) fn require_bearer(&self) -> Result<(), AdminError> {
        if self.via_cookie {
            return Err(AdminError::Forbidden(
                "the API requires an Authorization: Bearer token".into(),
            ));
        }
        Ok(())
    }

    /// Who sent the request: a login token, an API key (if `api_keys` are accepted here) or
    /// the session cookie. `None` if none of them is valid.
    async fn authenticate(
        parts: &Parts,
        state: &AdminState,
        api_keys: bool,
    ) -> Result<Option<Self>, AdminError> {
        let (headers, extensions) = (&parts.headers, &parts.extensions);
        if api_keys && let Some(authenticate) = &state.authenticate {
            let request = AuthRequest {
                method: parts.method.clone(),
                path: parts.uri.path().to_owned(),
                headers: headers.clone(),
                address: state.auth.client_ip(parts),
            };
            if let Some(found) = authenticate(request).await? {
                return Self::from_app(state, found).await;
            }
        }
        match credentials(headers) {
            (_, Some(key)) if api_keys => {
                Self::from_api_key(state, key, extensions.get::<CheckedApiKey>()).await
            }
            (_, Some(_)) => Ok(None),
            (Some(token), None) => match state.auth.verify(token) {
                Some(claims) => Self::load(state, claims, false).await,
                None => Ok(None),
            },
            (None, None) => Self::from_cookie(headers, state).await,
        }
    }

    /// Builds the session for verified claims, reading the account's current permissions.
    /// `None` means the account no longer exists, may no longer log in, or has changed its
    /// password since the token was issued.
    async fn load(
        state: &AdminState,
        claims: Claims,
        via_cookie: bool,
    ) -> Result<Option<Self>, AdminError> {
        if state.ended_logins.is_ended(&claims.csrf) {
            return Ok(None);
        }
        let Some((user, access)) = state.users.find_with_access(&claims.sub).await? else {
            return Ok(None);
        };
        // Compare usernames too: a store's `find` may also accept an e-mail address.
        if user.username != claims.sub
            || !constant_time_eq(
                fingerprint(&user.password_hash).as_bytes(),
                claims.pw.as_bytes(),
            )
        {
            return Ok(None);
        }
        let Some(access) = access else {
            return Ok(None);
        };
        // A member of staff signed in as the account: the grant must still stand, and they
        // must still be allowed to.
        let impersonation = match claims.imp {
            Some(grant) => {
                match crate::impersonation::check(state, &grant, &user.username, &access).await? {
                    Some(staff) => Some((grant, staff)),
                    None => return Ok(None),
                }
            }
            None => None,
        };
        Ok(Some(Self {
            username: claims.sub,
            access: state.restrict(access),
            csrf: claims.csrf,
            via_cookie,
            issued_at: claims.iat,
            read_only: false,
            api_key: false,
            data: None,
            policy: state.policy.clone(),
            impersonation,
        }))
    }

    /// The session for whom the app's own authentication found.
    async fn from_app(
        state: &AdminState,
        found: Authenticated,
    ) -> Result<Option<Self>, AdminError> {
        let access = match found.access {
            Some(access) => Some(access),
            None => state.users.access(&found.username).await?,
        };
        Ok(access.map(|access| Self {
            username: found.username,
            access: state.restrict(access),
            csrf: String::new(),
            via_cookie: false,
            issued_at: 0,
            read_only: found.read_only,
            api_key: true,
            data: found.data,
            policy: state.policy.clone(),
            impersonation: None,
        }))
    }

    /// The session for an API key, if it is a valid key of an account that may still log in.
    async fn from_api_key(
        state: &AdminState,
        key: &str,
        checked: Option<&CheckedApiKey>,
    ) -> Result<Option<Self>, AdminError> {
        if !state.auth.api_keys {
            return Ok(None);
        }
        let Some(digest) = api_key_digest(key) else {
            return Ok(None);
        };
        let found = match checked {
            // Already looked up, for its own limits: only the permissions are left to read.
            Some(checked) if checked.digest == digest => match checked.owner.clone() {
                Some(owner) => {
                    let access = state.users.access(&owner.username).await?;
                    Some((owner, access))
                }
                None => None,
            },
            _ => state.users.api_key_with_access(&digest).await?,
        };
        let Some((owner, access)) = found else {
            return Ok(None);
        };
        Ok(access.map(|access| Self {
            username: owner.username,
            access: state.restrict(access),
            csrf: String::new(),
            via_cookie: false,
            issued_at: 0,
            read_only: owner.read_only,
            api_key: true,
            data: None,
            policy: state.policy.clone(),
            impersonation: None,
        }))
    }

    /// The session carried by the admin cookie, if there is a valid one.
    pub(crate) async fn from_cookie(
        headers: &HeaderMap,
        state: &AdminState,
    ) -> Result<Option<Self>, AdminError> {
        match cookie_claims(headers, state) {
            Some(claims) => Self::load(state, claims, true).await,
            None => Ok(None),
        }
    }

    /// Refuses requests made with an API key: changes to the account itself (its password,
    /// two-factor login, keys) need the person, not a program.
    pub(crate) fn require_login(&self) -> Result<(), AdminError> {
        if self.api_key {
            return Err(AdminError::Forbidden(
                "an API key cannot change its account; log in instead".into(),
            ));
        }
        if self.impersonation.is_some() {
            return Err(AdminError::Forbidden(
                "not while signed in as another account".into(),
            ));
        }
        Ok(())
    }

    /// Whether the login is recent enough to stand in for typing the password again.
    pub(crate) fn is_fresh(&self) -> bool {
        self.impersonation.is_none()
            && unix_now().saturating_sub(self.issued_at) <= FRESH_LOGIN_SECS
    }

    /// Whether this account has the permission `name` on `model` (see
    /// [`CurrentUser::has_permission`]).
    pub(crate) fn has_permission(&self, model: &str, name: &str) -> bool {
        permitted(&self.access, self.read_only, model, name)
    }

    /// Refuses the request unless this account has the permission `name` on `model`.
    pub(crate) fn require_permission(&self, model: &str, name: &str) -> Result<(), AdminError> {
        require_permission(&self.access, self.read_only, model, name)
    }

    /// Whether this account may do `action` on `model`: its permissions, then the app's
    /// policy.
    pub(crate) fn can(&self, model: &str, action: Action) -> bool {
        if self.read_only && action != Action::View {
            return false;
        }
        let allowed = self.access.allows(model, action);
        match &self.policy {
            Some(policy) => policy.0.allows(&self.as_user(), model, action, allowed),
            None => allowed,
        }
    }

    /// This account as the policy sees it.
    pub(crate) fn as_user(&self) -> CurrentUser {
        CurrentUser {
            username: self.username.clone(),
            access: self.access.clone(),
            read_only: self.read_only,
            csrf: None,
            data: self.data.clone(),
            policy: None,
            impersonator: self.impersonator().map(str::to_owned),
        }
    }

    /// Whether the policy lets this account change `before` of `model` into `after`.
    pub(crate) async fn can_change(
        &self,
        model: &str,
        before: &crate::resource::Row,
        after: &crate::resource::Row,
    ) -> Result<bool, AdminError> {
        match &self.policy {
            Some(policy) => {
                policy
                    .0
                    .allows_change(&self.as_user(), model, before, after)
                    .await
            }
            None => Ok(true),
        }
    }

    /// Whether the policy lets this account do `action` to `record` of `model`.
    pub(crate) async fn can_record(
        &self,
        model: &str,
        action: Action,
        record: &crate::resource::Row,
    ) -> Result<bool, AdminError> {
        match &self.policy {
            Some(policy) => {
                policy
                    .0
                    .allows_record(&self.as_user(), model, action, record)
                    .await
            }
            None => Ok(true),
        }
    }

    /// The conditions the policy adds to lists of `model`.
    pub(crate) async fn policy_scope(
        &self,
        model: &str,
    ) -> Result<Vec<crate::resource::Filter>, AdminError> {
        match &self.policy {
            Some(policy) => policy.0.scope(&self.as_user(), model).await,
            None => Ok(Vec::new()),
        }
    }

    /// Refuses the request unless this account may do `action` on `model`.
    pub(crate) fn require(&self, model: &str, action: Action) -> Result<(), AdminError> {
        if self.can(model, action) {
            return Ok(());
        }
        if self.read_only && action != Action::View && self.access.allows(model, action) {
            return Err(AdminError::Forbidden(
                "this API key is read-only: it can view but not add, change or delete".into(),
            ));
        }
        Err(AdminError::Forbidden(format!(
            "you do not have permission to {} `{model}`",
            action.as_str()
        )))
    }

    /// Refuses the request unless this account is a superuser.
    pub(crate) fn require_superuser(&self) -> Result<(), AdminError> {
        if self.access.is_superuser() && !self.read_only {
            return Ok(());
        }
        Err(AdminError::Forbidden(
            "only superusers can manage accounts".into(),
        ))
    }

    /// Token to embed in forms.
    pub(crate) fn csrf(&self) -> &str {
        &self.csrf
    }

    /// Rejects a state-changing request that does not carry this session's CSRF token.
    ///
    /// Bearer-token requests are exempt: a browser never attaches that header on its own, so
    /// they cannot be forged cross-site.
    pub(crate) fn check_csrf(&self, submitted: Option<&str>) -> Result<(), AdminError> {
        if !self.via_cookie {
            return Ok(());
        }
        match submitted {
            Some(token) if constant_time_eq(token.as_bytes(), self.csrf.as_bytes()) => Ok(()),
            _ => Err(AdminError::Forbidden(
                "missing or invalid CSRF token".into(),
            )),
        }
    }
}

impl FromRequestParts<Arc<AdminState>> for Session {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AdminState>,
    ) -> Result<Self, Self::Rejection> {
        let api = parts
            .uri
            .path()
            .starts_with(&format!("{}/", state.api_base));
        // API keys only work for the REST API (and your own routes): the admin pages, and
        // with them account management, need a login.
        let session = Self::authenticate(parts, state, api).await;
        let (bearer, api_key) = credentials(&parts.headers);
        let bearer = bearer.or(api_key);
        match session {
            // Accounts that are not staff use the API only, whatever they log in with.
            Ok(Some(session)) if !api && !session.access.is_staff() => {
                let refused = AdminError::Forbidden("this account cannot use the admin".into());
                Err(if bearer.is_some() {
                    ApiError::from(refused).into_response()
                } else {
                    refused.into_response()
                })
            }
            Ok(Some(session)) => Ok(session),
            // API clients get a status code, not a login page.
            Ok(None) if bearer.is_some() || api => {
                Err(ApiError::from(AdminError::Unauthorized).into_response())
            }
            Ok(None) => Err(Redirect::to(&format!("{}/login", state.base)).into_response()),
            Err(error) if bearer.is_some() || api => Err(ApiError::from(error).into_response()),
            Err(error) => Err(error.into_response()),
        }
    }
}

/// Put on the requests of your own routes by [`crate::Admin::identify`], so that
/// [`CurrentUser`] can check who sent them.
#[derive(Clone)]
pub(crate) struct Identify(pub(crate) Arc<AdminState>);

/// The header a cookie-authenticated request that changes something must carry the
/// session's CSRF token in, for [`CurrentUser`].
const CSRF_HEADER: &str = "x-csrf-token";

/// The account that sent a request to one of your own routes.
///
/// Take it as an extractor in a handler given to [`crate::App::routes`]: the handler then
/// answers `401` to anyone who is not logged in. Take `Option<CurrentUser>` for a route that
/// serves everyone but shows more to accounts. Routes that take neither are public.
///
/// A request is logged in by any of: a login token (`Authorization: Bearer`, from
/// `POST /api/auth/token`), an API key (`Authorization: Bearer` or `X-API-Key`), or the
/// admin's session cookie. The cookie is only sent to paths under the admin (`/admin/...`).
/// The account's permissions are read again on every request, like everywhere else.
///
/// Requests that change something (any method but `GET`, `HEAD`, `OPTIONS` and `TRACE`) are
/// refused with `403` when they come with a read-only API key, or with the session cookie but
/// without the session's CSRF token in an `X-CSRF-Token` header (see
/// [`CurrentUser::csrf_token`]).
///
/// Being logged in says nothing about what the account may do: check that with
/// [`CurrentUser::require`] or [`CurrentUser::can`].
///
/// ```
/// use axum::{Json, Router, routing::post};
/// use cadmus::{Action, ApiResult, CurrentUser};
///
/// async fn publish(user: CurrentUser) -> ApiResult<Json<String>> {
///     user.require("post", Action::Change)?;
///     Ok(Json(format!("published by {}", user.username())))
/// }
///
/// let routes: Router = Router::new().route("/posts/publish", post(publish));
/// ```
#[derive(Debug, Clone)]
pub struct CurrentUser {
    username: String,
    access: Access,
    read_only: bool,
    /// The session's CSRF token, for requests that came with the session cookie.
    csrf: Option<String>,
    data: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// The app's permission policy; `None` in the account a policy is handed.
    policy: Option<crate::policy::Shared>,
    /// The member of staff signed in as this account, if one is.
    impersonator: Option<String>,
}

impl CurrentUser {
    /// What the app's own authentication attached with [`Authenticated::data`], if it is a
    /// `T`.
    #[must_use]
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.data
            .as_deref()
            .and_then(|data| data.downcast_ref::<T>())
    }

    /// The account's login name.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The member of staff signed in as this account, if the request comes from one (see
    /// [`crate::App::impersonation`]). The request has the account's permissions, not theirs.
    #[must_use]
    pub fn impersonator(&self) -> Option<&str> {
        self.impersonator.as_deref()
    }

    /// Everything the account may do.
    #[must_use]
    pub fn access(&self) -> &Access {
        &self.access
    }

    /// Whether the account is a superuser (and did not log in with a read-only API key).
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.access.is_superuser() && !self.read_only
    }

    /// Whether the account is staff, so it may also use the admin. Other accounts log in
    /// through the API only.
    #[must_use]
    pub fn is_staff(&self) -> bool {
        self.access.is_staff()
    }

    /// Whether the request came with a read-only API key, which may only view.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether the account may do `action` on `model` (the model's URL name; `files` for file
    /// uploads). A read-only API key may only view.
    #[must_use]
    pub fn can(&self, model: &str, action: Action) -> bool {
        if self.read_only && action != Action::View {
            return false;
        }
        let allowed = self.access.allows(model, action);
        match &self.policy {
            Some(policy) => {
                let plain = Self {
                    policy: None,
                    ..self.clone()
                };
                policy.0.allows(&plain, model, action, allowed)
            }
            None => allowed,
        }
    }

    /// Whether the app's [`crate::Policy`] lets the account do `action` to `record` of
    /// `model` (always `true` without a policy). Check [`CurrentUser::can`] first.
    ///
    /// # Errors
    /// The policy's own errors.
    pub async fn can_record(
        &self,
        model: &str,
        action: Action,
        record: &crate::resource::Row,
    ) -> Result<bool, AdminError> {
        match &self.policy {
            Some(policy) => {
                let plain = Self {
                    policy: None,
                    ..self.clone()
                };
                policy.0.allows_record(&plain, model, action, record).await
            }
            None => Ok(true),
        }
    }

    /// Whether the app's [`crate::Policy`] lets the account change `before`, a record of
    /// `model`, into `after` ([`crate::Policy::allows_change`]; always `true` without a
    /// policy). Check [`CurrentUser::can_record`] with [`Action::Change`] on `before` first.
    ///
    /// # Errors
    /// The policy's own errors.
    pub async fn can_change(
        &self,
        model: &str,
        before: &crate::resource::Row,
        after: &crate::resource::Row,
    ) -> Result<bool, AdminError> {
        match &self.policy {
            Some(policy) => {
                let plain = Self {
                    policy: None,
                    ..self.clone()
                };
                policy.0.allows_change(&plain, model, before, after).await
            }
            None => Ok(true),
        }
    }

    /// Refuses with `403` unless the account may do `action` on `model`.
    ///
    /// # Errors
    /// [`AdminError::Forbidden`] if it may not.
    pub fn require(&self, model: &str, action: Action) -> Result<(), AdminError> {
        if self.can(model, action) {
            return Ok(());
        }
        if self.read_only && action != Action::View && self.access.allows(model, action) {
            return Err(AdminError::Forbidden(
                "this API key is read-only: it can view but not add, change or delete".into(),
            ));
        }
        Err(AdminError::Forbidden(format!(
            "you do not have permission to {} `{model}`",
            action.as_str()
        )))
    }

    /// Whether the account has the permission named `name` on `model`: `view`, `add`,
    /// `change` or `delete`, as [`CurrentUser::can`] decides, or one of the model's own
    /// ([`crate::ModelOptions::permission`]), which superusers have and others only if
    /// granted to them or a group of theirs. A read-only API key has only `view`.
    #[must_use]
    pub fn has_permission(&self, model: &str, name: &str) -> bool {
        permitted(&self.access, self.read_only, model, name)
    }

    /// Refuses with `403` unless the account has the permission named `name` on `model`
    /// (see [`CurrentUser::has_permission`]).
    ///
    /// ```ignore
    /// async fn settle(user: CurrentUser, Path(id): Path<i32>) -> ApiResult<StatusCode> {
    ///     user.require_permission("invoice", "settle")?;
    ///     ...
    /// }
    /// ```
    ///
    /// # Errors
    /// [`AdminError::Forbidden`] if it has not.
    pub fn require_permission(&self, model: &str, name: &str) -> Result<(), AdminError> {
        require_permission(&self.access, self.read_only, model, name)
    }

    /// Refuses with `403` unless the account is a superuser.
    ///
    /// # Errors
    /// [`AdminError::Forbidden`] if it is not.
    pub fn require_superuser(&self) -> Result<(), AdminError> {
        if self.is_superuser() {
            return Ok(());
        }
        Err(AdminError::Forbidden("only superusers may do this".into()))
    }

    /// The token a page of yours must send back in an `X-CSRF-Token` header with requests
    /// that change something, when it is logged in with the session cookie. `None` for
    /// requests that came with a login token or an API key, which need no such token.
    #[must_use]
    pub fn csrf_token(&self) -> Option<&str> {
        self.csrf.as_deref()
    }

    /// Who sent the request, if anyone. Errors are refusals (a missing CSRF token, a
    /// read-only key trying to change something) and failures of the account store.
    async fn identify(parts: &Parts) -> Result<Option<Self>, AdminError> {
        let Some(Identify(state)) = parts.extensions.get::<Identify>().cloned() else {
            return Err(AdminError::Config(
                "CurrentUser only works in routes given to App::routes (or passed through \
                 Admin::identify)"
                    .into(),
            ));
        };
        if let Some(read) = parts.extensions.get::<CallerRead>() {
            read.0.store(true, Ordering::Relaxed);
        }
        let session = match parts.extensions.get::<Resolved>() {
            // The route cache already worked it out.
            Some(Resolved(session)) => session.clone(),
            None => Session::authenticate(parts, &state, true).await?,
        };
        let Some(session) = session else {
            return Ok(None);
        };
        if !parts.method.is_safe() {
            if session.read_only {
                return Err(AdminError::Forbidden(
                    "a read-only API key may only view".into(),
                ));
            }
            let submitted = parts.headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok());
            session.check_csrf(submitted)?;
        }
        Ok(Some(Self {
            impersonator: session.impersonator().map(str::to_owned),
            csrf: session.via_cookie.then_some(session.csrf),
            username: session.username,
            access: session.access,
            read_only: session.read_only,
            data: session.data,
            policy: session.policy,
        }))
    }
}

/// Who sent a request, worked out by the route cache before the route runs and handed on to
/// [`CurrentUser`], so that it is not looked up twice.
#[derive(Clone)]
pub(crate) struct Resolved(Option<Session>);

/// Set when the handler reads who sent the request (takes [`CurrentUser`]): an answer of a
/// route cached for everyone is then not kept.
#[derive(Clone, Default)]
pub(crate) struct CallerRead(pub(crate) Arc<std::sync::atomic::AtomicBool>);

/// Who sent a request, for the route cache's key: `None` for nobody, which is also what
/// credentials that do not check out are to [`CurrentUser`]; for an account, text that changes
/// with its permissions. The session is left in the request for [`CurrentUser`].
///
/// # Errors
/// The route is not one of the app's own (no [`Identify`]), or the account store failed.
pub(crate) async fn caller_for_cache(parts: &mut Parts) -> Result<Option<String>, AdminError> {
    let Some(Identify(state)) = parts.extensions.get::<Identify>().cloned() else {
        return Err(AdminError::Config("not a route of the app's own".into()));
    };
    let session = Session::authenticate(parts, &state, true).await?;
    let caller = session.as_ref().map(|session| {
        format!(
            "{}\0{}\0{}\0{}",
            session.username,
            u8::from(session.read_only),
            session.access.fingerprint(),
            session.impersonator().unwrap_or_default()
        )
    });
    parts.extensions.insert(Resolved(session));
    Ok(caller)
}

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self::identify(parts)
            .await?
            .ok_or(AdminError::Unauthorized)?)
    }
}

impl<S: Send + Sync> OptionalFromRequestParts<S> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        Ok(Self::identify(parts).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_ip(config: &AuthConfig, lines: &[&str]) -> Option<IpAddr> {
        let mut request = axum::http::Request::builder();
        for line in lines {
            request = request.header("x-forwarded-for", *line);
        }
        let (parts, ()) = request.body(()).unwrap().into_parts();
        config.client_ip(&parts)
    }

    #[test]
    fn typed_names_are_cut_and_logged_on_one_line() {
        assert_eq!(cut("héllo", 2), "h", "never inside a character");
        assert_eq!(cut("abc", 10), "abc");
        let forged = "ann\n2026-12-05T00:00:00Z  INFO admin logged in";
        let logged = Typed(forged).to_string();
        assert!(!logged.contains('\n'), "{logged}");
        assert!(logged.starts_with("ann\\n2026"), "{logged}");
        assert_eq!(
            Typed(&"x".repeat(1000)).to_string().len(),
            LONGEST_LOGIN_NAME
        );
    }

    #[test]
    fn only_tokens_signed_for_impersonation_carry_a_grant() {
        let config = AuthConfig::new("0123456789abcdef0123456789abcdef").unwrap();
        let exp = unix_now() + 60;
        let signed = config
            .issue_impersonation("ann", "hash", "grant-1", exp)
            .unwrap();
        assert_eq!(
            config.verify(&signed).unwrap().imp.as_deref(),
            Some("grant-1")
        );
        // The same claims under the ordinary key: refused, so a grant cannot be skipped
        // by signing it as a plain login, nor one forged into a plain login.
        let mut claims = config.verify(&signed).unwrap();
        claims.imp = Some("grant-2".into());
        let forged = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&config.jwt_secret).unwrap(),
        )
        .unwrap();
        assert!(config.verify(&forged).is_none());
        // And a plain login token is no impersonation token.
        let plain = config.issue("ann", "hash").unwrap();
        assert!(config.verify(&plain).unwrap().imp.is_none());
        assert!(
            config
                .open::<Claims>(IMPERSONATION_PURPOSE, &plain)
                .is_none()
        );
    }

    #[test]
    fn the_client_address_is_the_entry_the_furthest_proxy_added() {
        let one = AuthConfig::new("0123456789abcdef0123456789abcdef")
            .unwrap()
            .client_ip_header("X-Forwarded-For")
            .unwrap();
        let ip = |text: &str| Some(text.parse::<IpAddr>().unwrap());
        // What the client wrote itself comes first; the proxy adds the real address last.
        assert_eq!(client_ip(&one, &["6.6.6.6, 192.0.2.1"]), ip("192.0.2.1"));

        // Behind a CDN and a load balancer, the load balancer adds the CDN's address.
        let two = one.clone().client_ip_proxies(2);
        assert_eq!(
            client_ip(&two, &["6.6.6.6, 192.0.2.1, 198.51.100.7"]),
            ip("192.0.2.1")
        );
        // Reaching the load balancer directly leaves one entry, the client's.
        assert_eq!(client_ip(&two, &["192.0.2.1"]), ip("192.0.2.1"));
        // Several header lines are one list.
        assert_eq!(
            client_ip(&two, &["6.6.6.6", "192.0.2.1, 198.51.100.7"]),
            ip("192.0.2.1")
        );

        // Some proxies add the port.
        assert_eq!(client_ip(&one, &["192.0.2.1:4711"]), ip("192.0.2.1"));
        assert_eq!(client_ip(&one, &["[2001:db8::1]:4711"]), ip("2001:db8::1"));
        assert_eq!(client_ip(&one, &["[2001:db8::1]"]), ip("2001:db8::1"));
        assert_eq!(client_ip(&one, &["2001:db8::1"]), ip("2001:db8::1"));

        // Nothing usable: the connection's address, here none.
        assert_eq!(client_ip(&one, &["unknown"]), None);
        assert_eq!(client_ip(&one, &[" , "]), None);
        assert_eq!(client_ip(&one, &[]), None);
        assert_eq!(one.clone().client_ip_proxies(0).client_ip_proxies, 1);
    }

    // RFC 6238 appendix B test secret ("12345678901234567890") in base32.
    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn totp_matches_rfc_6238_vectors() {
        // The RFC lists 8-digit codes; ours are the last 6 digits of each.
        assert!(verify_totp(RFC_SECRET, "287082", 59));
        assert!(verify_totp(RFC_SECRET, "081804", 1_111_111_109));
        assert!(verify_totp(RFC_SECRET, "005924", 1_234_567_890));
    }

    #[test]
    fn totp_rejects_wrong_stale_and_malformed_codes() {
        assert!(!verify_totp(RFC_SECRET, "287083", 59));
        // Correct for t=59, but more than one step in the past.
        assert!(!verify_totp(RFC_SECRET, "287082", 59 + 90));
        assert!(!verify_totp(RFC_SECRET, "28708", 59));
        assert!(!verify_totp(RFC_SECRET, "28708a", 59));
        assert!(!verify_totp("not base32 !!", "287082", 59));
    }

    #[test]
    fn token_round_trips_and_rejects_other_secrets() {
        let config = AuthConfig::new("0123456789abcdef0123456789abcdef").unwrap();
        let token = config.issue("root", "some-hash").unwrap();
        assert_eq!(config.verify(&token).unwrap().sub, "root");

        let other = AuthConfig::new("ffffffffffffffffffffffffffffffff").unwrap();
        assert!(other.verify(&token).is_none());
        assert!(config.verify("not.a.token").is_none());
    }

    #[test]
    fn a_previous_secret_still_opens_what_it_signed_but_signs_nothing() {
        const OLD: &str = "0123456789abcdef0123456789abcdef";
        const NEW: &str = "fedcba9876543210fedcba9876543210";
        let old = AuthConfig::new(OLD).unwrap();
        let token = old.issue("root", "some-hash").unwrap();
        let link = old
            .seal("link", &serde_json::json!({"exp": unix_now() + 60, "n": 1}))
            .unwrap();

        let rotated = AuthConfig::new(NEW)
            .unwrap()
            .previous_secrets([OLD])
            .unwrap();
        assert_eq!(rotated.verify(&token).unwrap().sub, "root");
        let opened: serde_json::Value = rotated.open("link", &link).unwrap();
        assert_eq!(opened["n"], 1);
        // Still only for its own purpose.
        assert!(rotated.open::<serde_json::Value>("reset", &link).is_none());

        // New tokens are signed with the current secret only.
        let fresh = rotated.issue("root", "some-hash").unwrap();
        assert!(old.verify(&fresh).is_none());
        assert!(AuthConfig::new(NEW).unwrap().verify(&fresh).is_some());

        // Once the previous secret is removed, what it signed stops working.
        assert!(AuthConfig::new(NEW).unwrap().verify(&token).is_none());
        assert!(
            AuthConfig::new(NEW)
                .unwrap()
                .previous_secrets(["short"])
                .is_err()
        );
    }

    #[test]
    fn previous_secrets_and_the_login_cap_come_from_the_environment() {
        let config = AuthConfig::from_lookup(|key| match key {
            "ADMIN_JWT_SECRET" => Some("fedcba9876543210fedcba9876543210".into()),
            "ADMIN_JWT_PREVIOUS_SECRETS" => {
                Some("0123456789abcdef0123456789abcdef, 1111111111111111111111111111111111".into())
            }
            "ADMIN_LOGIN_MAX_LIFETIME_SECS" => Some("7776000".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.previous_secrets.len(), 2);
        assert_eq!(config.login_max_secs, 7_776_000);
        let old = AuthConfig::new("1111111111111111111111111111111111").unwrap();
        assert!(config.verify(&old.issue("root", "h").unwrap()).is_some());
    }

    #[test]
    fn recovery_codes_are_random_readable_and_normalised() {
        let codes = new_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODES);
        let mut unique = codes.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), codes.len());
        for code in &codes {
            assert_eq!(code.len(), 19);
            assert_eq!(code.matches('-').count(), 3);
            assert!(!code.contains(['0', 'o', '1', 'l', 'i']));
            let digest = recovery_digest(code).unwrap();
            // Typed in capitals, with spaces, or without dashes: the same code.
            assert_eq!(recovery_digest(&code.to_uppercase()), Some(digest.clone()));
            assert_eq!(
                recovery_digest(&code.replace('-', " ")),
                Some(digest.clone())
            );
            assert_eq!(recovery_digest(&code.replace('-', "")), Some(digest));
        }
        assert_eq!(recovery_digest("123456"), None);
        assert_eq!(recovery_digest("aaaa-aaaa-aaaa-aaa0"), None);
        assert_eq!(recovery_digest("aaaa-aaaa-aaaa-aaaa-a"), None);
    }

    #[test]
    fn short_secret_is_refused() {
        assert!(AuthConfig::new("too short").is_err());
    }

    #[test]
    fn password_hash_verifies_only_the_right_password() {
        let hash = hash_password("correct horse").unwrap();
        assert!(password_matches("correct horse", &hash));
        assert!(!password_matches("wrong", &hash));
        assert!(!password_matches("correct horse", "not a hash"));
    }
}
