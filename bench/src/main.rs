//! `cadmus-bench`: serves the benchmark app, loads a server at a fixed rate, or runs the whole
//! suite and writes a report. See `bench/README.md`.

#![forbid(unsafe_code)]

mod compare;

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cadmus_bench::app;
use cadmus_bench::load::{self, HttpClient, Outcome, Plan, Target};
use clap::{Parser, Subcommand};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as Process};

#[derive(Parser)]
#[command(name = "cadmus-bench", about = "Benchmarks for Cadmus")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the benchmark app until stopped. The request log follows `LOG_LEVEL`
    /// (`warn` leaves it out).
    Serve {
        /// Address to listen on; port 0 picks a free one. The address is printed.
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: String,
        /// Serve the same route on plain axum instead, without Cadmus.
        #[arg(long)]
        bare: bool,
        /// Items to seed.
        #[arg(long, default_value_t = 10_000)]
        rows: u32,
        /// A database of your own (empty); by default a new SQLite file.
        #[arg(long)]
        database_url: Option<String>,
        /// Database connections in the pool.
        #[arg(long, default_value_t = 16)]
        pool: u32,
    },
    /// Sends one kind of request to a running server at a fixed rate, and reports.
    Load {
        /// The server, such as `http://127.0.0.1:3000`.
        #[arg(long)]
        url: String,
        /// The path to request.
        #[arg(long, default_value = "/bench/hello")]
        path: String,
        /// Requests per second.
        #[arg(long)]
        rate: f64,
        /// Seconds measured.
        #[arg(long, default_value_t = 10.0)]
        secs: f64,
        /// Seconds sent first without measuring.
        #[arg(long, default_value_t = 2.0)]
        warmup: f64,
        /// A header, as `Name: value`; may be repeated.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// The server's process id, to report its memory.
        #[arg(long)]
        pid: Option<u32>,
        /// Connections to hold open, sending headers that never end, while measuring.
        #[arg(long, default_value_t = 0)]
        slow_clients: usize,
    },
    /// Starts the servers, runs every scenario, and writes a report.
    Run {
        /// Only these scenarios (by name); all when none are given.
        #[arg(long = "scenario")]
        scenarios: Vec<String>,
        /// Seconds measured per scenario.
        #[arg(long, default_value_t = 10.0)]
        secs: f64,
        /// Seconds sent first, unmeasured, per scenario.
        #[arg(long, default_value_t = 2.0)]
        warmup: f64,
        /// Multiplies every scenario's rate.
        #[arg(long, default_value_t = 1.0)]
        rate_scale: f64,
        /// A short, gentle run to check that everything works (as CI does); not a measurement.
        #[arg(long)]
        quick: bool,
        /// Also find, for the main scenarios, the highest rate that keeps p99 under `--slo-ms`.
        #[arg(long)]
        capacity: bool,
        /// The p99 latency the capacity search must keep, in milliseconds.
        #[arg(long, default_value_t = 50.0)]
        slo_ms: f64,
        /// Items to seed.
        #[arg(long, default_value_t = 10_000)]
        rows: u32,
        /// A database of your own (empty); by default a new SQLite file.
        #[arg(long)]
        database_url: Option<String>,
        /// Keep the request log on (`LOG_LEVEL=info`), to include its cost.
        #[arg(long)]
        log: bool,
        /// Write the report (Markdown) here too.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write the results as JSON here, to compare runs.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Runs the same scenarios against Cadmus and the same app on Express, Fastify and
    /// FastAPI, one server at a time, each on a new database of the same PostgreSQL server.
    /// Needs `--features postgres` and podman (or docker) for the other servers.
    Compare(compare::Options),
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().command {
        Command::Serve {
            bind,
            bare,
            rows,
            database_url,
            pool,
        } => serve(&bind, bare, rows, database_url, pool).await,
        Command::Load {
            url,
            path,
            rate,
            secs,
            warmup,
            headers,
            pid,
            slow_clients,
        } => {
            let mut target = Target::get(path);
            for header in &headers {
                let (name, value) = header
                    .split_once(':')
                    .ok_or_else(|| format!("`{header}` is not `Name: value`"))?;
                target = target.header(&name.trim().to_ascii_lowercase(), value.trim());
            }
            let plan = plan(rate, secs, warmup, slow_clients);
            let outcome = load::run(
                &load::client(),
                url.trim_end_matches('/'),
                &target,
                plan,
                pid,
            )
            .await;
            println!("{}", summary(rate, &outcome));
            Ok(())
        }
        Command::Run {
            scenarios,
            secs,
            warmup,
            rate_scale,
            quick,
            capacity,
            slo_ms,
            rows,
            database_url,
            log,
            out,
            json,
        } => {
            let options = RunOptions {
                only: scenarios,
                secs: if quick { 2.0 } else { secs },
                warmup: if quick { 0.5 } else { warmup },
                rate_scale: if quick { 0.05 } else { rate_scale },
                capacity: capacity && !quick,
                slo_ms,
                rows: if quick { rows.min(1_000) } else { rows },
                database_url,
                log,
                pool: 16,
            };
            run_suite(options, out, json).await
        }
        Command::Compare(options) => compare::run(options).await,
    }
}

async fn serve(
    bind: &str,
    bare: bool,
    rows: u32,
    database_url: Option<String>,
    pool: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    if bare {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        println!("listening on http://{}", listener.local_addr()?);
        axum::serve(listener, app::bare()).await?;
        return Ok(());
    }
    let url = match database_url {
        Some(url) => url,
        None => {
            let file =
                std::env::temp_dir().join(format!("cadmus-bench-{}.sqlite3", std::process::id()));
            let _ = std::fs::remove_file(&file);
            format!("sqlite://{}?mode=rwc", file.display())
        }
    };
    let db = app::connect(&url, pool).await?;
    let app = app::app(&db, rows).await?;
    // The production way in: the `serve` command, which prints the address it listens on.
    app.run_from(["cadmus-bench", "serve", "--bind", bind])
        .await?;
    Ok(())
}

fn plan(rate: f64, secs: f64, warmup: f64, slow_clients: usize) -> Plan {
    Plan {
        rate,
        duration: Duration::from_secs_f64(secs),
        warmup: Duration::from_secs_f64(warmup),
        max_in_flight: 2_000,
        timeout: Duration::from_secs(10),
        slow_clients,
    }
}

fn summary(rate: f64, outcome: &Outcome) -> String {
    let mut text = format!(
        "rate {rate:.0}/s, answered {:.0}/s, p50 {:.2} ms, p90 {:.2} ms, p99 {:.2} ms, p99.9 {:.2} ms, max {:.2} ms, errors {:.2}%",
        outcome.throughput(),
        outcome.ms(0.5),
        outcome.ms(0.9),
        outcome.ms(0.99),
        outcome.ms(0.999),
        outcome.ms(1.0),
        outcome.error_rate() * 100.0,
    );
    if let Some(memory) = outcome.memory {
        text.push_str(&format!(
            ", server memory peak {:.1} MiB",
            memory.peak_kib as f64 / 1024.0
        ));
    }
    text.push_str(&format!(
        ", sent late by {:.3} ms (p99)",
        outcome.lag_ms(0.99)
    ));
    text
}

// ---- the suite ------------------------------------------------------------------------------

#[derive(Clone)]
struct RunOptions {
    only: Vec<String>,
    secs: f64,
    warmup: f64,
    rate_scale: f64,
    capacity: bool,
    slo_ms: f64,
    rows: u32,
    database_url: Option<String>,
    log: bool,
    /// Database connections the Cadmus server keeps.
    pool: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Server {
    Bare,
    Cadmus,
}

struct Scenario {
    name: &'static str,
    about: &'static str,
    server: Server,
    target: Target,
    rate: f64,
    slow_clients: usize,
}

/// The credentials the scenarios send.
struct Credentials {
    token: String,
    api_key: String,
    cookie: String,
}

fn scenarios(credentials: &Credentials) -> Vec<Scenario> {
    let bearer = format!("Bearer {}", credentials.token);
    let item = r#"{"name": "new item", "category": 3, "price": 250, "in_stock": true}"#;
    let login = format!(
        r#"{{"username": "{}", "password": "{}"}}"#,
        app::USERNAME,
        app::PASSWORD
    );
    let scenario = |name, about, server, target, rate| Scenario {
        name,
        about,
        server,
        target,
        rate,
        slow_clients: 0,
    };
    vec![
        scenario(
            "bare",
            "a route on plain axum: the baseline",
            Server::Bare,
            Target::get("/bench/hello"),
            2_000.0,
        ),
        scenario(
            "hello",
            "the same route through the layers Cadmus puts around every route",
            Server::Cadmus,
            Target::get("/bench/hello"),
            2_000.0,
        ),
        scenario(
            "list",
            "a page of 25 items, login token",
            Server::Cadmus,
            Target::get("/api/item?per_page=25").header("authorization", &bearer),
            500.0,
        ),
        scenario(
            "filter",
            "a filtered, sorted page of items",
            Server::Cadmus,
            Target::get("/api/item?category=7&price__gte=500&sort=-price&per_page=25")
                .header("authorization", &bearer),
            500.0,
        ),
        scenario(
            "search",
            "a text search over every item",
            Server::Cadmus,
            Target::get("/api/item?q=item%20123&per_page=25").header("authorization", &bearer),
            200.0,
        ),
        scenario(
            "api-key",
            "one item, with an API key (a lookup per request)",
            Server::Cadmus,
            Target::get("/api/item/1").header("x-api-key", &credentials.api_key),
            500.0,
        ),
        scenario(
            "admin",
            "the admin's list page, rendered",
            Server::Cadmus,
            Target::get("/admin/item").header("cookie", &credentials.cookie),
            200.0,
        ),
        scenario(
            "create",
            "a new item, through the API",
            Server::Cadmus,
            Target::get("/api/item")
                .header("authorization", &bearer)
                .post("application/json", item),
            200.0,
        ),
        scenario(
            "login",
            "a password login (Argon2, a few at a time)",
            Server::Cadmus,
            Target::get("/api/auth/token").post("application/json", login),
            20.0,
        ),
        // Slow clients must not hold up the others, whether the server keeps them or closes them.
        Scenario {
            slow_clients: 1_200,
            ..scenario(
                "slow-clients",
                "the `hello` route while 1200 connections send headers that never end",
                Server::Cadmus,
                Target::get("/bench/hello"),
                1_000.0,
            )
        },
    ]
}

/// The scenarios the capacity search runs, when asked.
const CAPACITY: [&str; 2] = ["hello", "list"];

struct Started {
    child: Child,
    base: String,
    pid: Option<u32>,
}

async fn start_server(
    bare: bool,
    options: &RunOptions,
) -> Result<Started, Box<dyn std::error::Error>> {
    let mut command = Process::new(std::env::current_exe()?);
    command.args([
        "serve",
        "--rows",
        &options.rows.to_string(),
        "--pool",
        &options.pool.to_string(),
    ]);
    if bare {
        command.arg("--bare");
    }
    if let Some(url) = &options.database_url {
        command.args(["--database-url", url]);
    }
    let mut child = command
        .env("LOG_LEVEL", if options.log { "info" } else { "warn" })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or("no output from the server")?;
    let mut lines = BufReader::new(stdout).lines();
    let base = tokio::time::timeout(Duration::from_secs(300), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(address) = line.strip_prefix("listening on ") {
                return Some(address.trim().to_owned());
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .ok_or("the server did not start")?;
    // Keep reading, so that the server never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Ok(Started { child, base, pid })
}

async fn send(
    client: &HttpClient,
    request: Request<Full<Bytes>>,
) -> Result<(hyper::StatusCode, hyper::HeaderMap, Bytes), Box<dyn std::error::Error>> {
    let response = client.request(request).await?;
    let (parts, body) = response.into_parts();
    Ok((
        parts.status,
        parts.headers,
        body.collect().await?.to_bytes(),
    ))
}

async fn credentials(
    client: &HttpClient,
    base: &str,
) -> Result<Credentials, Box<dyn std::error::Error>> {
    let login = json!({"username": app::USERNAME, "password": app::PASSWORD}).to_string();
    let (status, _, body) = send(
        client,
        Request::post(format!("{base}/api/auth/token"))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(login)))?,
    )
    .await?;
    let reply: Value = serde_json::from_slice(&body)?;
    let token = reply["token"]
        .as_str()
        .or_else(|| reply["access_token"].as_str())
        .ok_or_else(|| format!("no token in the login answer ({status}): {reply}"))?
        .to_owned();

    let (status, _, body) = send(
        client,
        Request::post(format!("{base}/api/auth/me/api-keys"))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Full::new(Bytes::from(
                r#"{"name": "bench", "expires_in_days": 30}"#,
            )))?,
    )
    .await?;
    let reply: Value = serde_json::from_slice(&body)?;
    let api_key = reply["key"]
        .as_str()
        .ok_or_else(|| format!("no API key in the answer ({status}): {reply}"))?
        .to_owned();

    let form = format!(
        "username={}&password={}",
        app::USERNAME,
        app::PASSWORD.replace(' ', "+")
    );
    let (status, headers, _) = send(
        client,
        Request::post(format!("{base}/admin/login"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Full::new(Bytes::from(form)))?,
    )
    .await?;
    let cookie = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("admin_token="))
        .and_then(|v| v.split(';').next())
        .ok_or_else(|| format!("no admin cookie in the login answer ({status})"))?
        .to_owned();
    Ok(Credentials {
        token,
        api_key,
        cookie,
    })
}

struct Measured {
    scenario: &'static str,
    about: &'static str,
    rate: f64,
    outcome: Outcome,
}

struct Capacity {
    scenario: &'static str,
    rate: Option<f64>,
    p99_ms: f64,
}

async fn run_suite(
    options: RunOptions,
    out: Option<PathBuf>,
    json_out: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    if cfg!(debug_assertions) {
        eprintln!("warning: a debug build; build with --release for numbers that mean anything");
    }
    let client = load::client();
    eprintln!("starting the servers ({} items)...", options.rows);
    let cadmus = start_server(false, &options).await?;
    let bare = start_server(true, &options).await?;
    let credentials = credentials(&client, &cadmus.base).await?;

    let mut results = Vec::new();
    for scenario in scenarios(&credentials) {
        if !options.only.is_empty() && !options.only.iter().any(|name| name == scenario.name) {
            continue;
        }
        let server = if scenario.server == Server::Bare {
            &bare
        } else {
            &cadmus
        };
        let rate = (scenario.rate * options.rate_scale).max(1.0);
        let plan = plan(rate, options.secs, options.warmup, scenario.slow_clients);
        let outcome = load::run(&client, &server.base, &scenario.target, plan, server.pid).await;
        eprintln!("{:>12}: {}", scenario.name, summary(rate, &outcome));
        if scenario.slow_clients > 0 {
            eprintln!(
                "{:>12}  {} of {} slow connections closed by the server",
                "", outcome.slow_clients_closed, scenario.slow_clients
            );
        }
        results.push(Measured {
            scenario: scenario.name,
            about: scenario.about,
            rate,
            outcome,
        });
        // Let connections from one scenario settle before the next.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let mut capacities = Vec::new();
    if options.capacity {
        for scenario in scenarios(&credentials) {
            if !CAPACITY.contains(&scenario.name)
                || (!options.only.is_empty() && !options.only.iter().any(|n| n == scenario.name))
            {
                continue;
            }
            eprintln!(
                "{:>12}: finding the highest rate with p99 under {} ms...",
                scenario.name, options.slo_ms
            );
            let found = capacity(&client, &cadmus, &scenario.target, &options).await;
            eprintln!(
                "{:>12}: {}",
                scenario.name,
                found
                    .rate
                    .map_or("no rate tried met it".to_owned(), |r| format!("{r:.0}/s"))
            );
            capacities.push(Capacity {
                scenario: scenario.name,
                ..found
            });
        }
    }

    let report = report(&options, &results, &capacities);
    println!("{report}");
    if let Some(path) = out {
        std::fs::write(path, &report)?;
    }
    if let Some(path) = json_out {
        std::fs::write(
            path,
            serde_json::to_string_pretty(&results_json(&options, &results, &capacities))?,
        )?;
    }
    drop((cadmus.child, bare.child));
    Ok(())
}

/// The highest rate whose p99 stays within the target with almost no errors: doubling until a
/// rate fails, then halving the gap three times.
async fn capacity(
    client: &HttpClient,
    server: &Started,
    target: &Target,
    options: &RunOptions,
) -> Capacity {
    let step_secs = (options.secs / 2.0).max(3.0);
    let attempt = |rate: f64| {
        let plan = plan(rate, step_secs, 1.0, 0);
        async move {
            let outcome = load::run(client, &server.base, target, plan, None).await;
            let meets = outcome.ms(0.99) <= options.slo_ms
                && outcome.error_rate() <= 0.001
                && outcome.throughput() >= rate * 0.95;
            if !meets {
                eprintln!(
                    "{:>12}  {rate:.0}/s missed: p99 {:.2} ms, errors {:.2}% {:?}, answered {:.0}/s",
                    "",
                    outcome.ms(0.99),
                    outcome.error_rate() * 100.0,
                    outcome.statuses,
                    outcome.throughput(),
                );
            }
            (meets, outcome.ms(0.99))
        }
    };
    let (mut good, mut bad): (Option<(f64, f64)>, Option<f64>) = (None, None);
    let mut rate = 250.0;
    while rate <= 512_000.0 {
        let (meets, p99) = attempt(rate).await;
        if meets {
            good = Some((rate, p99));
            rate *= 2.0;
        } else {
            bad = Some(rate);
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if let (Some((low, _)), Some(high)) = (good, bad) {
        let (mut low, mut high) = (low, high);
        for _ in 0..3 {
            let middle = (low + high) / 2.0;
            let (meets, p99) = attempt(middle).await;
            if meets {
                good = Some((middle, p99));
                low = middle;
            } else {
                high = middle;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Capacity {
        scenario: "",
        rate: good.map(|(rate, _)| rate),
        p99_ms: good.map_or(0.0, |(_, p99)| p99),
    }
}

fn environment(options: &RunOptions) -> Vec<(&'static str, String)> {
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "unknown".into());
    vec![
        ("Date (UTC)", utc_now()),
        ("Commit", commit),
        (
            "Build",
            if cfg!(debug_assertions) {
                "debug (not meaningful)".into()
            } else {
                "release".into()
            },
        ),
        (
            "CPUs",
            std::thread::available_parallelism().map_or("?".into(), |n| n.to_string()),
        ),
        (
            "OS",
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ),
        (
            "Database",
            options
                .database_url
                .as_deref()
                .map_or("SQLite file".into(), |url| {
                    url.split(':').next().unwrap_or("?").to_owned()
                }),
        ),
        ("Items", options.rows.to_string()),
        (
            "Request log",
            if options.log {
                "on".into()
            } else {
                "off".into()
            },
        ),
        (
            "Each scenario",
            format!(
                "{} s measured after {} s of warm-up",
                options.secs, options.warmup
            ),
        ),
        (
            "Load generator",
            "open loop, same machine; latency from when each request was due".into(),
        ),
    ]
}

fn report(options: &RunOptions, results: &[Measured], capacities: &[Capacity]) -> String {
    let mut text = String::from("# Cadmus benchmarks\n\n| | |\n|---|---|\n");
    for (name, value) in environment(options) {
        text.push_str(&format!("| {name} | {value} |\n"));
    }
    text.push_str(
        "\n## Latency at a fixed rate\n\n\
         | Scenario | Sends | Rate /s | Answered /s | p50 ms | p90 ms | p99 ms | p99.9 ms | max ms | Errors | Server MiB (peak) |\n\
         |---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for m in results {
        let o = &m.outcome;
        text.push_str(&format!(
            "| {} | {} | {:.0} | {:.0} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2}% | {} |\n",
            m.scenario,
            m.about,
            m.rate,
            o.throughput(),
            o.ms(0.5),
            o.ms(0.9),
            o.ms(0.99),
            o.ms(0.999),
            o.ms(1.0),
            o.error_rate() * 100.0,
            o.memory.map_or("".into(), |mem| format!(
                "{:.1}",
                mem.peak_kib as f64 / 1024.0
            )),
        ));
    }
    let worst_lag = results
        .iter()
        .map(|m| m.outcome.lag_ms(0.99))
        .fold(0.0, f64::max);
    text.push_str(&format!(
        "\nThe generator sent 99% of requests within {worst_lag:.3} ms of when they were due{}\n",
        if worst_lag > 0.5 {
            ": not small next to these latencies, which include its delay. Load from another \
             machine, or lower the rates."
        } else {
            "."
        }
    ));
    let failures: Vec<String> = results
        .iter()
        .filter(|m| m.outcome.error_rate() > 0.0)
        .map(|m| {
            format!(
                "`{}`: {:?} statuses, {} without an answer",
                m.scenario, m.outcome.statuses, m.outcome.failed
            )
        })
        .collect();
    if !failures.is_empty() {
        text.push_str(&format!("\nErrors: {}.\n", failures.join("; ")));
    }
    if let Some(slow) = results.iter().find(|m| m.scenario == "slow-clients") {
        text.push_str(&format!(
            "\n`slow-clients`: {} of the held connections were closed by the server during the run.\n",
            slow.outcome.slow_clients_closed
        ));
    }
    if !capacities.is_empty() {
        text.push_str(&format!(
            "\n## Capacity: the highest rate with p99 under {} ms and under 0.1% errors\n\n\
             | Scenario | Rate /s | p99 ms there |\n|---|---:|---:|\n",
            options.slo_ms
        ));
        for c in capacities {
            match c.rate {
                Some(rate) => text.push_str(&format!(
                    "| {} | {rate:.0} | {:.2} |\n",
                    c.scenario, c.p99_ms
                )),
                None => text.push_str(&format!("| {} | below 250 | |\n", c.scenario)),
            }
        }
    }
    text
}

fn results_json(options: &RunOptions, results: &[Measured], capacities: &[Capacity]) -> Value {
    let environment: serde_json::Map<String, Value> = environment(options)
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::String(v)))
        .collect();
    json!({
        "environment": environment,
        "scenarios": results.iter().map(|m| json!({
            "name": m.scenario,
            "rate": m.rate,
            "answered_per_sec": m.outcome.throughput(),
            "sent": m.outcome.sent,
            "failed": m.outcome.failed,
            "statuses": m.outcome.statuses,
            "error_rate": m.outcome.error_rate(),
            "latency_ms": {
                "p50": m.outcome.ms(0.5), "p90": m.outcome.ms(0.9), "p99": m.outcome.ms(0.99),
                "p99_9": m.outcome.ms(0.999), "max": m.outcome.ms(1.0),
            },
            "server_memory_kib": m.outcome.memory.map(|mem| json!({
                "start": mem.start_kib, "peak": mem.peak_kib, "end": mem.end_kib,
            })),
            "slow_clients_closed": m.outcome.slow_clients_closed,
            "sent_late_ms": {
                "p50": m.outcome.lag_ms(0.5), "p99": m.outcome.lag_ms(0.99), "max": m.outcome.lag_ms(1.0),
            },
        })).collect::<Vec<_>>(),
        "capacity": capacities.iter().map(|c| json!({
            "name": c.scenario, "slo_p99_ms": options.slo_ms, "rate": c.rate, "p99_ms": c.p99_ms,
        })).collect::<Vec<_>>(),
    })
}

/// The current date and time in UTC, as `2026-12-02 14:05`.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60
    )
}
