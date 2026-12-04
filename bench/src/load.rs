//! An open-loop load generator: requests leave at a fixed rate, whatever the server does,
//! and each one's latency counts from when it was due to leave, not from when it left.
//!
//! A generator that waits for each answer before sending the next (as most simple tools do)
//! slows down exactly when the server does, and so never sees the queue that builds up: its
//! percentiles look good when the service is not ("coordinated omission"). Here a late or
//! queued request is charged the whole wait.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hdrhistogram::Histogram;
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;

/// An HTTP/1.1 client that keeps connections open between requests.
pub type HttpClient = Client<HttpConnector, Full<Bytes>>;

/// A new client, with as many open connections as the load needs.
#[must_use]
pub fn client() -> HttpClient {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(usize::MAX)
        .build(connector)
}

/// One kind of request, sent over and over.
#[derive(Clone, Debug)]
pub struct Target {
    pub method: Method,
    pub path: String,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Bytes,
}

impl Target {
    /// A `GET` of `path`.
    #[must_use]
    pub fn get(path: impl Into<String>) -> Self {
        Self {
            method: Method::GET,
            path: path.into(),
            headers: Vec::new(),
            body: Bytes::new(),
        }
    }

    /// The same request with one more header.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            self.headers.push((name, value));
        }
        self
    }

    /// The same request as a `POST` of `body`, with its content type.
    #[must_use]
    pub fn post(mut self, content_type: &str, body: impl Into<Bytes>) -> Self {
        self.method = Method::POST;
        self.body = body.into();
        self.header("content-type", content_type)
    }

    /// The request, to the server at `base`.
    #[must_use]
    pub fn request(&self, base: &str) -> Request<Full<Bytes>> {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(format!("{base}{}", self.path));
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        request
            .body(Full::new(self.body.clone()))
            .expect("a target builds a valid request")
    }
}

/// How hard and for how long.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Requests per second, sent at even intervals.
    pub rate: f64,
    /// How long the measured part lasts.
    pub duration: Duration,
    /// Sent but not measured first, so that connections and caches are warm.
    pub warmup: Duration,
    /// Requests waiting for an answer at most; beyond it, new ones wait their turn, and the
    /// wait counts in their latency.
    pub max_in_flight: usize,
    /// A request without an answer by then counts as failed.
    pub timeout: Duration,
    /// Connections to hold open, sending a request's headers a little at a time and never
    /// finishing, as slow or malicious clients do, while the load runs.
    pub slow_clients: usize,
}

/// What a run measured.
#[derive(Debug)]
pub struct Outcome {
    /// Latencies of the measured requests that got an answer, in microseconds.
    pub latency: Histogram<u64>,
    /// Answers by status code.
    pub statuses: BTreeMap<u16, u64>,
    /// Requests that got no answer: connection errors and timeouts.
    pub failed: u64,
    /// Measured requests sent.
    pub sent: u64,
    /// How long the measured part took, to the last answer.
    pub elapsed: Duration,
    /// The server's memory, if its process was given.
    pub memory: Option<Memory>,
    /// Of the slow clients, how many the server had closed by the end.
    pub slow_clients_closed: usize,
    /// How late requests left, in microseconds: the generator's own error. When it is not
    /// small next to the latencies, the generator could not keep up and the latencies include
    /// its delay.
    pub lag: Histogram<u64>,
}

impl Outcome {
    /// Answers with a status below 400.
    #[must_use]
    pub fn ok(&self) -> u64 {
        self.statuses
            .iter()
            .filter(|(status, _)| **status < 400)
            .map(|(_, n)| n)
            .sum()
    }

    /// Answered requests per second.
    #[must_use]
    pub fn throughput(&self) -> f64 {
        self.latency.len() as f64 / self.elapsed.as_secs_f64().max(f64::EPSILON)
    }

    /// The share of measured requests that failed or got a status of 400 or more.
    #[must_use]
    pub fn error_rate(&self) -> f64 {
        if self.sent == 0 {
            return 0.0;
        }
        (self.sent - self.ok()) as f64 / self.sent as f64
    }

    /// The latency at `quantile` (0.5 for the median), in milliseconds.
    #[must_use]
    pub fn ms(&self, quantile: f64) -> f64 {
        self.latency.value_at_quantile(quantile) as f64 / 1000.0
    }

    /// How late the generator sent requests at `quantile`, in milliseconds.
    #[must_use]
    pub fn lag_ms(&self, quantile: f64) -> f64 {
        self.lag.value_at_quantile(quantile) as f64 / 1000.0
    }
}

/// The server process's resident memory.
#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub start_kib: u64,
    pub peak_kib: u64,
    pub end_kib: u64,
}

/// The memory of process `pid` and of every process it started, from `/proc` (Linux only):
/// a server of several processes, such as one per CPU, counts whole. Each process counts its
/// proportional share (PSS), so pages that forked workers share are not counted once per
/// worker; where that is not readable, its resident memory.
#[must_use]
pub fn server_kib(pid: u32) -> Option<u64> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(child) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            // `pid (name) state ppid ...`: the name may hold spaces, so read after the `)`.
            let parent = std::fs::read_to_string(format!("/proc/{child}/stat"))
                .ok()
                .and_then(|stat| {
                    let rest = stat.rsplit_once(')')?.1.to_owned();
                    rest.split_whitespace().nth(1)?.parse::<u32>().ok()
                });
            if let Some(parent) = parent {
                children.entry(parent).or_default().push(child);
            }
        }
    }
    let mut total = proportional_kib(pid).or_else(|| resident_kib(pid))?;
    let mut queue = children.get(&pid).cloned().unwrap_or_default();
    while let Some(next) = queue.pop() {
        total += proportional_kib(next)
            .or_else(|| resident_kib(next))
            .unwrap_or(0);
        queue.extend(children.get(&next).into_iter().flatten().copied());
    }
    Some(total)
}

fn proportional_kib(pid: u32) -> Option<u64> {
    let rollup = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    rollup
        .lines()
        .find_map(|line| line.strip_prefix("Pss:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The resident memory of process `pid`, from `/proc` (Linux only).
#[must_use]
pub fn resident_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

struct Sample {
    latency: Duration,
    lag: Duration,
    status: Option<StatusCode>,
}

/// Waits until `due`, to within a few microseconds. The timer alone wakes in whole
/// milliseconds, which would send requests up to a millisecond late: sleep until just
/// before, then spin.
async fn until(due: Instant) {
    let early = Duration::from_millis(2);
    if let Some(sleep_to) = due.checked_sub(early)
        && Instant::now() < sleep_to
    {
        tokio::time::sleep_until(sleep_to).await;
    }
    while Instant::now() < due {
        std::hint::spin_loop();
    }
}

/// Sends `target` to `base` (such as `http://127.0.0.1:3000`) as `plan` says, watching the
/// memory of the server's process `pid` if given.
pub async fn run(
    client: &HttpClient,
    base: &str,
    target: &Target,
    plan: Plan,
    pid: Option<u32>,
) -> Outcome {
    let slow = hold_slow_clients(base, plan.slow_clients).await;

    let start = Instant::now();
    let measure_from = start + plan.warmup;
    let end = measure_from + plan.duration;
    let period = Duration::from_secs_f64(1.0 / plan.rate.max(0.001));

    let memory = pid.map(|pid| {
        tokio::spawn(async move {
            tokio::time::sleep_until(measure_from).await;
            // Reading `/proc` for every process of a server takes milliseconds: on a thread of
            // its own, so that it never holds up the requests being sent.
            let sample = || async move {
                tokio::task::spawn_blocking(move || server_kib(pid))
                    .await
                    .ok()
                    .flatten()
            };
            let first = sample().await.unwrap_or(0);
            let (mut peak, mut last) = (first, first);
            while Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Some(now) = sample().await {
                    peak = peak.max(now);
                    last = now;
                }
            }
            Memory {
                start_kib: first,
                peak_kib: peak,
                end_kib: last,
            }
        })
    });

    let (samples, mut received) = mpsc::unbounded_channel::<Sample>();
    let collector = tokio::spawn(async move {
        let histogram = || {
            Histogram::<u64>::new_with_bounds(1, 120_000_000, 3).expect("valid histogram bounds")
        };
        let (mut latency, mut lag) = (histogram(), histogram());
        let mut statuses = BTreeMap::new();
        let (mut failed, mut sent) = (0, 0);
        while let Some(sample) = received.recv().await {
            sent += 1;
            let late = u64::try_from(sample.lag.as_micros()).unwrap_or(u64::MAX);
            lag.saturating_record(late.max(1));
            match sample.status {
                Some(status) => {
                    let micros = u64::try_from(sample.latency.as_micros()).unwrap_or(u64::MAX);
                    latency.saturating_record(micros.max(1));
                    *statuses.entry(status.as_u16()).or_insert(0) += 1;
                }
                None => failed += 1,
            }
        }
        (latency, lag, statuses, failed, sent)
    });

    let in_flight = Arc::new(Semaphore::new(plan.max_in_flight));
    let mut sent: u64 = 0;
    loop {
        // From the start each time, so that rounding does not add up over a long run.
        let due = start + period.mul_f64(sent as f64);
        if due >= end {
            break;
        }
        until(due).await;
        let Ok(permit) = Arc::clone(&in_flight).acquire_owned().await else {
            break;
        };
        let request = target.request(base);
        let (client, samples, timeout) = (client.clone(), samples.clone(), plan.timeout);
        tokio::spawn(async move {
            let lag = due.elapsed();
            let answer = tokio::time::timeout(timeout, async {
                let response = client.request(request).await.ok()?;
                let status = response.status();
                response.into_body().collect().await.ok()?;
                Some(status)
            })
            .await;
            if due >= measure_from {
                let _ = samples.send(Sample {
                    latency: due.elapsed(),
                    lag,
                    status: answer.ok().flatten(),
                });
            }
            drop(permit);
        });
        sent += 1;
    }
    // Every request answered or timed out.
    let everyone = u32::try_from(plan.max_in_flight).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(
        plan.timeout + Duration::from_secs(1),
        in_flight.acquire_many(everyone),
    )
    .await;
    // The measured window, or longer if the last answers came after it.
    let elapsed = measure_from
        .elapsed()
        .clamp(plan.duration, plan.duration + plan.timeout);
    drop(samples);
    let (latency, lag, statuses, failed, sent) =
        collector.await.expect("the collector does not panic");
    let memory = match memory {
        Some(task) => task.await.ok(),
        None => None,
    };
    let slow_clients_closed = count_closed(slow).await;

    Outcome {
        latency,
        statuses,
        failed,
        sent,
        elapsed,
        memory,
        slow_clients_closed,
        lag,
    }
}

/// Opens `count` connections that start a request and never finish its headers.
async fn hold_slow_clients(base: &str, count: usize) -> Vec<TcpStream> {
    let address = base.trim_start_matches("http://").trim_end_matches('/');
    let mut held = Vec::with_capacity(count);
    for _ in 0..count {
        let Ok(mut stream) = TcpStream::connect(address).await else {
            break;
        };
        if stream
            .write_all(b"GET /bench/hello HTTP/1.1\r\nhost: bench\r\nx-slow: ")
            .await
            .is_ok()
        {
            held.push(stream);
        }
    }
    held
}

/// How many of `held` the server has closed.
async fn count_closed(held: Vec<TcpStream>) -> usize {
    let mut closed = 0;
    for mut stream in held {
        let mut byte = [0u8; 1];
        // Closed, or answered with an error and then closed: either way, no longer held.
        if let Ok(Ok(0) | Err(_)) =
            tokio::time::timeout(Duration::from_millis(5), stream.read(&mut byte)).await
        {
            closed += 1;
        }
    }
    closed
}
