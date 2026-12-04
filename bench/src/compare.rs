//! `compare`: the same scenarios against Cadmus and the same app written on other
//! frameworks, one server at a time, each on a new database of the same PostgreSQL server.
//!
//! The other servers live in `bench/compare/` and run in containers on the host's network,
//! so that nothing but the framework differs: the same machine, the same database server,
//! the same number of database connections, the same rows, the same requests.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as Process;

use crate::load::{self, HttpClient};
use crate::{
    Capacity, Credentials, Measured, RunOptions, Started, capacity, credentials, plan, send,
    summary, utc_now,
};

/// The servers `compare` knows, by name, with how the report names them.
const SERVERS: [(&str, &str); 4] = [
    ("cadmus", "Cadmus"),
    ("express", "Express"),
    ("fastify", "Fastify"),
    ("fastapi", "FastAPI"),
];

#[derive(clap::Args)]
pub(crate) struct Options {
    /// A PostgreSQL server to make the databases on, as a URL to a database there that may
    /// create others, e.g. `postgres://postgres:test@127.0.0.1:55432/postgres`.
    #[arg(long)]
    database_url: String,
    /// The servers to compare, in order.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "cadmus,express,fastify,fastapi"
    )]
    servers: Vec<String>,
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
    /// Also find, for `--capacity-for`, the highest rate that keeps p99 under `--slo-ms`.
    #[arg(long)]
    capacity: bool,
    /// The scenarios the capacity search runs.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "hello,list,api-key,admin,create"
    )]
    capacity_for: Vec<String>,
    /// The p99 latency the capacity search must keep, in milliseconds.
    #[arg(long, default_value_t = 50.0)]
    slo_ms: f64,
    /// Items to seed.
    #[arg(long, default_value_t = 10_000)]
    rows: u32,
    /// Database connections each server keeps, in all: Cadmus's pool, or the workers' pools
    /// together (divided evenly between them).
    #[arg(long, default_value_t = 48)]
    connections: u32,
    /// Processes the other servers run, one per CPU by default.
    #[arg(long)]
    workers: Option<u32>,
    /// The container tool that builds and runs the other servers.
    #[arg(long, default_value = "podman")]
    container: String,
    /// Write the report (Markdown) here too.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Write the results as JSON here.
    #[arg(long)]
    json: Option<PathBuf>,
}

/// What a scenario sends, in words that fit every server.
fn about(scenario: &str) -> &'static str {
    match scenario {
        "hello" => "a route that answers `hello`",
        "list" => "a page of 25 items, login token",
        "filter" => "a filtered, sorted page of items",
        "search" => "a text search over every item",
        "api-key" => "one item, with an API key (a lookup per request)",
        "admin" => "the admin's list page, rendered",
        "create" => "a new item, through the API",
        "login" => "a password login (Argon2)",
        "slow-clients" => "`hello` while 1200 connections send headers that never end",
        _ => "",
    }
}

/// One server's results.
struct Contender {
    name: &'static str,
    label: &'static str,
    about: String,
    results: Vec<Measured>,
    capacities: Vec<Capacity>,
    /// Bytes of each scenario's answer, by scenario.
    sizes: Vec<(&'static str, usize)>,
}

/// A running server, and what stops it.
struct Running {
    started: Started,
    container: Option<String>,
    about: String,
}

pub(crate) async fn run(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    if cfg!(debug_assertions) {
        eprintln!("warning: a debug build; build with --release for numbers that mean anything");
    }
    let servers: Vec<(&'static str, &'static str)> = options
        .servers
        .iter()
        .map(|name| {
            SERVERS
                .iter()
                .find(|(known, _)| known == name)
                .copied()
                .ok_or_else(|| {
                    format!(
                        "no server `{name}`; the servers are cadmus, express, fastify and fastapi"
                    )
                })
        })
        .collect::<Result<_, _>>()?;
    let workers = options.workers.unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1))
    });
    let images = compare_dir();
    for (name, _) in &servers {
        if let Some(image) = image_of(name) {
            eprintln!("building the {image} image...");
            build_image(&options.container, image, &images).await?;
        }
    }
    let database_version = database::version(&options.database_url).await?;
    let run_options = RunOptions {
        only: options.scenarios.clone(),
        secs: options.secs,
        warmup: options.warmup,
        rate_scale: options.rate_scale,
        capacity: options.capacity,
        slo_ms: options.slo_ms,
        rows: options.rows,
        database_url: None,
        log: false,
        pool: options.connections,
    };
    let client = load::client();
    let mut contenders = Vec::new();
    for (name, label) in servers {
        let url = database::fresh(&options.database_url, &format!("bench_{name}")).await?;
        eprintln!("starting {label} ({} items)...", options.rows);
        let running = start(name, &url, &options, workers, &run_options).await?;
        database::analyze(&url).await?;
        let contender = measure(&client, name, label, &running, &run_options, &options).await;
        stop(running, &options.container).await;
        contenders.push(contender?);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let report = report(&options, workers, &database_version, &contenders);
    println!("{report}");
    if let Some(path) = &options.out {
        std::fs::write(path, &report)?;
    }
    if let Some(path) = &options.json {
        std::fs::write(
            path,
            serde_json::to_string_pretty(&results_json(
                &options,
                workers,
                &database_version,
                &contenders,
            ))?,
        )?;
    }
    Ok(())
}

async fn measure(
    client: &HttpClient,
    name: &'static str,
    label: &'static str,
    running: &Running,
    run_options: &RunOptions,
    options: &Options,
) -> Result<Contender, Box<dyn std::error::Error>> {
    let server = &running.started;
    let credentials: Credentials = credentials(client, &server.base).await?;
    let scenarios: Vec<_> = crate::scenarios(&credentials)
        .into_iter()
        .filter(|s| s.name != "bare")
        .filter(|s| options.scenarios.is_empty() || options.scenarios.iter().any(|n| n == s.name))
        .collect();

    let mut sizes = Vec::new();
    for scenario in &scenarios {
        if let Ok((_, _, body)) = send(client, scenario.target.request(&server.base)).await {
            sizes.push((scenario.name, body.len()));
        }
    }

    let mut results = Vec::new();
    for scenario in &scenarios {
        let rate = (scenario.rate * options.rate_scale).max(1.0);
        let plan = plan(rate, options.secs, options.warmup, scenario.slow_clients);
        let outcome = load::run(client, &server.base, &scenario.target, plan, server.pid).await;
        eprintln!(
            "{label:>8} {:>12}: {}",
            scenario.name,
            summary(rate, &outcome)
        );
        results.push(Measured {
            scenario: scenario.name,
            about: about(scenario.name),
            rate,
            outcome,
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let mut capacities = Vec::new();
    if options.capacity {
        for scenario in &scenarios {
            if !options.capacity_for.iter().any(|n| n == scenario.name) {
                continue;
            }
            eprintln!(
                "{label:>8} {:>12}: finding the highest rate with p99 under {} ms...",
                scenario.name, options.slo_ms
            );
            let found = capacity(client, server, &scenario.target, run_options).await;
            eprintln!(
                "{label:>8} {:>12}: {}",
                scenario.name,
                found
                    .rate
                    .map_or("no rate tried met it".to_owned(), |r| format!("{r:.0}/s"))
            );
            capacities.push(Capacity {
                scenario: scenario.name,
                ..found
            });
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(Contender {
        name,
        label,
        about: running.about.clone(),
        results,
        capacities,
        sizes,
    })
}

/// The version of the Cadmus being measured, from its `Cargo.toml`.
fn cadmus_version() -> &'static str {
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml"))
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or("?")
}

/// Where the other servers' sources are.
fn compare_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("compare")
}

/// The image a server runs in, and the folder it is built from.
fn image_of(name: &str) -> Option<&'static str> {
    match name {
        "express" | "fastify" => Some("node"),
        "fastapi" => Some("fastapi"),
        _ => None,
    }
}

async fn build_image(
    container: &str,
    image: &str,
    dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = Process::new(container)
        .args(["build", "-q", "-t", &format!("cadmus-bench-{image}")])
        .arg(dir.join(image))
        .stdout(Stdio::null())
        .status()
        .await
        .map_err(|e| format!("could not run `{container}`: {e}"))?;
    if !status.success() {
        return Err(format!("`{container} build` failed for {image}").into());
    }
    Ok(())
}

/// A port nobody listens on now.
fn free_port() -> Result<u16, std::io::Error> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

async fn start(
    name: &'static str,
    url: &str,
    options: &Options,
    workers: u32,
    run_options: &RunOptions,
) -> Result<Running, Box<dyn std::error::Error>> {
    let Some(image) = image_of(name) else {
        let started = crate::start_server(
            false,
            &RunOptions {
                database_url: Some(url.to_owned()),
                ..run_options.clone()
            },
        )
        .await?;
        return Ok(Running {
            started,
            container: None,
            about: format!(
                "Cadmus {} on Rust {}, one process, {} database connections",
                cadmus_version(),
                env!("BENCH_RUSTC_VERSION"),
                options.connections
            ),
        });
    };
    let port = free_port()?;
    let container = format!("cadmus-bench-{name}");
    let _ = Process::new(&options.container)
        .args(["rm", "-f", &container])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    let per_worker = (options.connections / workers).max(1);
    let mut command = Process::new(&options.container);
    command.args(["run", "--rm", "--name", &container, "--network", "host"]);
    for (key, value) in [
        ("PORT", port.to_string()),
        ("DATABASE_URL", url.to_owned()),
        ("ROWS", options.rows.to_string()),
        ("WORKERS", workers.to_string()),
        ("POOL_PER_WORKER", per_worker.to_string()),
    ] {
        command.args(["-e", &format!("{key}={value}")]);
    }
    command.arg(format!("localhost/cadmus-bench-{image}"));
    if image == "node" {
        command.arg(name);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().ok_or("no output from the server")?;
    let mut lines = BufReader::new(stdout).lines();
    let (base, about) = tokio::time::timeout(Duration::from_secs(300), async {
        let mut about = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(text) = line.strip_prefix("about: ") {
                about = text.to_owned();
            } else if let Some(address) = line.strip_prefix("listening on ") {
                return Some((address.trim().to_owned(), about));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| format!("{name} did not start"))?;
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    // The container's first process, as the host sees it: the server's memory is its and its
    // children's.
    let inspected = Process::new(&options.container)
        .args(["inspect", "-f", "{{.State.Pid}}", &container])
        .output()
        .await?;
    let pid = String::from_utf8_lossy(&inspected.stdout)
        .trim()
        .parse()
        .ok();
    Ok(Running {
        started: Started { child, base, pid },
        container: Some(container),
        about,
    })
}

async fn stop(running: Running, container: &str) {
    if let Some(name) = &running.container {
        let _ = Process::new(container)
            .args(["rm", "-f", "-t", "5", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    drop(running.started.child);
}

#[cfg(feature = "postgres")]
mod database {
    use sea_orm::{ConnectionTrait, Database, Statement};

    type Error = Box<dyn std::error::Error>;

    /// `url` with its database replaced by `name`.
    pub(super) fn with_database(url: &str, name: &str) -> String {
        let (base, query) = url.split_once('?').map_or((url, ""), |(b, q)| (b, q));
        let head = base.rsplit_once('/').map_or(base, |(head, _)| head);
        if query.is_empty() {
            format!("{head}/{name}")
        } else {
            format!("{head}/{name}?{query}")
        }
    }

    /// A new, empty database `name` on the server of `admin_url`; its URL.
    pub(super) async fn fresh(admin_url: &str, name: &str) -> Result<String, Error> {
        let db = Database::connect(admin_url).await?;
        db.execute_unprepared(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .await?;
        db.execute_unprepared(&format!("CREATE DATABASE {name}"))
            .await?;
        db.close().await?;
        Ok(with_database(admin_url, name))
    }

    /// Fresh planner statistics, so that every server's queries are planned alike.
    pub(super) async fn analyze(url: &str) -> Result<(), Error> {
        let db = Database::connect(url).await?;
        db.execute_unprepared("ANALYZE").await?;
        db.close().await?;
        Ok(())
    }

    pub(super) async fn version(url: &str) -> Result<String, Error> {
        let db = Database::connect(url).await?;
        let row = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                "SHOW server_version",
            ))
            .await?
            .ok_or("no server version")?;
        let version: String = row.try_get("", "server_version")?;
        db.close().await?;
        Ok(format!(
            "PostgreSQL {}",
            version.split_whitespace().next().unwrap_or(&version)
        ))
    }
}

#[cfg(not(feature = "postgres"))]
mod database {
    type Error = Box<dyn std::error::Error>;
    const NEEDS: &str = "`compare` runs on PostgreSQL: build with `--features postgres`";

    pub(super) async fn fresh(_: &str, _: &str) -> Result<String, Error> {
        Err(NEEDS.into())
    }
    pub(super) async fn analyze(_: &str) -> Result<(), Error> {
        Err(NEEDS.into())
    }
    pub(super) async fn version(_: &str) -> Result<String, Error> {
        Err(NEEDS.into())
    }
}

fn cell(contender: &Contender, scenario: &str, value: impl Fn(&Measured) -> String) -> String {
    contender
        .results
        .iter()
        .find(|m| m.scenario == scenario)
        .map_or_else(String::new, |m| {
            let errors = m.outcome.error_rate();
            if errors > 0.0 {
                format!("{} ({:.1}% errors)", value(m), errors * 100.0)
            } else {
                value(m)
            }
        })
}

fn scenario_names(contenders: &[Contender]) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for contender in contenders {
        for m in &contender.results {
            if !names.contains(&m.scenario) {
                names.push(m.scenario);
            }
        }
    }
    names
}

fn table(
    contenders: &[Contender],
    names: &[&'static str],
    value: impl Fn(&Measured) -> String,
) -> String {
    let mut text = String::from("| Scenario |");
    let mut rule = String::from("|---|");
    for c in contenders {
        text.push_str(&format!(" {} |", c.label));
        rule.push_str("---:|");
    }
    text.push('\n');
    text.push_str(&rule);
    text.push('\n');
    for name in names {
        text.push_str(&format!("| {name} |"));
        for c in contenders {
            text.push_str(&format!(" {} |", cell(c, name, &value)));
        }
        text.push('\n');
    }
    text
}

fn report(options: &Options, workers: u32, database: &str, contenders: &[Contender]) -> String {
    let labels: Vec<&str> = contenders.iter().map(|c| c.label).collect();
    let mut text = format!("# {} compared\n\n| | |\n|---|---|\n", labels.join(", "));
    for (name, value) in environment(options, workers, database) {
        text.push_str(&format!("| {name} | {value} |\n"));
    }
    text.push_str("\n| Server | Runs as |\n|---|---|\n");
    for c in contenders {
        text.push_str(&format!("| {} | {} |\n", c.label, c.about));
    }
    let names = scenario_names(contenders);

    text.push_str(
        "\n## What each scenario sends\n\n| Scenario | Sends | Rate /s |\n|---|---|---:|\n",
    );
    for name in &names {
        let rate = contenders
            .iter()
            .find_map(|c| c.results.iter().find(|m| m.scenario == *name))
            .map_or(0.0, |m| m.rate);
        text.push_str(&format!("| {name} | {} | {rate:.0} |\n", about(name)));
    }

    if contenders.iter().any(|c| !c.capacities.is_empty()) {
        text.push_str(&format!(
            "\n## Capacity: the highest rate with p99 under {} ms, under 0.1% errors and the whole rate answered\n\n",
            options.slo_ms
        ));
        let mut header = String::from("| Scenario |");
        let mut rule = String::from("|---|");
        for c in contenders {
            header.push_str(&format!(" {} /s |", c.label));
            rule.push_str("---:|");
        }
        text.push_str(&format!("{header}\n{rule}\n"));
        for name in &options.capacity_for {
            if !names.contains(&name.as_str()) {
                continue;
            }
            text.push_str(&format!("| {name} |"));
            for c in contenders {
                let found = c.capacities.iter().find(|cap| cap.scenario == name);
                text.push_str(&match found {
                    Some(Capacity {
                        rate: Some(rate),
                        p99_ms,
                        ..
                    }) => format!(" {rate:.0} (p99 {p99_ms:.1} ms) |"),
                    Some(_) => " below 250 |".to_owned(),
                    None => " |".to_owned(),
                });
            }
            text.push('\n');
        }
    }

    text.push_str("\n## p99 latency at the fixed rate, ms\n\n");
    text.push_str(&table(contenders, &names, |m| {
        format!("{:.2}", m.outcome.ms(0.99))
    }));
    text.push_str("\n## Median latency at the fixed rate, ms\n\n");
    text.push_str(&table(contenders, &names, |m| {
        format!("{:.2}", m.outcome.ms(0.5))
    }));
    text.push_str(
        "\n## Server memory, peak MiB (every process of the server, proportional share)\n\n",
    );
    text.push_str(&table(contenders, &names, |m| {
        m.outcome.memory.map_or_else(String::new, |mem| {
            format!("{:.0}", mem.peak_kib as f64 / 1024.0)
        })
    }));

    text.push_str("\n## Answer size, bytes\n\n");
    let mut header = String::from("| Scenario |");
    let mut rule = String::from("|---|");
    for c in contenders {
        header.push_str(&format!(" {} |", c.label));
        rule.push_str("---:|");
    }
    text.push_str(&format!("{header}\n{rule}\n"));
    for name in &names {
        text.push_str(&format!("| {name} |"));
        for c in contenders {
            let size = c.sizes.iter().find(|(n, _)| n == name).map(|(_, s)| *s);
            text.push_str(&size.map_or(" |".to_owned(), |s| format!(" {s} |")));
        }
        text.push('\n');
    }

    let worst_lag = contenders
        .iter()
        .flat_map(|c| &c.results)
        .map(|m| m.outcome.lag_ms(0.99))
        .fold(0.0, f64::max);
    text.push_str(&format!(
        "\nThe generator sent 99% of requests within {worst_lag:.3} ms of when they were due.\n"
    ));
    for c in contenders {
        let failures: Vec<String> = c
            .results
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
            text.push_str(&format!("\n{} errors: {}.\n", c.label, failures.join("; ")));
        }
        if let Some(slow) = c.results.iter().find(|m| m.scenario == "slow-clients") {
            text.push_str(&format!(
                "\n{} `slow-clients`: {} of 1200 held connections closed by the server during the run.\n",
                c.label, slow.outcome.slow_clients_closed
            ));
        }
    }
    text
}

fn environment(options: &Options, workers: u32, database: &str) -> Vec<(&'static str, String)> {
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
            "CPUs",
            std::thread::available_parallelism().map_or("?".into(), |n| n.to_string()),
        ),
        (
            "OS",
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ),
        (
            "Database",
            format!("{database} on the same machine, a new database for each server"),
        ),
        ("Items", options.rows.to_string()),
        (
            "Database connections",
            format!("{} per server, in all", options.connections),
        ),
        (
            "Processes",
            format!("Cadmus one (on every CPU); the others {workers}, one per CPU"),
        ),
        (
            "Each scenario",
            format!(
                "{} s measured after {} s of warm-up; servers one at a time",
                options.secs, options.warmup
            ),
        ),
        (
            "Load generator",
            "open loop, same machine; latency from when each request was due".into(),
        ),
    ]
}

fn results_json(
    options: &Options,
    workers: u32,
    database: &str,
    contenders: &[Contender],
) -> Value {
    let environment: serde_json::Map<String, Value> = environment(options, workers, database)
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::String(v)))
        .collect();
    json!({
        "environment": environment,
        "servers": contenders.iter().map(|c| json!({
            "name": c.name,
            "label": c.label,
            "about": c.about,
            "answer_bytes": c.sizes.iter().map(|(n, s)| (n.to_string(), json!(s))).collect::<serde_json::Map<_, _>>(),
            "scenarios": c.results.iter().map(|m| json!({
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
                "sent_late_ms_p99": m.outcome.lag_ms(0.99),
            })).collect::<Vec<_>>(),
            "capacity": c.capacities.iter().map(|cap| json!({
                "name": cap.scenario, "slo_p99_ms": options.slo_ms, "rate": cap.rate, "p99_ms": cap.p99_ms,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}
