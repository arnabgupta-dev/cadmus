---
title: Jobs
section: Guides
order: 165
summary: Chores that run on a schedule, once per run however many servers there are, with a record of every run in the admin.
---

Most apps have chores that nobody asks for: closing subscriptions whose period ended,
retrying failed payments, sending a nightly report, cleaning out old rows. Register them as
**jobs** and the servers run them on a schedule:

```rust
use std::time::Duration;
use cadmus::Job;

let app = models::register(app)
    .job(
        Job::every("close_expired", Duration::from_secs(60), |ctx| async move {
            billing::close_expired(&ctx.db).await?;
            Ok(())
        })
        .about("Close subscriptions whose period ended"),
    )
    .job(
        Job::every("nightly_report", Duration::from_secs(24 * 60 * 60), |ctx| async move {
            reports::send_nightly(&ctx.db).await
        })
        .timeout(Duration::from_secs(30 * 60)),
    );
```

Then run `cargo run -- migrate`: it adds the two tables jobs need, `job_schedule` and
`job_run`.

## When a job runs

- A job first runs as soon as a server starts, then every period: each run starts a period
  after the one before it started, or at once if that one took longer.
- Every server started with `serve` looks for due jobs every 5 seconds. With several
  servers, each run happens on **one** of them: a server claims the job in the database
  before running it, and the others leave it alone.
- A run longer than its time limit (`.timeout(...)`, 10 minutes by default, at most a week)
  is stopped and counted as failed. Periods are at most a year.
- The servers compare times by their own clocks, so keep them in step (as NTP does); a
  server whose clock is a minute ahead may take over a job a minute early.
- A run that fails (returns an error, panics, or is stopped) is recorded with its error and
  logged; the job runs again at its next time as usual. Return an error rather than retrying
  in a loop, so the failure shows.
- If a server stops in the middle of a run, the job waits for its time limit and a minute
  more, then another server takes it over; the cut-off run is recorded as **abandoned**.
  When a server shuts down, it lets runs in progress finish for as long as
  `server.shutdown_timeout` allows, then records the rest as abandoned and due at once.

Each run is one call of the function, and two runs of one job never overlap. Make a job safe
to run again after it was cut off, since that can happen: work in transactions, or mark what
is done as you go.

## The Jobs page

Superusers find **Jobs** in the admin's menu: each job with its period, how its last run
went and what it is doing now. A job's page lists its latest runs (the last hundred are kept),
with how long each took, which server ran it, and the error of those that failed.

**Run now** asks for a run at once, for example after fixing what made it fail: the next
server to look runs it, within seconds, and the run records who asked. The next scheduled run
is then a period after it.

## Running jobs elsewhere

| Command | What it does |
|---|---|
| `cargo run -- runjob close_expired` | run one job now, here, and print whether it succeeded; refused while a server is running that job |
| `cargo run -- jobs` | run the jobs as they fall due, without serving requests |

To keep the jobs off the servers that answer requests, turn them off there with
`App::jobs_in_server(false)` and start one or more processes with `cargo run -- jobs`.

`App::run_due_jobs()` runs whatever is due, once, and returns the names: use it in tests, or
to run jobs from a scheduler of your own instead.

## What a job gets

`ctx.db` is the database connection, `ctx.name` the job's name, and `ctx.requested_by` the
superuser who pressed **Run now** (or `command line` for `runjob`), `None` for a scheduled
run. Anything else the job needs, such as a mailer or an HTTP client, goes into the closure:

```rust
let mailer = mailer.clone();
app.job(Job::every("digest", Duration::from_secs(3600), move |ctx| {
    let mailer = mailer.clone();
    async move { digest::send(&ctx.db, &mailer).await }
}))
```
