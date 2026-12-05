//! Jobs: chores of the project's own that run on a schedule, such as closing expired
//! subscriptions every minute or sending a report every night.
//!
//! Every server that runs jobs looks for due ones every few seconds and claims each in the
//! database before running it, so with several servers each run happens on one of them. A
//! claim is a lease: if the server stops in the middle, another takes the job over once the
//! lease runs out. Each run is recorded, with its error if it failed, and a superuser can
//! see them on the admin's Jobs page and ask for a job to run again at once.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use futures_util::future::BoxFuture;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};

use crate::error::AdminError;

/// How often a server looks for due jobs.
const POLL: Duration = Duration::from_secs(5);
/// How often a server looks for due tasks.
const TASK_POLL: Duration = Duration::from_secs(1);
/// How often finished tasks are cleared away, in looks for tasks.
const PRUNE_EVERY: u32 = 3600;
/// How long a claim outlasts the job's time limit, for the run to be recorded.
const LEASE_GRACE: Duration = Duration::from_secs(60);
/// How many runs of each job are kept.
const KEEP_RUNS: u64 = 100;
/// The longest error message kept with a run.
const ERROR_CHARS: usize = 4000;
/// The longest period a job may have.
const MAX_PERIOD: Duration = Duration::from_secs(366 * 24 * 60 * 60);
/// The longest time limit a job may have.
const MAX_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A run's status, as stored.
pub(crate) const RUNNING: &str = "running";
pub(crate) const SUCCEEDED: &str = "succeeded";
pub(crate) const FAILED: &str = "failed";
pub(crate) const ABANDONED: &str = "abandoned";

type JobFn =
    Arc<dyn Fn(JobContext) -> BoxFuture<'static, Result<(), AdminError>> + Send + Sync + 'static>;

/// A chore that runs on a schedule; add it with [`crate::App::job`].
///
/// ```ignore
/// app.job(
///     Job::every("close_expired", Duration::from_secs(60), |ctx| async move {
///         subscriptions::close_expired(&ctx.db).await?;
///         Ok(())
///     })
///     .about("Close subscriptions whose period ended"),
/// )
/// ```
#[derive(Clone)]
pub struct Job {
    pub(crate) name: String,
    pub(crate) about: String,
    pub(crate) every: Duration,
    pub(crate) timeout: Duration,
    run: JobFn,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("name", &self.name)
            .field("every", &self.every)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Job {
    /// A job called `name` that runs `run` every `period`: a run starts `period` after the
    /// one before it started, or at once if that one took longer. It first runs as soon as
    /// a server that runs jobs starts.
    ///
    /// `name` is what the database, the admin and the `runjob` command know the job by:
    /// letters, digits, `_` and `-`. Renaming a job starts its history afresh. The period is
    /// at most a year.
    pub fn every<F, Fut>(name: &str, period: Duration, run: F) -> Self
    where
        F: Fn(JobContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), AdminError>> + Send + 'static,
    {
        Self {
            name: name.to_owned(),
            about: String::new(),
            every: period,
            timeout: Duration::from_secs(10 * 60),
            run: Arc::new(move |context| Box::pin(run(context))),
        }
    }

    /// What the job does, shown on the admin's Jobs page.
    #[must_use]
    pub fn about(mut self, text: &str) -> Self {
        text.clone_into(&mut self.about);
        self
    }

    /// How long a run may take before it is stopped and counted as failed (default 10
    /// minutes, at most a week). A server that stops in the middle of a run holds the job
    /// for this long, and a minute more, before another server takes it over.
    #[must_use]
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = limit;
        self
    }

    /// Refuses a name the database, URLs and the command line could not carry, and periods
    /// and time limits of zero or beyond what the schedule can count.
    pub(crate) fn check(&self) -> Result<(), AdminError> {
        let valid = !self.name.is_empty()
            && self.name.len() <= 100
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if !valid {
            return Err(AdminError::Config(format!(
                "job `{}`: names use letters, digits, `_` and `-`, at most 100",
                self.name
            )));
        }
        if self.every.is_zero() || self.every > MAX_PERIOD {
            return Err(AdminError::Config(format!(
                "job `{}`: the period must be longer than zero and at most a year",
                self.name
            )));
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(AdminError::Config(format!(
                "job `{}`: the time limit must be longer than zero and at most a week",
                self.name
            )));
        }
        Ok(())
    }
}

/// What a job gets each time it runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobContext {
    /// The database connection.
    pub db: DatabaseConnection,
    /// The job's name.
    pub name: String,
    /// Who asked for this run, if it was not the schedule: a superuser's name, from the
    /// admin's Jobs page, or `command line` for the `runjob` command.
    pub requested_by: Option<String>,
}

/// The `job_schedule` table: when each job runs next, and which server holds it.
pub mod schedule {
    use sea_orm::entity::prelude::*;

    /// The `job_schedule` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("job_schedule")
        }
    }

    /// One job's schedule.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// The job's name.
        #[sea_orm(primary_key, auto_increment = false)]
        pub name: String,
        /// When it is due next.
        pub next_run: DateTimeUtc,
        /// Until when the server in `lease_owner` holds it; `None` when no server does.
        pub lease_until: Option<DateTimeUtc>,
        /// The server running it now.
        pub lease_owner: Option<String>,
        /// The superuser who asked for it to run at once, until a server starts the run.
        pub requested_by: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The `job_run` table: the runs of each job, the latest hundred.
pub mod run {
    use sea_orm::entity::prelude::*;

    /// The `job_run` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("job_run")
        }
    }

    /// One run of a job.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// Primary key.
        #[sea_orm(primary_key)]
        pub id: i32,
        /// The job's name.
        #[sea_orm(indexed)]
        pub job: String,
        /// When it started.
        pub started: DateTimeUtc,
        /// When it ended; `None` while it runs.
        pub finished: Option<DateTimeUtc>,
        /// `running`, `succeeded`, `failed`, or `abandoned` (its server stopped meanwhile).
        pub status: String,
        /// What went wrong, for a run that failed.
        #[sea_orm(column_type = "Text", nullable)]
        pub error: Option<String>,
        /// Who asked for it, if not the schedule.
        pub requested_by: Option<String>,
        /// The server that ran it.
        pub worker: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The project's jobs and the database they are recorded in.
#[derive(Clone)]
pub(crate) struct Jobs {
    pub(crate) db: DatabaseConnection,
    pub(crate) list: Arc<Vec<Job>>,
    /// The kinds of one-off task this server runs.
    pub(crate) tasks: crate::tasks::Tasks,
    /// How many tasks this server runs at once.
    tasks_at_once: usize,
    /// Names this server in the database, as the holder of the jobs it runs.
    worker: Arc<str>,
}

/// A job this server holds, ready to run.
struct Claim {
    job: Job,
    requested_by: Option<String>,
}

/// The runs this server has in progress, by run id, with their jobs.
type InFlight = Arc<Mutex<HashMap<i32, String>>>;

/// `at` without its fraction of a second. Due times are stored so: MySQL rounds a time to
/// the column's whole seconds, which would put a job due now half a second ahead.
fn whole_seconds(at: DateTime<Utc>) -> DateTime<Utc> {
    at.trunc_subsecs(0)
}

impl Jobs {
    pub(crate) fn new(
        db: DatabaseConnection,
        list: Vec<Job>,
        tasks: Vec<crate::tasks::Task>,
        tasks_at_once: usize,
    ) -> Self {
        let host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "server".into());
        let tag: String = rand::random::<[u8; 3]>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let worker: Arc<str> = format!("{host}-{}-{tag}", std::process::id()).into();
        Self {
            tasks: crate::tasks::Tasks {
                db: db.clone(),
                list: Arc::new(tasks),
                worker: Arc::clone(&worker),
            },
            db,
            list: Arc::new(list),
            tasks_at_once,
            worker,
        }
    }

    pub(crate) fn find(&self, name: &str) -> Option<&Job> {
        self.list.iter().find(|job| job.name == name)
    }

    /// Adds a schedule for each job that has none: due at once.
    async fn add_schedules(&self) -> Result<(), AdminError> {
        if self.list.is_empty() {
            return Ok(());
        }
        let known: Vec<String> = schedule::Entity::find()
            .select_only()
            .column(schedule::Column::Name)
            .into_tuple()
            .all(&self.db)
            .await?;
        for job in self.list.iter().filter(|job| !known.contains(&job.name)) {
            let added = schedule::ActiveModel {
                name: Set(job.name.clone()),
                next_run: Set(whole_seconds(crate::clock::now())),
                lease_until: Set(None),
                lease_owner: Set(None),
                requested_by: Set(None),
            }
            .insert(&self.db)
            .await
            .map_err(AdminError::from);
            match added {
                // Another server added it a moment ago.
                Err(error) if !crate::users::is_duplicate(&error) => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// Claims every job that is due, or that someone asked for, and that no server holds.
    async fn claim_due(&self) -> Result<Vec<Claim>, AdminError> {
        self.add_schedules().await?;
        let now = crate::clock::now();
        let rows = schedule::Entity::find().all(&self.db).await?;
        let mut claims = Vec::new();
        for row in rows {
            let Some(job) = self.find(&row.name) else {
                continue;
            };
            let due = row.next_run <= now || row.requested_by.is_some();
            let free = row.lease_until.is_none_or(|until| until < now);
            if !(due && free) {
                continue;
            }
            let due = Condition::any()
                .add(schedule::Column::NextRun.lte(now))
                .add(schedule::Column::RequestedBy.is_not_null());
            if self.claim(job, now, Some(due)).await? {
                claims.push(Claim {
                    job: job.clone(),
                    requested_by: row.requested_by,
                });
            }
        }
        Ok(claims)
    }

    /// Takes `job` for this server if no server holds it (and, with `due`, if that holds
    /// too), and records its runs that were cut off as abandoned. One conditional update, so
    /// two servers cannot both take it.
    async fn claim(
        &self,
        job: &Job,
        now: DateTime<Utc>,
        due: Option<Condition>,
    ) -> Result<bool, AdminError> {
        let lease =
            chrono::Duration::from_std(job.timeout + LEASE_GRACE).unwrap_or(chrono::Duration::MAX);
        let mut update = schedule::Entity::update_many()
            .col_expr(
                schedule::Column::LeaseOwner,
                Expr::value(self.worker.to_string()),
            )
            .col_expr(
                schedule::Column::LeaseUntil,
                Expr::value(now.checked_add_signed(lease).unwrap_or(now)),
            )
            .col_expr(schedule::Column::RequestedBy, Expr::value(None::<String>))
            .filter(schedule::Column::Name.eq(&job.name))
            .filter(
                Condition::any()
                    .add(schedule::Column::LeaseUntil.is_null())
                    .add(schedule::Column::LeaseUntil.lt(now)),
            );
        if let Some(due) = due {
            update = update.filter(due);
        }
        if update.exec(&self.db).await?.rows_affected != 1 {
            return Ok(false);
        }
        // Whatever still says it runs was cut off: its server let the lease run out.
        let abandoned = run::Entity::update_many()
            .col_expr(run::Column::Status, Expr::value(ABANDONED))
            .col_expr(run::Column::Finished, Expr::value(now))
            .filter(run::Column::Job.eq(&job.name))
            .filter(run::Column::Status.eq(RUNNING))
            .exec(&self.db)
            .await?;
        if abandoned.rows_affected > 0 {
            tracing::warn!(job = %job.name, "a run of the job was cut off: its server stopped");
        }
        Ok(true)
    }

    /// Runs a job this server claimed, records how it went and when it is due next, and
    /// gives it back.
    async fn execute(&self, claim: Claim, in_flight: Option<&InFlight>) -> Result<(), AdminError> {
        let Claim { job, requested_by } = claim;
        let started = crate::clock::now();
        let record = run::ActiveModel {
            job: Set(job.name.clone()),
            started: Set(started),
            finished: Set(None),
            status: Set(RUNNING.into()),
            error: Set(None),
            requested_by: Set(requested_by.clone()),
            worker: Set(self.worker.to_string()),
            ..Default::default()
        }
        .insert(&self.db)
        .await;
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                self.release(&job, None).await?;
                return Err(error.into());
            }
        };
        if let Some(in_flight) = in_flight {
            lock(in_flight).insert(record.id, job.name.clone());
        }
        tracing::info!(job = %job.name, run = record.id, requested_by = ?requested_by, "job started");
        let context = JobContext {
            db: self.db.clone(),
            name: job.name.clone(),
            requested_by,
        };
        // On a task of its own, so that a panic is caught and the time limit can stop it.
        let mut task = Stopping(tokio::spawn((job.run)(context)));
        let error = match tokio::time::timeout(job.timeout, &mut task).await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(error))) => Some(error.to_string()),
            Ok(Err(join)) if join.is_panic() => Some(format!("panicked: {}", panic_text(join))),
            Ok(Err(_)) => Some("cancelled".to_owned()),
            Err(_) => {
                task.0.abort();
                Some(format!(
                    "took longer than its time limit ({}) and was stopped",
                    humantime(job.timeout)
                ))
            }
        };
        let finished = crate::clock::now();
        let millis = (finished - started).num_milliseconds();
        crate::metrics::job_ran(&job.name, error.is_none(), millis as f64 / 1000.0);
        match &error {
            None => tracing::info!(job = %job.name, run = record.id, millis, "job succeeded"),
            Some(error) => {
                tracing::error!(job = %job.name, run = record.id, millis, %error, "job failed");
            }
        }
        let mut done: run::ActiveModel = record.clone().into();
        done.finished = Set(Some(finished));
        done.status = Set(if error.is_some() { FAILED } else { SUCCEEDED }.into());
        done.error = Set(error.map(|e| e.chars().take(ERROR_CHARS).collect()));
        let saved = done.update(&self.db).await;
        if let Some(in_flight) = in_flight {
            lock(in_flight).remove(&record.id);
        }
        let next = chrono::Duration::from_std(job.every)
            .ok()
            .and_then(|every| started.checked_add_signed(every))
            .unwrap_or(finished)
            .max(finished);
        self.release(&job, Some(next)).await?;
        saved?;
        self.prune(&job.name).await
    }

    /// Gives `job` back, due at `next` (or when it was due before), to the second.
    async fn release(&self, job: &Job, next: Option<DateTime<Utc>>) -> Result<(), AdminError> {
        let mut update = schedule::Entity::update_many()
            .col_expr(schedule::Column::LeaseOwner, Expr::value(None::<String>))
            .col_expr(
                schedule::Column::LeaseUntil,
                Expr::value(None::<DateTime<Utc>>),
            );
        if let Some(next) = next {
            update = update.col_expr(schedule::Column::NextRun, Expr::value(whole_seconds(next)));
        }
        update
            .filter(schedule::Column::Name.eq(&job.name))
            .filter(schedule::Column::LeaseOwner.eq(self.worker.to_string()))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Deletes all but the latest runs of a job.
    async fn prune(&self, name: &str) -> Result<(), AdminError> {
        let oldest_kept: Option<i32> = run::Entity::find()
            .select_only()
            .column(run::Column::Id)
            .filter(run::Column::Job.eq(name))
            .order_by_desc(run::Column::Id)
            .offset(KEEP_RUNS - 1)
            .into_tuple()
            .one(&self.db)
            .await?;
        if let Some(id) = oldest_kept {
            run::Entity::delete_many()
                .filter(run::Column::Job.eq(name))
                .filter(run::Column::Id.lt(id))
                .exec(&self.db)
                .await?;
        }
        Ok(())
    }

    /// Runs the jobs that are due now, each to its end, and returns their names: one look
    /// of the scheduler, for tests and for running jobs from an outside scheduler.
    pub(crate) async fn run_due(&self) -> Result<Vec<String>, AdminError> {
        crate::clock::sync(&self.db).await;
        let claims = self.claim_due().await?;
        let names = claims.iter().map(|c| c.job.name.clone()).collect();
        let runs = claims.into_iter().map(|claim| self.execute(claim, None));
        for outcome in futures_util::future::join_all(runs).await {
            outcome?;
        }
        Ok(names)
    }

    /// Runs `name` now, whatever its schedule, unless a server is running it; the next
    /// scheduled run is a period after this one. A failure of the job itself is an error too.
    pub(crate) async fn run_now(&self, name: &str, requested_by: &str) -> Result<(), AdminError> {
        let job = self
            .find(name)
            .ok_or_else(|| AdminError::NotFound(format!("job `{name}`")))?
            .clone();
        self.add_schedules().await?;
        if !self.claim(&job, crate::clock::now(), None).await? {
            return Err(AdminError::Conflict(format!(
                "job `{name}` is running on another server"
            )));
        }
        self.execute(
            Claim {
                job: job.clone(),
                requested_by: Some(requested_by.to_owned()),
            },
            None,
        )
        .await?;
        let last = run::Entity::find()
            .filter(run::Column::Job.eq(name))
            .order_by_desc(run::Column::Id)
            .one(&self.db)
            .await?;
        match last {
            Some(run) if run.status == FAILED => Err(AdminError::custom(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "job_failed",
                run.error.unwrap_or_default(),
            )),
            _ => Ok(()),
        }
    }

    /// Asks for `name` to run as soon as a server that runs jobs looks.
    pub(crate) async fn request(&self, name: &str, by: &str) -> Result<(), AdminError> {
        if self.find(name).is_none() {
            return Err(AdminError::NotFound(format!("job `{name}`")));
        }
        self.add_schedules().await?;
        schedule::Entity::update_many()
            .col_expr(schedule::Column::RequestedBy, Expr::value(by))
            .filter(schedule::Column::Name.eq(name))
            .exec(&self.db)
            .await?;
        tracing::info!(job = %name, requested_by = %by, "job asked to run now");
        Ok(())
    }

    /// Looks for due jobs every few seconds and runs them, until `shutdown` finishes; then
    /// waits for the runs in progress for at most `deadline`, and records those still
    /// running as abandoned, to run again soon.
    pub(crate) async fn run_until(
        self,
        shutdown: impl Future<Output = ()>,
        deadline: Option<Duration>,
    ) {
        let mut shutdown = std::pin::pin!(shutdown);
        let in_flight: InFlight = Arc::default();
        let tasks_in_flight: Arc<Mutex<std::collections::HashSet<i64>>> = Arc::default();
        let mut tasks = tokio::task::JoinSet::new();
        tracing::info!(
            jobs = self.list.len(),
            tasks = self.tasks.list.len(),
            worker = %self.worker,
            "running jobs"
        );
        let mut looks: u32 = 0;
        let mut jobs_looked: Option<tokio::time::Instant> = None;
        loop {
            looks = looks.wrapping_add(1);
            crate::clock::sync(&self.db).await;
            let free = self.tasks_at_once.saturating_sub(
                tasks_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            );
            match self.tasks.claim(free as u64).await {
                Ok(claimed) => {
                    for claimed in claimed {
                        let runner = self.tasks.clone();
                        let in_flight = Arc::clone(&tasks_in_flight);
                        let id = claimed.id();
                        in_flight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(id);
                        tasks.spawn(async move {
                            if let Err(error) = runner.execute(claimed).await {
                                tracing::error!(id, %error, "could not record a task's attempt");
                            }
                            in_flight
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&id);
                        });
                    }
                }
                Err(error) => tracing::error!(%error, "could not look for due tasks"),
            }
            if looks % PRUNE_EVERY == 1
                && !self.tasks.list.is_empty()
                && let Err(error) = self.tasks.prune().await
            {
                tracing::warn!(%error, "could not clear away finished tasks");
            }
            let jobs_due = jobs_looked.is_none_or(|at| at.elapsed() >= POLL);
            if !jobs_due || self.list.is_empty() {
                while tasks.try_join_next().is_some() {}
                tokio::select! {
                    () = tokio::time::sleep(TASK_POLL) => {}
                    () = &mut shutdown => break,
                }
                continue;
            }
            jobs_looked = Some(tokio::time::Instant::now());
            match self.claim_due().await {
                Ok(claims) => {
                    for claim in claims {
                        let jobs = self.clone();
                        let in_flight = Arc::clone(&in_flight);
                        tasks.spawn(async move {
                            let name = claim.job.name.clone();
                            if let Err(error) = jobs.execute(claim, Some(&in_flight)).await {
                                tracing::error!(job = %name, %error, "could not record a job's run");
                            }
                        });
                    }
                }
                Err(error) => tracing::error!(%error, "could not look for due jobs"),
            }
            // Forget the tasks that ended.
            while tasks.try_join_next().is_some() {}
            tokio::select! {
                () = tokio::time::sleep(TASK_POLL) => {}
                () = &mut shutdown => break,
            }
        }
        let all_done = async { while tasks.join_next().await.is_some() {} };
        let finished = match deadline {
            Some(deadline) => tokio::time::timeout(deadline, all_done).await.is_ok(),
            None => {
                all_done.await;
                true
            }
        };
        if finished {
            return;
        }
        tasks.abort_all();
        // Each stops at once, and the work it spawned with it (see `Stopping`), before the
        // tasks and jobs are handed on.
        while tasks.join_next().await.is_some() {}
        let cut_tasks: Vec<i64> = tasks_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .collect();
        self.tasks.give_back(cut_tasks).await;
        let cut: Vec<(i32, String)> = lock(&in_flight).drain().collect();
        tracing::warn!(
            runs = cut.len(),
            "jobs still running at the shutdown deadline: stopped"
        );
        for (id, name) in cut {
            let _ = run::Entity::update_many()
                .col_expr(run::Column::Status, Expr::value(ABANDONED))
                .col_expr(run::Column::Finished, Expr::value(crate::clock::now()))
                .filter(run::Column::Id.eq(id))
                .exec(&self.db)
                .await;
            if let Some(job) = self.find(&name) {
                // Due at once, for the next server to look.
                let _ = self.release(job, Some(crate::clock::now())).await;
            }
        }
    }
}

/// A task spawned to run a job or a task, stopped when this handle is dropped: when what
/// awaits it is itself stopped (at the shutdown deadline), the work stops with it rather than
/// carrying on unseen while the job or task is handed to another server.
pub(crate) struct Stopping<T>(pub(crate) tokio::task::JoinHandle<T>);

impl<T> Drop for Stopping<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> std::future::Future for Stopping<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.get_mut().0).poll(cx)
    }
}

fn lock(in_flight: &InFlight) -> std::sync::MutexGuard<'_, HashMap<i32, String>> {
    in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn panic_text(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".into())
}

/// `90s` -> `1m 30s`, for people.
pub(crate) fn humantime(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (days, hours, minutes, seconds) = (
        secs / 86_400,
        secs % 86_400 / 3600,
        secs % 3600 / 60,
        secs % 60,
    );
    let parts: Vec<String> = [(days, "d"), (hours, "h"), (minutes, "m"), (seconds, "s")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if parts.is_empty() {
        format!("{}ms", duration.as_millis())
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_stops_with_whatever_was_waiting_for_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&finished);
        let outer = tokio::spawn(async move {
            let inner = Stopping(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                done.store(true, Ordering::SeqCst);
            }));
            let _ = inner.await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // As at the shutdown deadline: what ran the task is stopped.
        outer.abort();
        let _ = outer.await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !finished.load(Ordering::SeqCst),
            "the work carried on unseen"
        );
    }

    async fn database() -> DatabaseConnection {
        let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = sea_orm::Database::connect(options).await.unwrap();
        db.get_schema_builder()
            .register(schedule::Entity)
            .register(run::Entity)
            .register(crate::tasks::task::Entity)
            .sync(&db)
            .await
            .unwrap();
        db
    }

    #[tokio::test]
    async fn a_server_runs_due_jobs_until_it_stops_and_gives_back_what_it_cut_off() {
        let db = database().await;
        let quick = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = Arc::clone(&quick);
        let jobs = Jobs::new(
            db.clone(),
            vec![
                Job::every("quick", Duration::from_secs(3600), move |_| {
                    let count = Arc::clone(&count);
                    async move {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                }),
                Job::every("slow", Duration::from_secs(3600), |_| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(())
                }),
            ],
            Vec::new(),
            8,
        );
        let stop = tokio::time::sleep(Duration::from_millis(300));
        jobs.clone()
            .run_until(stop, Some(Duration::from_millis(100)))
            .await;

        assert_eq!(quick.load(std::sync::atomic::Ordering::SeqCst), 1);
        let slow = run::Entity::find()
            .filter(run::Column::Job.eq("slow"))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(slow.len(), 1);
        assert_eq!(slow[0].status, ABANDONED);
        let row = schedule::Entity::find_by_id("slow".to_owned())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.lease_owner.is_none() && row.lease_until.is_none());
        assert!(row.next_run <= Utc::now(), "due again at once");
    }

    #[tokio::test]
    async fn a_server_runs_queued_tasks_and_gives_back_those_it_cut_off() {
        use crate::tasks::{Task, task};
        let db = database().await;
        let quick = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = Arc::clone(&quick);
        let jobs = Jobs::new(
            db.clone(),
            Vec::new(),
            vec![
                Task::new("quick", move |_| {
                    let count = Arc::clone(&count);
                    async move {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                }),
                Task::new("slow", |_| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(())
                }),
            ],
            8,
        );
        for _ in 0..3 {
            crate::tasks::queue(&db, "quick", &()).await.unwrap();
        }
        let slow = crate::tasks::queue(&db, "slow", &()).await.unwrap();
        let stop = tokio::time::sleep(Duration::from_millis(300));
        jobs.clone()
            .run_until(stop, Some(Duration::from_millis(100)))
            .await;

        assert_eq!(quick.load(std::sync::atomic::Ordering::SeqCst), 3);
        let slow = task::Entity::find_by_id(slow)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        // Back in the queue, its attempt not counted.
        assert_eq!((slow.status.as_str(), slow.attempts), ("queued", 0));
        assert!(slow.lease_until.is_none());
    }

    #[test]
    fn durations_read_as_people_write_them() {
        assert_eq!(humantime(Duration::from_secs(60)), "1m");
        assert_eq!(humantime(Duration::from_secs(90)), "1m 30s");
        assert_eq!(humantime(Duration::from_secs(86_400 + 3600)), "1d 1h");
        assert_eq!(humantime(Duration::from_millis(250)), "250ms");
    }

    #[test]
    fn names_and_periods_are_checked() {
        let job = |name: &str, every: u64| {
            Job::every(name, Duration::from_secs(every), |_| async { Ok(()) })
        };
        assert!(job("close_expired-2", 60).check().is_ok());
        assert!(job("", 60).check().is_err());
        assert!(job("a b", 60).check().is_err());
        assert!(job("a/b", 60).check().is_err());
        assert!(job("ok", 0).check().is_err());
        assert!(job("ok", 366 * 86_400).check().is_ok());
        assert!(job("ok", 367 * 86_400).check().is_err());
        assert!(job("ok", 60).timeout(Duration::MAX).check().is_err());
        assert!(job("ok", 60).timeout(Duration::ZERO).check().is_err());
    }
}
