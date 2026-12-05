//! One `migrate` at a time: a row in `cadmus_migration_lock` says who is migrating and until
//! when. The holder renews it while it works; a copy that finds it taken waits, and takes it
//! over only once it has expired (its holder stopped without letting go).

use std::time::Duration;

use sea_orm::sea_query::{Alias, ColumnDef, Expr, ExprTrait, Query, Table as SqlTable};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::error::AdminError;

pub(crate) const LOCK: &str = "cadmus_migration_lock";
/// How long a lock lasts if its holder stops renewing it.
const LEASE: Duration = Duration::from_secs(60);
/// How often the holder renews it.
const RENEW: Duration = Duration::from_secs(15);
/// How often a waiting copy looks again.
const POLL: Duration = Duration::from_millis(500);

/// The lock, held until [`MigrationLock::release`].
pub(crate) struct MigrationLock {
    db: DatabaseConnection,
    holder: String,
    renewing: tokio::task::JoinHandle<()>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn lease_end() -> i64 {
    now() + LEASE.as_secs() as i64
}

/// Who holds it, for messages: the machine, the process and a random part.
fn holder() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "host".into());
    format!(
        "{host}:{}:{:04x}",
        std::process::id(),
        rand::random::<u16>()
    )
}

async fn ensure_table(db: &DatabaseConnection) -> Result<(), AdminError> {
    let statement = SqlTable::create()
        .table(Alias::new(LOCK))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .integer()
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new("holder"))
                .string_len(200)
                .not_null(),
        )
        .col(ColumnDef::new(Alias::new("since")).big_integer().not_null())
        .col(
            ColumnDef::new(Alias::new("expires"))
                .big_integer()
                .not_null(),
        )
        .take();
    // Two copies creating it at the same instant can clash on PostgreSQL even with `IF NOT
    // EXISTS`; the second try finds the table the other made.
    if db.execute(&statement).await.is_err() {
        tokio::time::sleep(POLL).await;
        db.execute(&statement).await?;
    }
    Ok(())
}

/// The current holder and since when (seconds), if anyone holds it.
async fn current(db: &DatabaseConnection) -> Result<Option<(String, i64, i64)>, AdminError> {
    let query = Query::select()
        .columns([
            Alias::new("holder"),
            Alias::new("since"),
            Alias::new("expires"),
        ])
        .from(Alias::new(LOCK))
        .and_where(Expr::col(Alias::new("id")).eq(1))
        .take();
    Ok(match db.query_one(&query).await? {
        Some(row) => Some((
            row.try_get::<String>("", "holder")?,
            row.try_get::<i64>("", "since")?,
            row.try_get::<i64>("", "expires")?,
        )),
        None => None,
    })
}

impl MigrationLock {
    /// Takes the lock, waiting up to `wait` for another `migrate` to finish.
    ///
    /// # Errors
    /// [`AdminError::Migration`] if it is still taken after `wait`; [`AdminError::Db`] if the
    /// database cannot be reached.
    pub(crate) async fn take(db: &DatabaseConnection, wait: Duration) -> Result<Self, AdminError> {
        ensure_table(db).await?;
        let holder = holder();
        let deadline = tokio::time::Instant::now() + wait;
        let mut told = false;
        loop {
            let insert = Query::insert()
                .into_table(Alias::new(LOCK))
                .columns([
                    Alias::new("id"),
                    Alias::new("holder"),
                    Alias::new("since"),
                    Alias::new("expires"),
                ])
                .values_panic([
                    1.into(),
                    holder.clone().into(),
                    now().into(),
                    lease_end().into(),
                ])
                .take();
            let inserted = db.execute(&insert).await;
            if inserted.is_ok() {
                return Ok(Self::held(db, holder));
            }
            // Taken: take it over if its holder stopped renewing it.
            let takeover = Query::update()
                .table(Alias::new(LOCK))
                .values([
                    (Alias::new("holder"), holder.clone().into()),
                    (Alias::new("since"), now().into()),
                    (Alias::new("expires"), lease_end().into()),
                ])
                .and_where(Expr::col(Alias::new("id")).eq(1))
                .and_where(Expr::col(Alias::new("expires")).lt(now()))
                .take();
            if db.execute(&takeover).await?.rows_affected() == 1 {
                tracing::warn!(
                    "took over the migration lock from a `migrate` that stopped without letting go"
                );
                return Ok(Self::held(db, holder));
            }
            let Some((other, since, _)) = current(db).await? else {
                // Nobody holds it, so the insert failed for another reason.
                return Err(inserted.expect_err("the insert failed").into());
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(AdminError::Migration(format!(
                    "another `migrate` ({other}) has been running for {}s; waited {}s for it. \
                     Run migrations once per deployment, not in every copy of the server",
                    now() - since,
                    wait.as_secs()
                )));
            }
            if !told {
                tracing::info!(holder = %other, "waiting for another `migrate` to finish");
                told = true;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    fn held(db: &DatabaseConnection, holder: String) -> Self {
        let renewing = {
            let db = db.clone();
            let holder = holder.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(RENEW).await;
                    let renew = Query::update()
                        .table(Alias::new(LOCK))
                        .value(Alias::new("expires"), lease_end())
                        .and_where(Expr::col(Alias::new("id")).eq(1))
                        .and_where(Expr::col(Alias::new("holder")).eq(holder.as_str()))
                        .take();
                    if let Err(error) = db.execute(&renew).await {
                        tracing::warn!(%error, "could not renew the migration lock");
                    }
                }
            })
        };
        Self {
            db: db.clone(),
            holder,
            renewing,
        }
    }

    /// Lets go of the lock.
    pub(crate) async fn release(self) {
        self.renewing.abort();
        let delete = Query::delete()
            .from_table(Alias::new(LOCK))
            .and_where(Expr::col(Alias::new("id")).eq(1))
            .and_where(Expr::col(Alias::new("holder")).eq(self.holder.as_str()))
            .take();
        if let Err(error) = self.db.execute(&delete).await {
            tracing::warn!(%error, "could not let go of the migration lock; it expires in a minute");
        }
    }
}

impl Drop for MigrationLock {
    fn drop(&mut self) {
        // Released or not, stop renewing: an abandoned lock then expires.
        self.renewing.abort();
    }
}
