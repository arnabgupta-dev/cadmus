//! Request rate limits: how many requests one caller may make in a period.
//!
//! A caller is an account (logged in with a token or the admin cookie), an API key, or, for
//! everyone else, the client's address. Each has its own allowance, which refills smoothly
//! (the "generic cell rate algorithm": one timestamp per caller). Limits are configured with
//! [`crate::settings::RateLimitSettings`]; the counters live in a [`RateLimitStore`], by
//! default [`MemoryStore`], in this process's memory.

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;

use crate::AdminState;
use crate::auth::{CheckedApiKey, credentials};
use crate::error::{AdminError, ApiError, ErrorFormat};

/// How many requests are allowed in how long, e.g. `Rate::per_minute(120)`.
///
/// Requests may come all at once, up to the count; the allowance then refills evenly over
/// the period. It parses from text such as `120/min`, `10/s`, `5000/hour` or `20000/day`, so
/// it can come from the environment with `env_or("RATE_LIMIT_ANONYMOUS", ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    count: u32,
    period: Duration,
}

impl Rate {
    /// `count` requests per `period`. A count of zero, or a zero period, allows nothing.
    #[must_use]
    pub const fn new(count: u32, period: Duration) -> Self {
        Self { count, period }
    }

    /// `count` requests per second.
    #[must_use]
    pub const fn per_second(count: u32) -> Self {
        Self::new(count, Duration::from_secs(1))
    }

    /// `count` requests per minute.
    #[must_use]
    pub const fn per_minute(count: u32) -> Self {
        Self::new(count, Duration::from_secs(60))
    }

    /// `count` requests per hour.
    #[must_use]
    pub const fn per_hour(count: u32) -> Self {
        Self::new(count, Duration::from_secs(3600))
    }

    /// `count` requests per day.
    #[must_use]
    pub const fn per_day(count: u32) -> Self {
        Self::new(count, Duration::from_secs(86_400))
    }

    /// How many requests the period allows.
    #[must_use]
    pub const fn count(&self) -> u32 {
        self.count
    }

    /// The period.
    #[must_use]
    pub const fn period(&self) -> Duration {
        self.period
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.period.as_secs();
        match secs {
            1 => write!(f, "{}/s", self.count),
            60 => write!(f, "{}/min", self.count),
            3600 => write!(f, "{}/hour", self.count),
            86_400 => write!(f, "{}/day", self.count),
            _ => write!(f, "{}/{}s", self.count, secs),
        }
    }
}

/// Why a text is not a [`Rate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseRateError(String);

impl fmt::Display for ParseRateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not a rate; write it like `120/min`, `10/s`, `5000/hour` or `20000/day`",
            self.0
        )
    }
}

impl std::error::Error for ParseRateError {}

impl FromStr for Rate {
    type Err = ParseRateError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = || ParseRateError(text.to_owned());
        let (count, unit) = text.trim().split_once('/').ok_or_else(error)?;
        let count: u32 = count.trim().parse().map_err(|_| error())?;
        let unit = unit.trim().to_ascii_lowercase();
        // `10/5min` style: a number before the unit multiplies it.
        let digits = unit.chars().take_while(char::is_ascii_digit).count();
        let (times, unit) = unit.split_at(digits);
        let times: u64 = if times.is_empty() {
            1
        } else {
            times.parse().map_err(|_| error())?
        };
        let secs = match unit {
            "s" | "sec" | "second" | "seconds" => 1,
            "m" | "min" | "minute" | "minutes" => 60,
            "h" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86_400,
            _ => return Err(error()),
        };
        if times == 0 {
            return Err(error());
        }
        Ok(Self::new(count, Duration::from_secs(secs * times)))
    }
}

/// A limit for some paths, overriding the defaults; see
/// [`crate::settings::RateLimitSettings::rules`].
#[derive(Debug, Clone)]
pub struct RateRule {
    prefix: String,
    methods: Vec<Method>,
    rate: Rate,
}

impl RateRule {
    /// `rate` for every caller of the paths starting with `path` (`/api/orders` covers
    /// `/api/orders` and `/api/orders/12`, but not `/api/orders-archive`).
    #[must_use]
    pub fn new(path: impl Into<String>, rate: Rate) -> Self {
        Self {
            prefix: path.into().trim_end_matches('/').to_owned(),
            methods: Vec::new(),
            rate,
        }
    }

    /// Only for these methods, e.g. `["POST", "PATCH"]` (default: all).
    ///
    /// # Panics
    /// If a name is not a valid HTTP method.
    #[must_use]
    pub fn methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.methods = methods
            .into_iter()
            .map(|m| {
                Method::from_bytes(m.as_ref().to_ascii_uppercase().as_bytes())
                    .unwrap_or_else(|_| panic!("`{}` is not an HTTP method", m.as_ref()))
            })
            .collect();
        self
    }

    fn matches(&self, method: &Method, path: &str) -> bool {
        under(path, &self.prefix) && (self.methods.is_empty() || self.methods.contains(method))
    }
}

/// What a [`RateLimitStore`] decided about one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    /// Whether the request may go ahead.
    pub allowed: bool,
    /// The limit: the rate's count.
    pub limit: u32,
    /// Requests left right now.
    pub remaining: u32,
    /// Seconds until the full allowance is back.
    pub reset_secs: u64,
    /// For a refused request, seconds until one more is allowed.
    pub retry_after_secs: u64,
}

/// Where the counters live. [`MemoryStore`] keeps them in this process; with several
/// instances behind a load balancer, implement this over a shared store such as Redis so
/// that they count together, and pass it to [`crate::App::rate_limit_store`].
#[async_trait]
pub trait RateLimitStore: Send + Sync {
    /// Counts one request of the caller `key` against `rate`, and says whether it is allowed.
    ///
    /// # Errors
    /// A failure of the store. The request is then let through (and the error logged), so
    /// that an unreachable store does not take the site down.
    async fn hit(&self, key: &str, rate: Rate) -> Result<Decision, AdminError>;

    /// Takes one of `limit` places for requests in flight under `key`, naming it `id`, and
    /// says whether one was free. The place is held for `lease` unless renewed, so places
    /// held by a server that stopped come free by themselves. Cadmus renews it with
    /// [`RateLimitStore::renew`] while the answer is being sent, and gives it back with
    /// [`RateLimitStore::leave`] when it has been, or the client went away. Only asked for
    /// callers given a limit with [`RateKey::concurrent`].
    ///
    /// The default fails, so a store that does not count requests in flight is treated as
    /// one that is down: see [`crate::App::rate_limit_store_down`].
    ///
    /// # Errors
    /// A failure of the store.
    async fn enter(
        &self,
        key: &str,
        id: &str,
        limit: u32,
        lease: Duration,
    ) -> Result<bool, AdminError> {
        let _ = (key, id, limit, lease);
        Err(AdminError::Config(
            "this rate limit store does not count requests in flight".into(),
        ))
    }

    /// Keeps the place `id` under `key` for another `lease` (default: does nothing).
    ///
    /// # Errors
    /// A failure of the store; it is logged.
    async fn renew(&self, key: &str, id: &str, lease: Duration) -> Result<(), AdminError> {
        let _ = (key, id, lease);
        Ok(())
    }

    /// Gives the place `id` under `key` back (default: does nothing).
    ///
    /// # Errors
    /// A failure of the store; it is logged, and the place comes free when its lease ends.
    async fn leave(&self, key: &str, id: &str) -> Result<(), AdminError> {
        let _ = (key, id);
        Ok(())
    }
}

/// Beyond this many callers, those whose allowance is full again are forgotten; if that is
/// not enough, so is the half of the rest closest to a full allowance. It bounds memory when
/// someone sprays addresses, without letting the spray clear the callers that are being held
/// back: those are furthest from a full allowance, so they are the last to go.
const MAX_TRACKED: usize = 100_000;

/// Counters in this process's memory: the default [`RateLimitStore`]. A restart clears them,
/// and each instance counts on its own.
#[derive(Default)]
pub struct MemoryStore {
    /// For each caller, when its allowance will be full again (the "theoretical arrival
    /// time" of the cell rate algorithm).
    full_at: Mutex<HashMap<String, Instant>>,
    /// For each key, the places taken by requests in flight.
    in_flight: Mutex<HashMap<String, std::collections::HashSet<String>>>,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn hit_at(&self, key: &str, rate: Rate, now: Instant) -> Decision {
        if rate.count == 0 || rate.period.is_zero() {
            return Decision {
                allowed: false,
                limit: 0,
                remaining: 0,
                reset_secs: 0,
                retry_after_secs: rate.period.as_secs().max(1),
            };
        }
        // Each request uses up `interval`; up to `period` may be used up at once.
        let interval = rate.period / rate.count;
        let mut full_at = self
            .full_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if full_at.len() >= MAX_TRACKED && !full_at.contains_key(key) {
            full_at.retain(|_, at| *at > now);
            if full_at.len() >= MAX_TRACKED {
                forget_nearest_full(&mut full_at);
            }
        }
        let current = full_at
            .get(key)
            .copied()
            .filter(|at| *at > now)
            .unwrap_or(now);
        let next = current + interval;
        let used = next - now;
        if used > rate.period {
            let wait = used - rate.period;
            return Decision {
                allowed: false,
                limit: rate.count,
                remaining: 0,
                reset_secs: ceil_secs(current - now),
                retry_after_secs: ceil_secs(wait).max(1),
            };
        }
        full_at.insert(key.to_owned(), next);
        let left = rate.period - used;
        Decision {
            allowed: true,
            limit: rate.count,
            remaining: u32::try_from(left.as_nanos() / interval.as_nanos().max(1))
                .unwrap_or(u32::MAX),
            reset_secs: ceil_secs(used),
            retry_after_secs: 0,
        }
    }
}

#[async_trait]
impl RateLimitStore for MemoryStore {
    async fn hit(&self, key: &str, rate: Rate) -> Result<Decision, AdminError> {
        Ok(self.hit_at(key, rate, Instant::now()))
    }

    async fn enter(
        &self,
        key: &str,
        id: &str,
        limit: u32,
        _lease: Duration,
    ) -> Result<bool, AdminError> {
        Ok(self.enter_now(key, id, limit))
    }

    async fn leave(&self, key: &str, id: &str) -> Result<(), AdminError> {
        self.leave_now(key, id);
        Ok(())
    }
}

impl MemoryStore {
    // In this process, a place cannot outlive its request (its guard is dropped with it),
    // so there are no leases to keep.
    fn enter_now(&self, key: &str, id: &str, limit: u32) -> bool {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let places = in_flight.entry(key.to_owned()).or_default();
        if places.len() >= limit as usize {
            if places.is_empty() {
                in_flight.remove(key);
            }
            return false;
        }
        places.insert(id.to_owned());
        true
    }

    fn leave_now(&self, key: &str, id: &str) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(places) = in_flight.get_mut(key) {
            places.remove(id);
            if places.is_empty() {
                in_flight.remove(key);
            }
        }
    }
}

/// Forgets half the callers: those whose allowance will be full again soonest, who lose the
/// least by being forgotten.
fn forget_nearest_full(full_at: &mut HashMap<String, Instant>) {
    let mut callers: Vec<(&String, Instant)> = full_at.iter().map(|(k, at)| (k, *at)).collect();
    let half = callers.len() / 2;
    // Only which half each falls in matters, not the order: O(n) rather than a sort. By key
    // rather than by time, so that callers with the same time cannot all stay.
    callers.select_nth_unstable_by_key(half, |&(_, at)| at);
    let forget: Vec<String> = callers[..half].iter().map(|(k, _)| (*k).clone()).collect();
    for key in forget {
        full_at.remove(&key);
    }
}

fn ceil_secs(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// A request as [`crate::App::rate_limit_by`] sees it, to decide whom it counts against.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RateRequest {
    /// The request method.
    pub method: Method,
    /// The path, without the query string.
    pub path: String,
    /// The request headers, such as `Authorization` or `X-API-Key`.
    pub headers: HeaderMap,
    /// The client's address, as the app works it out (see `server.client_ip_header`).
    pub address: Option<IpAddr>,
}

/// Whom a request counts against, and with what allowance, as returned by the function
/// given to [`crate::App::rate_limit_by`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateKey {
    pub(crate) key: String,
    pub(crate) rate: Option<Rate>,
    pub(crate) concurrent: Option<u32>,
    pub(crate) also: Vec<(String, Rate)>,
}

impl RateKey {
    /// Requests with the same `key` share one allowance, such as `owner:42` for every API
    /// key of one customer. By default it is the allowance of logged-in callers.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            rate: None,
            concurrent: None,
            also: Vec::new(),
        }
    }

    /// The allowance for this key, such as the one of the customer's plan. Path rules and
    /// model limits still take precedence, as for every caller.
    #[must_use]
    pub fn rate(mut self, rate: Rate) -> Self {
        self.rate = Some(rate);
        self
    }

    /// At most `limit` requests of this key in flight at once, such as the concurrent calls
    /// a customer's plan allows. One more is refused with `429` until an answer has been
    /// sent in full (a streamed answer holds its place until it ends) or its client went
    /// away. With several copies of the server, give them a shared store, such as
    /// [`crate::RedisRateLimitStore`], so that they count together.
    #[must_use]
    pub fn concurrent(mut self, limit: u32) -> Self {
        self.concurrent = Some(limit);
        self
    }

    /// The request also counts against `rate` under `key`, after this key's own allowance:
    /// for instance each API key's allowance on top of its customer's. It is refused if
    /// either is used up. Add as many as you need; each key counts on its own, in the order
    /// given, and a request refused by one still counts against those before it.
    #[must_use]
    pub fn also(mut self, key: impl Into<String>, rate: Rate) -> Self {
        self.also.push((key.into(), rate));
        self
    }
}

/// What happens to requests while the [`RateLimitStore`] fails, as with a shared store whose
/// server is down. Set with [`crate::App::rate_limit_store_down`], and for login attempts
/// with [`crate::App::login_attempt_store_down`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum StoreDown {
    /// Let every request through, unlimited (the default): the site stays up.
    #[default]
    Allow,
    /// Count in this process's memory until the store answers again, so each instance limits
    /// on its own.
    Memory,
    /// Refuse every request with `429`.
    Refuse,
}

pub(crate) type IdentifyFn =
    Arc<dyn Fn(RateRequest) -> BoxFuture<'static, Option<RateKey>> + Send + Sync>;

/// The limits in force, as the app was configured.
#[derive(Clone)]
pub(crate) struct RateLimits {
    pub(crate) enabled: bool,
    pub(crate) anonymous: Rate,
    pub(crate) logged_in: Rate,
    pub(crate) admin: Option<Rate>,
    pub(crate) rules: Vec<RateRule>,
    pub(crate) store: Arc<dyn RateLimitStore>,
    /// Decides whom a request counts against, before the built-in rules.
    pub(crate) identify: Option<IdentifyFn>,
    /// The names of the limit, remaining and reset headers.
    pub(crate) headers: Arc<[HeaderName; 3]>,
    pub(crate) store_down: StoreDown,
    /// Counts while the store is down, with [`StoreDown::Memory`].
    pub(crate) fallback: Arc<MemoryStore>,
    /// Whether places of requests in flight have leases to renew: not in this process's
    /// memory, where they end with their request.
    pub(crate) leases: bool,
    /// Every request's address's allowance, counted before anything else.
    pub(crate) per_address: Option<Rate>,
}

impl Default for RateLimits {
    fn default() -> Self {
        let settings = crate::settings::RateLimitSettings::default();
        Self {
            enabled: settings.enabled,
            anonymous: settings.anonymous,
            logged_in: settings.logged_in,
            admin: settings.admin,
            rules: settings.rules,
            store: Arc::new(MemoryStore::new()),
            identify: None,
            headers: Arc::new(header_names()),
            store_down: StoreDown::Allow,
            fallback: Arc::new(MemoryStore::new()),
            leases: false,
            per_address: None,
        }
    }
}

/// Who is asking, as far as limits go.
enum Caller {
    /// A login: the account's username.
    Account(String),
    /// A valid API key: its digest.
    Key(String),
    /// Anyone else, by address.
    Address(IpAddr),
    /// Whom the app's own function said, with what it gave: an allowance, a limit of
    /// requests in flight, more keys.
    Custom(RateKey),
}

impl Caller {
    fn key(&self) -> String {
        match self {
            Self::Account(username) => format!("user:{username}"),
            Self::Key(digest) => format!("key:{}", &digest[..digest.len().min(16)]),
            Self::Address(address) => match crate::limit::counted_as(*address) {
                IpAddr::V6(network) => format!("ip:{network}/64"),
                v4 => format!("ip:{v4}"),
            },
            Self::Custom(found) => format!("app:{}", found.key),
        }
    }

    fn logged_in(&self) -> bool {
        !matches!(self, Self::Address(_))
    }
}

/// Finds out who sent the request, checking its credentials only as far as needed: a login
/// token's signature (no database), or an API key (one lookup, which is kept for the
/// handler). A forged or expired credential counts as no credential, so it is limited by
/// address like any visitor.
async fn caller(state: &AdminState, parts: &mut Parts) -> Option<Caller> {
    if let Some(identify) = &state.rate_limits.identify {
        let request = RateRequest {
            method: parts.method.clone(),
            path: parts.uri.path().to_owned(),
            headers: parts.headers.clone(),
            address: state.auth.client_ip(parts),
        };
        if let Some(found) = identify(request).await {
            return Some(Caller::Custom(found));
        }
    }
    let (token, api_key) = credentials(&parts.headers);
    if let Some(key) = api_key {
        if state.auth.api_keys
            && let Some(digest) = crate::auth::api_key_digest(key)
        {
            let owner = match state.users.api_key(&digest).await {
                Ok(owner) => owner,
                Err(error) => {
                    tracing::warn!(%error, "rate limit: cannot look up an API key");
                    None
                }
            };
            let valid = owner.is_some();
            parts.extensions.insert(CheckedApiKey {
                digest: digest.clone(),
                owner,
            });
            if valid {
                return Some(Caller::Key(digest));
            }
        }
    } else if let Some(token) = token {
        if let Some(claims) = state.auth.verify(token) {
            return Some(Caller::Account(claims.sub));
        }
    } else if let Some(claims) = crate::auth::cookie_claims(&parts.headers, state) {
        return Some(Caller::Account(claims.sub));
    }
    state.auth.client_ip(parts).map(Caller::Address)
}

/// Whether `path` is `base` or below it.
fn under(path: &str, base: &str) -> bool {
    path.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Which allowance a request uses: a rule's, a model's, the admin's or the default one, and
/// the name of that allowance (so that each has its own counter).
fn allowance(
    state: &AdminState,
    limits: &RateLimits,
    method: &Method,
    path: &str,
    caller: &Caller,
) -> Option<(Rate, String)> {
    if let Some((index, rule)) = limits
        .rules
        .iter()
        .enumerate()
        .find(|(_, rule)| rule.matches(method, path))
    {
        return Some((rule.rate, format!("rule{index}")));
    }
    if let Some(rest) = path.strip_prefix(&state.api_base)
        && let Some(slug) = rest.strip_prefix('/').and_then(|r| r.split('/').next())
        && let Some(resource) = state.resources.iter().find(|r| r.slug() == slug)
        && let Some(rate) = resource.options().rate_limit
    {
        return Some((rate, format!("model:{slug}")));
    }
    if under(path, &state.base) && !under(path, &state.api_base) {
        return match limits.admin {
            Some(rate) => Some((rate, "admin".to_owned())),
            // Staff who logged in are not limited; anyone else, such as someone trying
            // passwords on the login page, has the allowance of callers not logged in.
            None if caller.logged_in() => None,
            None => Some((limits.anonymous, "admin".to_owned())),
        };
    }
    let rate = match caller {
        Caller::Custom(RateKey {
            rate: Some(rate), ..
        }) => *rate,
        _ if caller.logged_in() => limits.logged_in,
        _ => limits.anonymous,
    };
    Some((rate, "default".to_owned()))
}

static LIMIT: HeaderName = HeaderName::from_static("ratelimit-limit");
static REMAINING: HeaderName = HeaderName::from_static("ratelimit-remaining");
static RESET: HeaderName = HeaderName::from_static("ratelimit-reset");

/// The default names of the headers that describe a caller's allowance.
pub(crate) fn header_names() -> [HeaderName; 3] {
    [LIMIT.clone(), REMAINING.clone(), RESET.clone()]
}

fn describe(response: &mut Response, decision: &Decision, names: &[HeaderName; 3]) {
    let [limit, remaining, reset] = names;
    let headers = response.headers_mut();
    headers.insert(limit.clone(), HeaderValue::from(decision.limit));
    headers.insert(remaining.clone(), HeaderValue::from(decision.remaining));
    headers.insert(reset.clone(), HeaderValue::from(decision.reset_secs));
}

/// Counts the request against `rate` for `caller_key` under `name`: `Ok` with the
/// allowance to describe (`None` if the store failed and requests are let through), or `Err`
/// with the refusal's decision.
async fn check(
    limits: &RateLimits,
    name: &str,
    caller_key: &str,
    rate: Rate,
) -> Result<Option<Decision>, Decision> {
    let key = format!("{name}|{caller_key}");
    let decision = match limits.store.hit(&key, rate).await {
        Ok(decision) => decision,
        Err(error) => match limits.store_down {
            StoreDown::Allow => {
                tracing::warn!(%error, "rate limit store failed; letting the request through");
                return Ok(None);
            }
            StoreDown::Memory => {
                tracing::warn!(%error, "rate limit store failed; counting in memory");
                limits.fallback.hit_at(&key, rate, Instant::now())
            }
            StoreDown::Refuse => {
                tracing::warn!(%error, "rate limit store failed; refusing the request");
                Decision {
                    allowed: false,
                    limit: rate.count(),
                    remaining: 0,
                    reset_secs: 1,
                    retry_after_secs: 1,
                }
            }
        },
    };
    if decision.allowed {
        Ok(Some(decision))
    } else {
        Err(decision)
    }
}

/// `429`, as JSON under the API (in the site's format: this answer does not pass through the
/// error middleware) and as text elsewhere.
fn refusal(
    decision: &Decision,
    api: bool,
    format: Option<&ErrorFormat>,
    names: &[HeaderName; 3],
) -> Response {
    let error = AdminError::RateLimited {
        retry_after_secs: decision.retry_after_secs,
    };
    let mut response = if api {
        ApiError::from(error).into_formatted(format)
    } else {
        error.into_response()
    };
    describe(&mut response, decision, names);
    response
}

/// The app-wide limits: every request but CORS preflights counts against the caller's
/// allowance.
pub(crate) async fn middleware(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    let limits = &state.rate_limits;
    if !limits.enabled || request.method() == Method::OPTIONS {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    let api = under(&path, &state.api_base);
    let admin = under(&path, &state.base) && !api;
    // The address's own allowance first, before any credential is looked at: a flood from
    // one address never reaches an API key lookup.
    let mut decision = None;
    if let Some(rate) = limits.per_address
        && !admin
        && let Some(address) = state.auth.client_ip(&parts)
    {
        match check(limits, "address", &Caller::Address(address).key(), rate).await {
            Ok(counted) => decision = counted,
            Err(refused) => {
                return refusal(&refused, api, state.error_format.as_ref(), &limits.headers);
            }
        }
    }
    let Some(caller) = caller(&state, &mut parts).await else {
        // No credential and no address (a router served without connection info): nothing
        // to count by.
        return next.run(Request::from_parts(parts, body)).await;
    };
    if let Some((rate, name)) = allowance(&state, limits, &parts.method, &path, &caller) {
        match check(limits, &name, &caller.key(), rate).await {
            Ok(counted) => decision = counted.or(decision),
            Err(refused) => {
                return refusal(&refused, api, state.error_format.as_ref(), &limits.headers);
            }
        }
    }
    let mut place = None;
    if let Caller::Custom(found) = &caller {
        for (key, rate) in &found.also {
            if let Err(refused) = check(limits, "also", &format!("app:{key}"), *rate).await {
                return refusal(&refused, api, state.error_format.as_ref(), &limits.headers);
            }
        }
        if let Some(limit) = found.concurrent {
            match enter(limits, &caller.key(), limit).await {
                Ok(held) => place = held,
                Err(()) => return too_many_in_flight(api, state.error_format.as_ref()),
            }
        }
    }
    let mut response = next.run(Request::from_parts(parts, body)).await;
    // A route's own `RateLimit` has already described its allowance, which is the one
    // that matters there.
    if let Some(decision) = decision
        && !response.headers().contains_key(&limits.headers[0])
    {
        describe(&mut response, &decision, &limits.headers);
    }
    match place {
        Some(place) => response.map(|body| {
            axum::body::Body::new(Holding {
                body,
                _place: place,
            })
        }),
        None => response,
    }
}

/// How long a place of a request in flight is held in a shared store without being renewed,
/// and how often it is renewed while the answer is being sent.
const LEASE: Duration = Duration::from_secs(30);
const RENEW_EVERY: Duration = Duration::from_secs(10);

/// Takes a place for a request of `caller_key` among `limit` in flight: `Ok` with the place
/// to hold until the answer has been sent (`None` if the store failed and requests are let
/// through), or `Err` if there is none free.
async fn enter(limits: &RateLimits, caller_key: &str, limit: u32) -> Result<Option<Place>, ()> {
    let key = format!("inflight|{caller_key}");
    let id = format!("{:032x}", rand::random::<u128>());
    match limits.store.enter(&key, &id, limit, LEASE).await {
        Ok(true) => Ok(Some(Place::new(
            Arc::clone(&limits.store),
            key,
            id,
            limits.leases,
        ))),
        Ok(false) => Err(()),
        Err(error) => match limits.store_down {
            StoreDown::Allow => {
                tracing::warn!(%error, "rate limit store failed; letting the request through");
                Ok(None)
            }
            StoreDown::Memory => {
                tracing::warn!(%error, "rate limit store failed; counting in memory");
                if limits.fallback.enter_now(&key, &id, limit) {
                    let fallback: Arc<dyn RateLimitStore> = limits.fallback.clone();
                    Ok(Some(Place::new(fallback, key, id, false)))
                } else {
                    Err(())
                }
            }
            StoreDown::Refuse => {
                tracing::warn!(%error, "rate limit store failed; refusing the request");
                Err(())
            }
        },
    }
}

/// `429` for a caller with as many requests in flight as it may have.
fn too_many_in_flight(api: bool, format: Option<&ErrorFormat>) -> Response {
    let error = AdminError::custom(
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        "too_many_concurrent_requests",
        "too many requests at once; wait for one to finish",
    );
    let mut response = if api {
        ApiError::from(error).into_formatted(format)
    } else {
        error.into_response()
    };
    response
        .headers_mut()
        .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(1));
    response
}

/// A place taken by a request in flight, renewed while held and given back when dropped:
/// when the answer has been sent in full, or its client went away.
struct Place {
    store: Arc<dyn RateLimitStore>,
    key: String,
    id: String,
    renewing: Option<tokio::task::JoinHandle<()>>,
}

impl Place {
    fn new(store: Arc<dyn RateLimitStore>, key: String, id: String, leases: bool) -> Self {
        let renewing = leases.then(|| {
            let (store, key, id) = (Arc::clone(&store), key.clone(), id.clone());
            tokio::spawn(async move {
                let mut every = tokio::time::interval(RENEW_EVERY);
                every.tick().await;
                loop {
                    every.tick().await;
                    if let Err(error) = store.renew(&key, &id, LEASE).await {
                        tracing::warn!(%error, "rate limit store: cannot renew a request in flight");
                    }
                }
            })
        });
        Self {
            store,
            key,
            id,
            renewing,
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(renewing) = self.renewing.take() {
            renewing.abort();
        }
        let store = Arc::clone(&self.store);
        let key = std::mem::take(&mut self.key);
        let id = std::mem::take(&mut self.id);
        let mut leave = Box::pin(async move {
            if let Err(error) = store.leave(&key, &id).await {
                tracing::warn!(%error, "rate limit store: cannot end a request in flight");
            }
        });
        // In memory it is given back at once; a shared store is told in the background.
        if futures_util::FutureExt::now_or_never(&mut leave).is_none()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(leave);
        }
    }
}

/// An answer's body that holds its request's place until it has been sent or dropped.
struct Holding {
    body: axum::body::Body,
    _place: Place,
}

impl http_body::Body for Holding {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// A limit of its own for routes of yours, on top of the app-wide one:
///
/// ```ignore
/// Router::new()
///     .route("/sms/send", post(send_code))
///     .layer(cadmus::RateLimit::new("sms", Rate::per_minute(5)))
/// ```
///
/// Each caller (account, API key or address, as for the app-wide limits) gets `rate` under
/// the name, so two layers with different names count separately. It works in routes given
/// to [`crate::App::routes`] (or passed through [`crate::Admin::identify`]).
#[derive(Clone)]
pub struct RateLimit {
    name: Arc<str>,
    rate: Rate,
}

impl RateLimit {
    /// `rate` per caller, counted under `name`.
    #[must_use]
    pub fn new(name: impl Into<String>, rate: Rate) -> Self {
        Self {
            name: format!("route:{}", name.into()).into(),
            rate,
        }
    }
}

impl<S> tower::Layer<S> for RateLimit {
    type Service = RateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RateLimitService {
            inner,
            limit: self.clone(),
        }
    }
}

/// The service made by [`RateLimit`].
#[derive(Clone)]
pub struct RateLimitService<S> {
    inner: S,
    limit: RateLimit,
}

impl<S> tower::Service<Request> for RateLimitService<S>
where
    S: tower::Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        // The clone that was polled ready is the one that is called.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let limit = self.limit.clone();
        Box::pin(async move {
            let Some(crate::auth::Identify(state)) =
                request.extensions().get::<crate::auth::Identify>().cloned()
            else {
                tracing::warn!("RateLimit only works in routes given to App::routes; not limiting");
                return inner.call(request).await;
            };
            if request.method() == Method::OPTIONS {
                return inner.call(request).await;
            }
            let (mut parts, body) = request.into_parts();
            let Some(caller) = caller(&state, &mut parts).await else {
                return inner.call(Request::from_parts(parts, body)).await;
            };
            let api = under(parts.uri.path(), &state.api_base);
            let limits = &state.rate_limits;
            match check(limits, &limit.name, &caller.key(), limit.rate).await {
                Ok(decision) => {
                    let mut response = inner.call(Request::from_parts(parts, body)).await?;
                    if let Some(decision) = decision {
                        describe(&mut response, &decision, &limits.headers);
                    }
                    Ok(response)
                }
                Err(refused) => Ok(refusal(
                    &refused,
                    api,
                    state.error_format.as_ref(),
                    &limits.headers,
                )),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_parse_from_text() {
        assert_eq!("120/min".parse(), Ok(Rate::per_minute(120)));
        assert_eq!(" 10 / s ".parse(), Ok(Rate::per_second(10)));
        assert_eq!("5000/hour".parse(), Ok(Rate::per_hour(5000)));
        assert_eq!("20000/day".parse(), Ok(Rate::per_day(20000)));
        assert_eq!(
            "10/5min".parse(),
            Ok(Rate::new(10, Duration::from_secs(300)))
        );
        for bad in ["", "120", "abc/min", "10/fortnight", "10/0min", "-1/min"] {
            assert!(bad.parse::<Rate>().is_err(), "{bad}");
        }
        assert_eq!(Rate::per_minute(120).to_string(), "120/min");
        assert_eq!(
            Rate::new(10, Duration::from_secs(300)).to_string(),
            "10/300s"
        );
    }

    #[test]
    fn a_burst_up_to_the_count_then_an_even_refill() {
        let store = MemoryStore::new();
        let rate = Rate::per_minute(3);
        let start = Instant::now();
        for left in [2, 1, 0] {
            let d = store.hit_at("a", rate, start);
            assert!(d.allowed);
            assert_eq!(d.remaining, left);
        }
        let refused = store.hit_at("a", rate, start);
        assert!(!refused.allowed);
        assert_eq!(refused.retry_after_secs, 20);
        assert_eq!(refused.reset_secs, 60);
        // Another caller is not affected.
        assert!(store.hit_at("b", rate, start).allowed);
        // One request comes back every 20 seconds.
        assert!(
            !store
                .hit_at("a", rate, start + Duration::from_secs(19))
                .allowed
        );
        let back = store.hit_at("a", rate, start + Duration::from_secs(20));
        assert!(back.allowed);
        assert_eq!(back.remaining, 0);
        // After the whole period, the whole allowance.
        let full = store.hit_at("a", rate, start + Duration::from_secs(120));
        assert_eq!(full.remaining, 2);
    }

    #[test]
    fn a_spray_of_new_callers_does_not_free_those_held_back() {
        let store = MemoryStore::new();
        let rate = Rate::per_minute(3);
        let now = Instant::now();
        for _ in 0..3 {
            assert!(store.hit_at("held", rate, now).allowed);
        }
        assert!(!store.hit_at("held", rate, now).allowed);
        // Enough one-off callers to fill the store, all still counted (their allowance is not
        // full again yet), and then some.
        for i in 0..MAX_TRACKED + 10 {
            assert!(store.hit_at(&format!("spray{i}"), rate, now).allowed);
        }
        assert!(store.full_at.lock().unwrap().len() <= MAX_TRACKED / 2 + 11);
        assert!(!store.hit_at("held", rate, now).allowed);
    }

    #[test]
    fn a_zero_rate_allows_nothing() {
        let store = MemoryStore::new();
        assert!(
            !store
                .hit_at("a", Rate::per_minute(0), Instant::now())
                .allowed
        );
    }

    #[test]
    fn refused_requests_do_not_use_up_the_allowance() {
        let store = MemoryStore::new();
        let rate = Rate::per_second(1);
        let start = Instant::now();
        assert!(store.hit_at("a", rate, start).allowed);
        for _ in 0..10 {
            assert!(!store.hit_at("a", rate, start).allowed);
        }
        assert!(
            store
                .hit_at("a", rate, start + Duration::from_secs(1))
                .allowed
        );
    }

    #[test]
    fn rules_match_paths_and_methods() {
        let rule = RateRule::new("/api/orders/", Rate::per_minute(1)).methods(["post"]);
        assert!(rule.matches(&Method::POST, "/api/orders"));
        assert!(rule.matches(&Method::POST, "/api/orders/12"));
        assert!(!rule.matches(&Method::GET, "/api/orders"));
        assert!(!rule.matches(&Method::POST, "/api/orders-archive"));
    }
}
