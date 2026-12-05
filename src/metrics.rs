//! Metrics in the Prometheus text format: the framework's own (requests, jobs, database
//! connections) and the project's.
//!
//! ```
//! use cadmus::metrics;
//!
//! metrics::counter("shop_orders_total", "Orders placed")
//!     .with(&[("plan", "pro")])
//!     .inc();
//! metrics::gauge("shop_carts_open", "Carts not yet checked out").set(12.0);
//! metrics::histogram("shop_payment_seconds", "Time the payment provider took").observe(0.42);
//! ```
//!
//! They are kept in this process, and served at the path given to
//! [`crate::App::metrics`] (`server.metrics_path` in the settings) for Prometheus or another
//! scraper to read.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Upper bounds of a histogram's buckets, in seconds unless the metric says otherwise.
pub const DEFAULT_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

type Labels = Vec<(String, String)>;

struct Family {
    help: String,
    kind: Kind,
    buckets: Vec<f64>,
    series: RwLock<BTreeMap<Labels, Arc<Series>>>,
}

/// A float kept in an atomic, as its bits.
#[derive(Default)]
struct AtomicF64(AtomicU64);

impl AtomicF64 {
    fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    fn set(&self, value: f64) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }

    fn add(&self, delta: f64) {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(current) + delta).to_bits();
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

#[derive(Default)]
struct Series {
    /// The value of a counter or gauge; the sum of a histogram's observations.
    value: AtomicF64,
    /// A histogram's count per bucket (not cumulative), and above the last one.
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
}

#[derive(Default)]
struct Registry {
    families: RwLock<BTreeMap<String, Arc<Family>>>,
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == ':')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

fn family(name: &str, help: &str, kind: Kind, buckets: &[f64]) -> Arc<Family> {
    assert!(
        valid_name(name),
        "`{name}` is not a metric name: letters, digits, `_` and `:`, not starting with a digit"
    );
    if let Some(found) = read(&registry().families).get(name) {
        assert!(
            found.kind == kind,
            "metric `{name}` is a {}, not a {}",
            found.kind.name(),
            kind.name()
        );
        return Arc::clone(found);
    }
    let mut families = write(&registry().families);
    let found = families.entry(name.to_owned()).or_insert_with(|| {
        let mut buckets = buckets.to_vec();
        buckets.retain(|b| b.is_finite());
        buckets.sort_by(f64::total_cmp);
        buckets.dedup();
        Arc::new(Family {
            help: help.to_owned(),
            kind,
            buckets,
            series: RwLock::default(),
        })
    });
    assert!(
        found.kind == kind,
        "metric `{name}` is a {}, not a {}",
        found.kind.name(),
        kind.name()
    );
    Arc::clone(found)
}

impl Family {
    fn series(&self, labels: &[(&str, &str)]) -> Arc<Series> {
        let key: Labels = labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        if let Some(found) = read(&self.series).get(&key) {
            return Arc::clone(found);
        }
        for (label, _) in labels {
            assert!(
                valid_name(label) && !label.contains(':') && *label != "le",
                "`{label}` is not a label name"
            );
        }
        let buckets = self.buckets.len() + 1;
        Arc::clone(write(&self.series).entry(key).or_insert_with(|| {
            Arc::new(Series {
                buckets: (0..buckets).map(|_| AtomicU64::new(0)).collect(),
                ..Series::default()
            })
        }))
    }
}

/// A count that only goes up, such as orders placed. See [`counter`].
#[derive(Clone)]
pub struct Counter {
    family: Arc<Family>,
    series: Arc<Series>,
}

/// A value that goes up and down, such as carts open. See [`gauge`].
#[derive(Clone)]
pub struct Gauge {
    family: Arc<Family>,
    series: Arc<Series>,
}

/// A spread of values, such as how long something took, counted in buckets. See
/// [`histogram`].
#[derive(Clone)]
pub struct Histogram {
    family: Arc<Family>,
    series: Arc<Series>,
}

impl std::fmt::Debug for Counter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Counter")
            .field("value", &self.get())
            .finish()
    }
}

impl std::fmt::Debug for Gauge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gauge").field("value", &self.get()).finish()
    }
}

impl std::fmt::Debug for Histogram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Histogram")
            .field("count", &self.series.count.load(Ordering::Relaxed))
            .finish()
    }
}

/// The counter `name`, described by `help`, made the first time it is asked for. Add
/// labels with [`Counter::with`]; by convention its name ends in `_total`.
///
/// # Panics
/// If `name` is not a metric name, or is already a metric of another kind.
#[must_use]
pub fn counter(name: &str, help: &str) -> Counter {
    let family = family(name, help, Kind::Counter, &[]);
    let series = family.series(&[]);
    Counter { family, series }
}

/// The gauge `name`, described by `help`. Add labels with [`Gauge::with`].
///
/// # Panics
/// If `name` is not a metric name, or is already a metric of another kind.
#[must_use]
pub fn gauge(name: &str, help: &str) -> Gauge {
    let family = family(name, help, Kind::Gauge, &[]);
    let series = family.series(&[]);
    Gauge { family, series }
}

/// The histogram `name`, described by `help`, with the [`DEFAULT_BUCKETS`] (for seconds).
/// Add labels with [`Histogram::with`]; by convention its name ends in its unit, such as
/// `_seconds` or `_bytes`.
///
/// # Panics
/// If `name` is not a metric name, or is already a metric of another kind.
#[must_use]
pub fn histogram(name: &str, help: &str) -> Histogram {
    histogram_with_buckets(name, help, &DEFAULT_BUCKETS)
}

/// [`histogram`] with buckets of your own: their upper bounds. The first call for a name
/// decides them.
///
/// # Panics
/// If `name` is not a metric name, or is already a metric of another kind.
#[must_use]
pub fn histogram_with_buckets(name: &str, help: &str, buckets: &[f64]) -> Histogram {
    let family = family(name, help, Kind::Histogram, buckets);
    let series = family.series(&[]);
    Histogram { family, series }
}

impl Counter {
    /// The same counter for these label values, such as `&[("plan", "pro")]`. Keep the
    /// values to a few: each combination is a series of its own, kept until the process ends.
    ///
    /// # Panics
    /// If a label name is not one.
    #[must_use]
    pub fn with(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            family: Arc::clone(&self.family),
            series: self.family.series(labels),
        }
    }

    /// Adds one.
    pub fn inc(&self) {
        self.series.value.add(1.0);
    }

    /// Adds `amount`; a negative or NaN amount is ignored, as counters only go up.
    pub fn add(&self, amount: f64) {
        if amount > 0.0 {
            self.series.value.add(amount);
        }
    }

    /// The count so far.
    #[must_use]
    pub fn get(&self) -> f64 {
        self.series.value.get()
    }
}

impl Gauge {
    /// The same gauge for these label values. See [`Counter::with`].
    ///
    /// # Panics
    /// If a label name is not one.
    #[must_use]
    pub fn with(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            family: Arc::clone(&self.family),
            series: self.family.series(labels),
        }
    }

    /// Sets the value.
    pub fn set(&self, value: f64) {
        self.series.value.set(value);
    }

    /// Adds `delta`, which may be negative.
    pub fn add(&self, delta: f64) {
        self.series.value.add(delta);
    }

    /// The value now.
    #[must_use]
    pub fn get(&self) -> f64 {
        self.series.value.get()
    }
}

impl Histogram {
    /// The same histogram for these label values. See [`Counter::with`].
    ///
    /// # Panics
    /// If a label name is not one.
    #[must_use]
    pub fn with(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            family: Arc::clone(&self.family),
            series: self.family.series(labels),
        }
    }

    /// Counts `value` in its bucket. NaN is ignored.
    pub fn observe(&self, value: f64) {
        if value.is_nan() {
            return;
        }
        let bucket = self
            .family
            .buckets
            .iter()
            .position(|bound| value <= *bound)
            .unwrap_or(self.family.buckets.len());
        self.series.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.series.count.fetch_add(1, Ordering::Relaxed);
        self.series.value.add(value);
    }

    /// Times `work` and counts how long it took, in seconds.
    pub async fn time<F: std::future::Future>(&self, work: F) -> F::Output {
        let started = Instant::now();
        let output = work.await;
        self.observe(started.elapsed().as_secs_f64());
        output
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn escape_help(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\n', "\\n")
}

fn number(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value == f64::INFINITY {
        "+Inf".into()
    } else if value == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        format!("{value}")
    }
}

fn label_text(labels: &[(String, String)], extra: Option<(&str, &str)>) -> String {
    let mut parts: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape_label(v)))
        .collect();
    if let Some((k, v)) = extra {
        parts.push(format!("{k}=\"{}\"", escape_label(v)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    }
}

/// Every metric, in the Prometheus text format (version 0.0.4).
#[must_use]
pub fn render() -> String {
    let mut out = String::new();
    let families: Vec<(String, Arc<Family>)> = read(&registry().families)
        .iter()
        .map(|(name, family)| (name.clone(), Arc::clone(family)))
        .collect();
    for (name, family) in families {
        let series: Vec<(Labels, Arc<Series>)> = read(&family.series)
            .iter()
            .map(|(labels, series)| (labels.clone(), Arc::clone(series)))
            .collect();
        // A family asked for with labels only would show an empty unlabelled series.
        let shown: Vec<&(Labels, Arc<Series>)> = series
            .iter()
            .filter(|(labels, s)| {
                !labels.is_empty()
                    || series.len() == 1
                    || s.value.get() != 0.0
                    || s.count.load(Ordering::Relaxed) != 0
            })
            .collect();
        let _ = writeln!(out, "# HELP {name} {}", escape_help(&family.help));
        let _ = writeln!(out, "# TYPE {name} {}", family.kind.name());
        for (labels, s) in shown {
            match family.kind {
                Kind::Counter | Kind::Gauge => {
                    let _ = writeln!(
                        out,
                        "{name}{} {}",
                        label_text(labels, None),
                        number(s.value.get())
                    );
                }
                Kind::Histogram => {
                    let mut cumulative = 0;
                    for (i, bound) in family.buckets.iter().enumerate() {
                        cumulative += s.buckets[i].load(Ordering::Relaxed);
                        let _ = writeln!(
                            out,
                            "{name}_bucket{} {cumulative}",
                            label_text(labels, Some(("le", &number(*bound))))
                        );
                    }
                    let count = s.count.load(Ordering::Relaxed);
                    let _ = writeln!(
                        out,
                        "{name}_bucket{} {count}",
                        label_text(labels, Some(("le", "+Inf")))
                    );
                    let _ = writeln!(
                        out,
                        "{name}_sum{} {}",
                        label_text(labels, None),
                        number(s.value.get())
                    );
                    let _ = writeln!(out, "{name}_count{} {count}", label_text(labels, None));
                }
            }
        }
    }
    out
}

/// What serving the metrics needs: who may read them, and how to look at the database.
pub(crate) struct Endpoint {
    /// The digest of the token scrapers must send, if any.
    pub(crate) token: Option<[u8; 32]>,
    pub(crate) db: sea_orm::DatabaseConnection,
}

impl Endpoint {
    pub(crate) fn new(token: Option<&str>, db: sea_orm::DatabaseConnection) -> Self {
        use sha2::Digest;
        Self {
            token: token.map(|t| sha2::Sha256::digest(t.as_bytes()).into()),
            db,
        }
    }
}

/// Answers the scraper: every metric, after reading the database pool's state.
pub(crate) async fn serve(
    State(endpoint): State<Arc<Endpoint>>,
    headers: axum::http::HeaderMap,
) -> Response {
    use sha2::Digest;
    if let Some(expected) = &endpoint.token {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| <[u8; 32]>::from(sha2::Sha256::digest(t.trim().as_bytes())));
        if given.as_ref() != Some(expected) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
                "a token is needed to read the metrics\n",
            )
                .into_response();
        }
    }
    pool(&endpoint.db);
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        render(),
    )
        .into_response()
}

/// Reads how many database connections are open and how many idle, into gauges.
fn pool(db: &sea_orm::DatabaseConnection) {
    let sizes: Option<(u32, usize)> = match db.get_database_backend() {
        #[cfg(feature = "sqlite")]
        sea_orm::DbBackend::Sqlite => {
            let pool = db.get_sqlite_connection_pool();
            Some((pool.size(), pool.num_idle()))
        }
        #[cfg(feature = "postgres")]
        sea_orm::DbBackend::Postgres => {
            let pool = db.get_postgres_connection_pool();
            Some((pool.size(), pool.num_idle()))
        }
        #[cfg(feature = "mysql")]
        sea_orm::DbBackend::MySql => {
            let pool = db.get_mysql_connection_pool();
            Some((pool.size(), pool.num_idle()))
        }
        #[allow(unreachable_patterns)]
        _ => None,
    };
    if let Some((open, idle)) = sizes {
        let connections = gauge(
            "cadmus_db_connections",
            "Database connections in the pool, by state",
        );
        let idle = idle as f64;
        connections.with(&[("state", "idle")]).set(idle);
        connections
            .with(&[("state", "in_use")])
            .set((f64::from(open) - idle).max(0.0));
    }
}

/// The method as a label: one of the standard methods, or `other`, so that made-up methods
/// do not make a series each.
fn method_label(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "other",
    }
}

/// Takes a request off the in-flight count when dropped: also when the client goes away
/// before the answer, and the request's future with it.
struct InFlight(Gauge);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.add(-1.0);
    }
}

/// Counts each request, by method, route (the route's pattern, such as `/api/note/{id}`,
/// so ids do not make a series each) and status, and how long it took.
pub(crate) async fn http(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = method_label(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_owned(), |p| p.as_str().to_owned());
    let in_flight = gauge(
        "http_requests_in_flight",
        "Requests being answered right now",
    );
    in_flight.add(1.0);
    let guard = InFlight(in_flight);
    let response = next.run(request).await;
    drop(guard);
    let status = response.status().as_u16().to_string();
    counter(
        "http_requests_total",
        "Requests answered, by method, route and status",
    )
    .with(&[("method", method), ("route", &route), ("status", &status)])
    .inc();
    histogram(
        "http_request_duration_seconds",
        "Time taken to answer requests, by method and route",
    )
    .with(&[("method", method), ("route", &route)])
    .observe(started.elapsed().as_secs_f64());
    response
}

/// Counts a job's run and how long it took.
pub(crate) fn job_ran(job: &str, succeeded: bool, seconds: f64) {
    let status = if succeeded { "succeeded" } else { "failed" };
    counter("cadmus_job_runs_total", "Job runs, by job and outcome")
        .with(&[("job", job), ("status", status)])
        .inc();
    histogram("cadmus_job_duration_seconds", "Time job runs took, by job")
        .with(&[("job", job)])
        .observe(seconds);
}

/// The version running and when the process started, so dashboards can show restarts.
pub(crate) fn started() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        gauge("cadmus_info", "The Cadmus version running")
            .with(&[("version", env!("CARGO_PKG_VERSION"))])
            .set(1.0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        gauge(
            "process_start_time_seconds",
            "When the process started, in seconds since 1970",
        )
        .set(now.floor());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_gauges_and_histograms_render_as_prometheus_reads_them() {
        let orders = counter("test_render_orders_total", "Orders \"placed\"\ntoday");
        orders.with(&[("plan", "pro")]).inc();
        orders.with(&[("plan", "pro")]).add(2.0);
        orders.with(&[("plan", "a\"b\\c")]).inc();
        orders.with(&[("plan", "pro")]).add(-5.0);
        let carts = gauge("test_render_carts", "Carts");
        carts.set(4.0);
        carts.add(-1.5);
        let took = histogram_with_buckets("test_render_seconds", "Took", &[1.0, 0.1, 1.0]);
        took.observe(0.05);
        took.observe(0.5);
        took.observe(7.0);
        took.observe(f64::NAN);
        let text = render();
        for line in [
            "# HELP test_render_orders_total Orders \"placed\"\\ntoday",
            "# TYPE test_render_orders_total counter",
            "test_render_orders_total{plan=\"pro\"} 3",
            "test_render_orders_total{plan=\"a\\\"b\\\\c\"} 1",
            "# TYPE test_render_carts gauge",
            "test_render_carts 2.5",
            "# TYPE test_render_seconds histogram",
            "test_render_seconds_bucket{le=\"0.1\"} 1",
            "test_render_seconds_bucket{le=\"1\"} 2",
            "test_render_seconds_bucket{le=\"+Inf\"} 3",
            "test_render_seconds_sum 7.55",
            "test_render_seconds_count 3",
        ] {
            assert!(text.lines().any(|l| l == line), "{line} in\n{text}");
        }
        // Only labelled series for a family used with labels.
        assert!(
            !text.lines().any(|l| l == "test_render_orders_total 0"),
            "{text}"
        );
    }

    #[test]
    #[should_panic(expected = "is a counter, not a gauge")]
    fn a_name_keeps_its_kind() {
        let _ = counter("test_kind_total", "x");
        let _ = gauge("test_kind_total", "x");
    }

    #[test]
    #[should_panic(expected = "is not a metric name")]
    fn names_are_checked() {
        let _ = counter("9 lives", "x");
    }
}
