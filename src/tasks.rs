//! Tasks: one-off work done in the background, such as sending a welcome e-mail after a
//! sign-up, queued with [`queue`] and run by the servers that run jobs.
//!
//! A task is a row in the `job_task` table: the kind of task (registered with
//! [`crate::App::task`]), its payload as JSON, and when it is due. Servers claim due tasks
//! with a lease, as they do jobs, so each attempt runs on one server. A task that fails is
//! tried again later, waiting longer each time; one that has used up its attempts is kept
//! as `dead`, with its last error, until a superuser retries or deletes it on the admin's
//! Tasks page.
//!
//! Queue a task on the transaction of the change it follows, and it is queued only if the
//! change is saved.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use futures_util::future::BoxFuture;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionSession, TransactionTrait,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::AdminError;

/// A task's status, as stored.
pub(crate) const QUEUED: &str = "queued";
pub(crate) const RUNNING: &str = "running";
pub(crate) const DONE: &str = "done";
pub(crate) const DEAD: &str = "dead";

/// How long a claim outlasts the task's time limit.
const LEASE_GRACE: Duration = Duration::from_secs(60);
/// The longest error message kept with a task.
const ERROR_CHARS: usize = 4000;
/// How long finished tasks are kept.
pub(crate) const KEEP_DONE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long tasks that gave up are kept, to look at and run again from the admin.
pub(crate) const KEEP_DEAD: Duration = Duration::from_secs(30 * 24 * 60 * 60);

type TaskFn =
    Arc<dyn Fn(TaskContext) -> BoxFuture<'static, Result<(), AdminError>> + Send + Sync + 'static>;
type RetryIf = Arc<dyn Fn(&AdminError) -> bool + Send + Sync + 'static>;

/// A kind of one-off task; register it with [`crate::App::task`], and queue work for it with
/// [`queue`].
///
/// ```ignore
/// #[derive(Serialize, Deserialize)]
/// struct Welcome { user_id: i32 }
///
/// app.task(
///     Task::new("send_welcome", |ctx| async move {
///         let Welcome { user_id } = ctx.payload()?;
///         mailer::welcome(&ctx.db, user_id).await
///     })
///     .attempts(5),
/// );
///
/// // Anywhere, on a transaction or on the database:
/// cadmus::tasks::queue(&txn, "send_welcome", &Welcome { user_id: 7 }).await?;
/// ```
#[derive(Clone)]
pub struct Task {
    pub(crate) name: String,
    pub(crate) attempts: u32,
    pub(crate) wait: Duration,
    pub(crate) max_wait: Duration,
    pub(crate) timeout: Duration,
    retry_if: Option<RetryIf>,
    run: TaskFn,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("name", &self.name)
            .field("attempts", &self.attempts)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Task {
    /// A kind of task called `name`, done by `run`. By default a task is tried 5 times,
    /// waiting 10 seconds before the second attempt and twice as long before each next one
    /// (at most an hour), and an attempt may take 10 minutes.
    ///
    /// `name` is what queued tasks are stored under: letters, digits, `_` and `-`. Tasks
    /// queued under a name no server knows wait until one does.
    pub fn new<F, Fut>(name: &str, run: F) -> Self
    where
        F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), AdminError>> + Send + 'static,
    {
        Self {
            name: name.to_owned(),
            attempts: 5,
            wait: Duration::from_secs(10),
            max_wait: Duration::from_secs(60 * 60),
            timeout: Duration::from_secs(10 * 60),
            retry_if: None,
            run: Arc::new(move |context| Box::pin(run(context))),
        }
    }

    /// How many times a task is tried before it is kept as dead (default 5; at least 1).
    #[must_use]
    pub fn attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    /// How long to wait before the second attempt (default 10 seconds); each next wait is
    /// twice as long, up to `max` (default an hour). Each wait is shortened by a random part
    /// of up to half, so that tasks that failed together do not all come back together.
    #[must_use]
    pub fn wait(mut self, first: Duration, max: Duration) -> Self {
        self.wait = first;
        self.max_wait = max;
        self
    }

    /// How long an attempt may take before it is stopped and counted as failed (default 10
    /// minutes, at most a day).
    #[must_use]
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = limit;
        self
    }

    /// Which errors are worth another attempt (default: all). A task whose error this says
    /// `false` to is kept as dead at once.
    ///
    /// ```ignore
    /// Task::new("charge", charge).retry_if(|error| !matches!(error, AdminError::BadInput { .. }))
    /// ```
    #[must_use]
    pub fn retry_if(mut self, retry: impl Fn(&AdminError) -> bool + Send + Sync + 'static) -> Self {
        self.retry_if = Some(Arc::new(retry));
        self
    }

    pub(crate) fn check(&self) -> Result<(), AdminError> {
        let valid = !self.name.is_empty()
            && self.name.len() <= 100
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        if !valid {
            return Err(AdminError::Config(format!(
                "task `{}`: names use letters, digits, `_` and `-`, at most 100",
                self.name
            )));
        }
        if self.attempts == 0 {
            return Err(AdminError::Config(format!(
                "task `{}`: it needs at least one attempt",
                self.name
            )));
        }
        if self.timeout.is_zero() || self.timeout > Duration::from_secs(24 * 60 * 60) {
            return Err(AdminError::Config(format!(
                "task `{}`: the time limit must be longer than zero and at most a day",
                self.name
            )));
        }
        Ok(())
    }

    /// The wait before attempt `next` (2 or more), before the random part.
    pub(crate) fn wait_before(&self, next: u32) -> Duration {
        let doublings = next.saturating_sub(2).min(30);
        self.wait
            .checked_mul(1 << doublings)
            .unwrap_or(self.max_wait)
            .min(self.max_wait)
    }

    fn worth_retrying(&self, error: &AdminError) -> bool {
        self.retry_if.as_ref().is_none_or(|retry| retry(error))
    }
}

/// What a task gets when it runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TaskContext {
    /// The database connection.
    pub db: sea_orm::DatabaseConnection,
    /// The task's id in the `job_task` table.
    pub id: i64,
    /// The kind of task.
    pub name: String,
    /// Which attempt this is: 1 the first time.
    pub attempt: u32,
    payload: String,
}

impl TaskContext {
    /// The payload it was queued with.
    ///
    /// # Errors
    /// [`AdminError::Config`] if it does not read as a `T`; the task then fails.
    pub fn payload<T: DeserializeOwned>(&self) -> Result<T, AdminError> {
        serde_json::from_str(&self.payload).map_err(|error| {
            AdminError::Config(format!(
                "task `{}`: its payload does not read: {error}",
                self.name
            ))
        })
    }
}

/// The `job_task` table: the queued, running, finished and dead tasks.
pub mod task {
    use sea_orm::entity::prelude::*;

    /// The `job_task` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("job_task")
        }
    }

    /// One task.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// Primary key; later tasks have larger ones.
        #[sea_orm(primary_key)]
        pub id: i64,
        /// The kind of task.
        pub task: String,
        /// What it was queued with, as JSON.
        #[sea_orm(column_type = "Text")]
        pub payload: String,
        /// `queued` (also while it waits for another attempt), `running`, `done` or `dead`.
        pub status: String,
        /// How many attempts have been made.
        pub attempts: i32,
        /// When it is due.
        #[sea_orm(indexed)]
        pub run_at: DateTimeUtc,
        /// Until when the server in `worker` holds it.
        pub lease_until: Option<DateTimeUtc>,
        /// The server running it, or that ran it last.
        pub worker: Option<String>,
        /// What went wrong the last time.
        #[sea_orm(column_type = "Text", nullable)]
        pub error: Option<String>,
        /// When it was queued.
        pub created: DateTimeUtc,
        /// When it was done, or given up on.
        pub finished: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Queues a task of kind `name` with `payload`, due now, on `db`: the database, or a
/// transaction of yours, so that it is queued only if your change is saved. Returns its id.
///
/// # Errors
/// [`AdminError::Db`] if it cannot be written, as when `migrate` has not added the
/// `job_task` table (it does once the app has a task); [`AdminError::Config`] if the
/// payload does not turn into JSON.
pub async fn queue<C, T>(db: &C, name: &str, payload: &T) -> Result<i64, AdminError>
where
    C: ConnectionTrait,
    T: Serialize + ?Sized,
{
    // Not read again here: this may be the caller's transaction, which a failed read
    // would spoil. Due times follow the last reading, or this server's clock.
    queue_at(db, name, payload, crate::clock::now()).await
}

/// Like [`queue`], due at `at` rather than now.
///
/// # Errors
/// As [`queue`].
pub async fn queue_at<C, T>(
    db: &C,
    name: &str,
    payload: &T,
    at: DateTime<Utc>,
) -> Result<i64, AdminError>
where
    C: ConnectionTrait,
    T: Serialize + ?Sized,
{
    let payload = serde_json::to_string(payload)
        .map_err(|error| AdminError::Config(format!("task `{name}`: payload: {error}")))?;
    let saved = task::ActiveModel {
        task: Set(name.to_owned()),
        payload: Set(payload),
        status: Set(QUEUED.into()),
        attempts: Set(0),
        // To the second: MySQL would round a fraction up, into the future.
        run_at: Set(at.trunc_subsecs(0)),
        lease_until: Set(None),
        worker: Set(None),
        error: Set(None),
        created: Set(crate::clock::now()),
        finished: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(saved.id)
}

/// The `job_task_key` table: which task holds each key given to [`queue_unique`], while it
/// is queued or running. A row whose task has since finished is stale, and the next
/// [`queue_unique`] with its key replaces it.
pub(crate) mod task_key {
    use sea_orm::entity::prelude::*;

    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("job_task_key")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// A digest of the task's kind and the key, so that any key fits.
        #[sea_orm(primary_key, auto_increment = false)]
        pub slot: String,
        pub task_id: i64,
        pub created: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Queues a task of kind `name` with `payload`, due now, unless one of that kind queued with
/// the same `key` is still waiting or running: then nothing is queued, and the answer is
/// `None`. For work that once is enough, however often it is asked for, such as rebuilding
/// one product's search entry after each of several quick edits:
///
/// ```ignore
/// cadmus::tasks::queue_unique(&txn, "reindex", &format!("product:{id}"), &id).await?;
/// ```
///
/// Once the task is done or given up on, the key is free again. `db` may be a transaction
/// of yours, as with [`queue`]; a refusal does not spoil it. Two servers queuing the same
/// key at the same moment queue it once. Retrying a dead task from the admin ignores keys.
///
/// # Errors
/// As [`queue`]; also [`AdminError::Db`] when `migrate` has not added the `job_task_key`
/// table (migration `jobs.0004_task_keys`).
pub async fn queue_unique<C, T>(
    db: &C,
    name: &str,
    key: &str,
    payload: &T,
) -> Result<Option<i64>, AdminError>
where
    C: ConnectionTrait + TransactionTrait,
    T: Serialize + ?Sized,
{
    queue_unique_at(db, name, key, payload, crate::clock::now()).await
}

/// Like [`queue_unique`], due at `at` rather than now.
///
/// # Errors
/// As [`queue_unique`].
pub async fn queue_unique_at<C, T>(
    db: &C,
    name: &str,
    key: &str,
    payload: &T,
    at: DateTime<Utc>,
) -> Result<Option<i64>, AdminError>
where
    C: ConnectionTrait + TransactionTrait,
    T: Serialize + ?Sized,
{
    use sha2::Digest as _;
    let slot: String = sha2::Sha256::digest(format!("{name}\0{key}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // A savepoint inside a transaction of the caller's: a key already taken, which the
    // database refuses, rolls back to here and leaves the rest of it usable.
    let txn = db.begin().await?;
    let queued = async {
        if let Some(held) = task_key::Entity::find_by_id(slot.clone()).one(&txn).await? {
            let waiting = task::Entity::find_by_id(held.task_id)
                .filter(task::Column::Status.is_in([QUEUED, RUNNING]))
                .one(&txn)
                .await?
                .is_some();
            if waiting {
                return Ok(None);
            }
            task_key::Entity::delete_many()
                .filter(task_key::Column::Slot.eq(slot.as_str()))
                .filter(task_key::Column::TaskId.eq(held.task_id))
                .exec(&txn)
                .await?;
        }
        let id = queue_at(&txn, name, payload, at).await?;
        task_key::Entity::insert(task_key::ActiveModel {
            slot: Set(slot.clone()),
            task_id: Set(id),
            created: Set(crate::clock::now()),
        })
        .exec_without_returning(&txn)
        .await?;
        Ok::<_, AdminError>(Some(id))
    }
    .await;
    match queued {
        Ok(queued) => {
            txn.commit().await?;
            Ok(queued)
        }
        // Another server took the key a moment ago.
        Err(AdminError::Db(error))
            if matches!(
                error.sql_err(),
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
            ) =>
        {
            txn.rollback().await?;
            Ok(None)
        }
        Err(error) => {
            if let Err(rollback) = txn.rollback().await {
                tracing::warn!(%rollback, "could not roll back a task that was not queued");
            }
            Err(error)
        }
    }
}

/// The project's kinds of task, and the server's name, for running them.
#[derive(Clone)]
pub(crate) struct Tasks {
    pub(crate) db: sea_orm::DatabaseConnection,
    pub(crate) list: Arc<Vec<Task>>,
    pub(crate) worker: Arc<str>,
}

/// A task this server holds.
pub(crate) struct Claimed {
    task: Task,
    row: task::Model,
}

impl Claimed {
    pub(crate) fn id(&self) -> i64 {
        self.row.id
    }
}

fn lease(task: &Task, now: DateTime<Utc>) -> DateTime<Utc> {
    let lease =
        chrono::Duration::from_std(task.timeout + LEASE_GRACE).unwrap_or(chrono::Duration::days(1));
    now.checked_add_signed(lease).unwrap_or(now)
}

fn shortened(error: &str) -> String {
    error.chars().take(ERROR_CHARS).collect()
}

impl Tasks {
    pub(crate) fn find(&self, name: &str) -> Option<&Task> {
        self.list.iter().find(|task| task.name == name)
    }

    fn names(&self) -> Vec<String> {
        self.list.iter().map(|task| task.name.clone()).collect()
    }

    /// Claims up to `limit` due tasks this server knows. Tasks whose server stopped in the
    /// middle (their lease ran out) count as a failed attempt first.
    pub(crate) async fn claim(&self, limit: u64) -> Result<Vec<Claimed>, AdminError> {
        if limit == 0 || self.list.is_empty() {
            return Ok(Vec::new());
        }
        let now = crate::clock::now();
        self.recover(now).await?;
        let due = task::Entity::find()
            .filter(task::Column::Status.eq(QUEUED))
            .filter(task::Column::RunAt.lte(now))
            .filter(task::Column::Task.is_in(self.names()))
            .order_by_asc(task::Column::RunAt)
            .order_by_asc(task::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await?;
        let mut claimed = Vec::new();
        for row in due {
            let Some(task) = self.find(&row.task) else {
                continue;
            };
            let taken = task::Entity::update_many()
                .col_expr(task::Column::Status, Expr::value(RUNNING))
                .col_expr(task::Column::Worker, Expr::value(self.worker.to_string()))
                .col_expr(task::Column::LeaseUntil, Expr::value(lease(task, now)))
                .filter(task::Column::Id.eq(row.id))
                .filter(task::Column::Status.eq(QUEUED))
                .exec(&self.db)
                .await?;
            if taken.rows_affected == 1 {
                claimed.push(Claimed {
                    task: task.clone(),
                    row,
                });
            }
        }
        Ok(claimed)
    }

    /// Counts the tasks whose server stopped while running them as failed attempts.
    async fn recover(&self, now: DateTime<Utc>) -> Result<(), AdminError> {
        let cut_off = task::Entity::find()
            .filter(task::Column::Status.eq(RUNNING))
            .filter(task::Column::LeaseUntil.lt(now))
            .filter(task::Column::Task.is_in(self.names()))
            .all(&self.db)
            .await?;
        for row in cut_off {
            let Some(task) = self.find(&row.task) else {
                continue;
            };
            tracing::warn!(task = %row.task, id = row.id, "a task was cut off: its server stopped");
            let attempt = u32::try_from(row.attempts).unwrap_or(0) + 1;
            self.failed(
                task,
                &row,
                attempt,
                "its server stopped while running it",
                true,
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// Runs a claimed task and records how it went.
    pub(crate) async fn execute(&self, claimed: Claimed) -> Result<(), AdminError> {
        let Claimed { task, row } = claimed;
        let attempt = u32::try_from(row.attempts).unwrap_or(0) + 1;
        let context = TaskContext {
            db: self.db.clone(),
            id: row.id,
            name: task.name.clone(),
            attempt,
            payload: row.payload.clone(),
        };
        tracing::info!(task = %task.name, id = row.id, attempt, "task started");
        let started = std::time::Instant::now();
        let mut running = crate::jobs::Stopping(tokio::spawn((task.run)(context)));
        let outcome: Result<(), (String, bool)> =
            match tokio::time::timeout(task.timeout, &mut running).await {
                Ok(Ok(Ok(()))) => Ok(()),
                Ok(Ok(Err(error))) => Err((error.to_string(), task.worth_retrying(&error))),
                Ok(Err(join)) if join.is_panic() => {
                    Err((format!("panicked: {}", crate::jobs::panic_text(join)), true))
                }
                Ok(Err(_)) => Err(("cancelled".to_owned(), true)),
                Err(_) => {
                    running.0.abort();
                    Err((
                        format!(
                            "took longer than its time limit ({}) and was stopped",
                            crate::jobs::humantime(task.timeout)
                        ),
                        true,
                    ))
                }
            };
        let millis = started.elapsed().as_millis();
        match outcome {
            Ok(()) => {
                tracing::info!(task = %task.name, id = row.id, attempt, millis, "task done");
                task::Entity::update_many()
                    .col_expr(task::Column::Status, Expr::value(DONE))
                    .col_expr(task::Column::Attempts, Expr::value(attempt as i32))
                    .col_expr(task::Column::LeaseUntil, Expr::value(None::<DateTime<Utc>>))
                    .col_expr(task::Column::Error, Expr::value(None::<String>))
                    .col_expr(task::Column::Finished, Expr::value(crate::clock::now()))
                    .filter(task::Column::Id.eq(row.id))
                    .filter(task::Column::Worker.eq(self.worker.to_string()))
                    .exec(&self.db)
                    .await?;
                Ok(())
            }
            Err((error, retry)) => {
                tracing::error!(task = %task.name, id = row.id, attempt, millis, %error, "task failed");
                self.failed(&task, &row, attempt, &error, retry, false)
                    .await
            }
        }
    }

    /// Records a failed attempt: due again after a wait, or dead if it has used up its
    /// attempts or is not worth retrying. `cut_off` is for a task whose lease ran out.
    async fn failed(
        &self,
        task: &Task,
        row: &task::Model,
        attempt: u32,
        error: &str,
        retry: bool,
        cut_off: bool,
    ) -> Result<(), AdminError> {
        let now = crate::clock::now();
        let dead = !retry || attempt >= task.attempts;
        let mut update = task::Entity::update_many()
            .col_expr(task::Column::Attempts, Expr::value(attempt as i32))
            .col_expr(task::Column::LeaseUntil, Expr::value(None::<DateTime<Utc>>))
            .col_expr(task::Column::Error, Expr::value(shortened(error)));
        if dead {
            tracing::error!(task = %task.name, id = row.id, attempts = attempt, "task gave up on: kept as dead");
            update = update
                .col_expr(task::Column::Status, Expr::value(DEAD))
                .col_expr(task::Column::Finished, Expr::value(now));
        } else {
            let wait = task.wait_before(attempt + 1);
            // Up to half shorter, at random.
            let wait = wait.mul_f64(1.0 - rand::random::<f64>() / 2.0);
            let next = now
                .checked_add_signed(chrono::Duration::from_std(wait).unwrap_or_default())
                .unwrap_or(now);
            update = update
                .col_expr(task::Column::Status, Expr::value(QUEUED))
                .col_expr(task::Column::RunAt, Expr::value(next.trunc_subsecs(0)));
        }
        let mut update = update
            .filter(task::Column::Id.eq(row.id))
            .filter(task::Column::Status.eq(RUNNING));
        update = if cut_off {
            update.filter(task::Column::LeaseUntil.lt(now))
        } else {
            update.filter(task::Column::Worker.eq(self.worker.to_string()))
        };
        update.exec(&self.db).await?;
        Ok(())
    }

    /// Puts tasks that were running when the server stopped back in the queue, due at once,
    /// without counting the attempt.
    pub(crate) async fn give_back(&self, ids: Vec<i64>) {
        if ids.is_empty() {
            return;
        }
        let given = task::Entity::update_many()
            .col_expr(task::Column::Status, Expr::value(QUEUED))
            .col_expr(task::Column::LeaseUntil, Expr::value(None::<DateTime<Utc>>))
            .col_expr(
                task::Column::RunAt,
                Expr::value(crate::clock::now().trunc_subsecs(0)),
            )
            .filter(task::Column::Id.is_in(ids))
            .filter(task::Column::Status.eq(RUNNING))
            .filter(task::Column::Worker.eq(self.worker.to_string()))
            .exec(&self.db)
            .await;
        if let Err(error) = given {
            tracing::warn!(%error, "could not give back the tasks cut off at shutdown; they run again once their lease ends");
        }
    }

    /// Deletes tasks that were done more than a week ago, and those that gave up more than
    /// 30 days ago.
    pub(crate) async fn prune(&self) -> Result<(), AdminError> {
        let ago = |kept: Duration| {
            crate::clock::now()
                .checked_sub_signed(chrono::Duration::from_std(kept).unwrap_or_default())
                .unwrap_or_else(Utc::now)
        };
        for (status, kept) in [(DONE, KEEP_DONE), (DEAD, KEEP_DEAD)] {
            task::Entity::delete_many()
                .filter(task::Column::Status.eq(status))
                .filter(task::Column::Finished.lt(ago(kept)))
                .exec(&self.db)
                .await?;
        }
        Ok(())
    }

    /// Runs the due tasks, each to its end, and returns how many ran: for tests and for an
    /// outside scheduler.
    pub(crate) async fn run_due(&self) -> Result<usize, AdminError> {
        crate::clock::sync(&self.db).await;
        let mut ran = 0;
        loop {
            let claimed = self.claim(64).await?;
            if claimed.is_empty() {
                break;
            }
            ran += claimed.len();
            let runs = claimed.into_iter().map(|claimed| self.execute(claimed));
            for outcome in futures_util::future::join_all(runs).await {
                outcome?;
            }
        }
        self.prune().await?;
        Ok(ran)
    }
}

/// Puts a dead (or done) task back in the queue, due now, with its attempts counted afresh.
///
/// # Errors
/// [`AdminError::NotFound`] if there is no such task, or it is queued or running.
pub(crate) async fn retry(db: &sea_orm::DatabaseConnection, id: i64) -> Result<(), AdminError> {
    let updated = task::Entity::update_many()
        .col_expr(task::Column::Status, Expr::value(QUEUED))
        .col_expr(task::Column::Attempts, Expr::value(0))
        .col_expr(
            task::Column::RunAt,
            Expr::value(crate::clock::now().trunc_subsecs(0)),
        )
        .col_expr(task::Column::Finished, Expr::value(None::<DateTime<Utc>>))
        .filter(task::Column::Id.eq(id))
        .filter(task::Column::Status.is_in([DEAD, DONE]))
        .exec(db)
        .await?;
    if updated.rows_affected == 0 {
        return Err(AdminError::NotFound(format!("finished task `{id}`")));
    }
    Ok(())
}

/// Deletes a task that is not running.
///
/// # Errors
/// [`AdminError::NotFound`] if there is no such task, or it is running.
pub(crate) async fn delete(db: &sea_orm::DatabaseConnection, id: i64) -> Result<(), AdminError> {
    let deleted = task::Entity::delete_many()
        .filter(task::Column::Id.eq(id))
        .filter(task::Column::Status.ne(RUNNING))
        .exec(db)
        .await?;
    if deleted.rows_affected == 0 {
        return Err(AdminError::NotFound(format!("task `{id}`")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_up_to_the_most() {
        let task = Task::new("t", |_| async { Ok(()) })
            .wait(Duration::from_secs(10), Duration::from_secs(60));
        let waits: Vec<u64> = (2..=6).map(|n| task.wait_before(n).as_secs()).collect();
        assert_eq!(waits, [10, 20, 40, 60, 60]);
        assert_eq!(task.wait_before(1000).as_secs(), 60);
    }
}
