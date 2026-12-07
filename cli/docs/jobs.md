---
title: Jobs
section: Guides
order: 165
summary: Chores that run on a schedule, and one-off tasks queued in the background, each run on one server, retried when they fail, and recorded in the admin.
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

## One-off tasks

Some work should happen once, soon, but not while the person waits: sending a welcome
e-mail after a sign-up, resizing an uploaded picture, calling another service. Register the
kind of task, then **queue** one whenever there is work for it:

```rust
use std::time::Duration;
use cadmus::Task;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Welcome {
    user_id: i32,
}

let app = models::register(app).task(
    Task::new("send_welcome", |ctx| async move {
        let Welcome { user_id } = ctx.payload()?;
        welcome::send(&ctx.db, user_id).await
    })
    .attempts(5)
    .wait(Duration::from_secs(30), Duration::from_secs(3600)),
);
```

```rust
// In a handler, a model's hook or a job:
let txn = db.begin().await?;
let user = signup::create(&txn, &form).await?;
cadmus::tasks::queue(&txn, "send_welcome", &Welcome { user_id: user.id }).await?;
txn.commit().await?;
```

Queued on the transaction of the change it follows, a task is queued only if the change is
saved: no e-mail for a sign-up that was rolled back. `queue_at` takes a time to run it at.
`migrate` adds the table tasks need, `job_task`.

- **Where they run.** The same servers that run jobs (`serve`, unless
  `App::jobs_in_server(false)`, and `cargo run -- jobs`) look for due tasks every second and
  claim each before running it, so an attempt runs on one server. Each server runs up to 8
  at once (`App::tasks_at_once`).
- **When one fails** (it returns an error, panics, or takes longer than its time limit,
  10 minutes by default, `Task::timeout`), it is tried again later: by default 5 attempts
  in all, waiting 10 seconds before the second and twice as long before each next one, up to
  an hour, each wait shortened at random by up to half so that tasks that failed together
  do not come back together. `Task::retry_if` says which errors are worth another attempt;
  others give up at once. `ctx.attempt` tells the task which attempt it is.
- **When it keeps failing**, it is kept as **dead**, with its last error. Superusers see the
  dead tasks, and those waiting, running and done, on the admin's **Tasks** page, and
  retry (with its attempts counted afresh) or delete them there.
- **If a server stops** in the middle of an attempt, another takes the task over once its
  lease runs out (its time limit and a minute), counting the attempt as failed. Tasks still
  running at a clean shutdown, past `App::shutdown_timeout`, go back in the queue without
  counting the attempt.
- An attempt can be cut off and run again, so make tasks safe to run twice (check whether
  the e-mail was already sent, or pass an idempotency key to the service you call).
- Finished tasks are kept for 7 days, dead ones for 30 days (or until someone deletes
  them).

`App::run_due_tasks()` runs whatever is due, each to its end, and returns how many ran: use
it in tests.

### Once per key

Some work need only be done once however often it is asked for, such as rebuilding a
product's search entry after several quick edits. `queue_unique` queues a task only if none
of that kind with the same key is still waiting or running, and answers `None` otherwise:

```rust
cadmus::tasks::queue_unique(&txn, "reindex", &format!("product:{}", product.id), &product.id)
    .await?;
```

Once the task is done or given up on, the key is free again, so a change after the task
started queues another run. Two servers asking at the same moment queue it once, and a key
already taken leaves your transaction usable. `queue_unique_at` takes a time. The keys are
kept in the table `job_task_key`; retrying a dead task from the admin ignores them.
