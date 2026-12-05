//! One `migrate` at a time: a row in `cadmus_migration_lock` says who is migrating and until
//! when. The holder renews it while it works; a copy that finds it taken waits, and takes it
//! over only once it has expired (its holder stopped without letting go).
//!
//! Times are the database's own clock, so that machines whose clocks disagree still agree on
//! when a lock expires. A holder that fails to renew its lock in time, or finds it taken
//! over, stops before its next migration.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sea_orm::sea_query::{Alias, ColumnDef, Expr, ExprTrait, Query, Table as SqlTable};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::clock::now_sql;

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
    /// Cleared when the lock may have been lost.
    held: Arc<AtomicBool>,
}

tokio::task_local! {
    /// Whether the `migrate` running in this task still holds the lock.
    static HELD: Arc<AtomicBool>;
}

/// Refuses to go on with the next migration if the lock was lost meanwhile. Outside a
/// `migrate` that holds it (tests running migrations directly), always `Ok`.
///
/// # Errors
/// [`AdminError::Migration`] if the lock was lost.
pub(crate) fn still_held() -> Result<(), AdminError> {
    match HELD.try_with(|held| held.load(Ordering::SeqCst)) {
        Ok(false) => Err(AdminError::Migration(
            "lost the migration lock (it could not be renewed in time, or another `migrate` \
             took it over); stopped before the next migration. Run `migrate` again"
                .into(),
        )),
        _ => Ok(()),
    }
}

fn now(db: &DatabaseConnection) -> Expr {
    Expr::cust(now_sql(db.get_database_backend()))
}

/// The end of a lease taken now.
fn lease_end(db: &DatabaseConnection) -> Expr {
    Expr::cust(format!(
        "({} + {})",
        now_sql(db.get_database_backend()),
        LEASE.as_secs()
    ))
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

/// The current holder and for how long it has held the lock (seconds), if anyone holds it.
async fn current(db: &DatabaseConnection) -> Result<Option<(String, i64)>, AdminError> {
    let query = Query::select()
        .column(Alias::new("holder"))
        .expr_as(
            Expr::cust(format!("{} - since", now_sql(db.get_database_backend()))),
            Alias::new("held_for"),
        )
        .from(Alias::new(LOCK))
        .and_where(Expr::col(Alias::new("id")).eq(1))
        .take();
    Ok(match db.query_one(&query).await? {
        Some(row) => Some((
            row.try_get::<String>("", "holder")?,
            row.try_get::<i64>("", "held_for")?,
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
                .values_panic([1.into(), holder.clone().into(), now(db), lease_end(db)])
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
                    (Alias::new("since"), now(db)),
                    (Alias::new("expires"), lease_end(db)),
                ])
                .and_where(Expr::col(Alias::new("id")).eq(1))
                .and_where(Expr::col(Alias::new("expires")).lt(now(db)))
                .take();
            if db.execute(&takeover).await?.rows_affected() == 1 {
                tracing::warn!(
                    "took over the migration lock from a `migrate` that stopped without letting go"
                );
                return Ok(Self::held(db, holder));
            }
            let Some((other, held_for)) = current(db).await? else {
                // Nobody holds it, so the insert failed for another reason.
                return Err(inserted.expect_err("the insert failed").into());
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(AdminError::Migration(format!(
                    "another `migrate` ({other}) has been running for {}s; waited {}s for it. \
                     Run migrations once per deployment, not in every copy of the server",
                    held_for,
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
        let held = Arc::new(AtomicBool::new(true));
        let renewing = {
            let db = db.clone();
            let holder = holder.clone();
            let held = Arc::clone(&held);
            tokio::spawn(async move {
                let mut renewed = tokio::time::Instant::now();
                loop {
                    tokio::time::sleep(RENEW).await;
                    let renew = Query::update()
                        .table(Alias::new(LOCK))
                        .value(Alias::new("expires"), lease_end(&db))
                        .and_where(Expr::col(Alias::new("id")).eq(1))
                        .and_where(Expr::col(Alias::new("holder")).eq(holder.as_str()))
                        .take();
                    match db.execute(&renew).await {
                        Ok(done) if done.rows_affected() == 1 => {
                            renewed = tokio::time::Instant::now();
                        }
                        Ok(_) => {
                            tracing::error!(
                                "the migration lock was taken over by another `migrate`; \
                                 stopping before the next migration"
                            );
                            held.store(false, Ordering::SeqCst);
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not renew the migration lock");
                            // Another try may still come before the lease ends; if not, it
                            // may be someone else's by then.
                            if renewed.elapsed() + RENEW >= LEASE {
                                tracing::error!(
                                    "the migration lock could not be renewed in time; stopping \
                                     before the next migration"
                                );
                                held.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                }
            })
        };
        Self {
            db: db.clone(),
            holder,
            renewing,
            held,
        }
    }

    /// Runs `work` (the migrations) knowing whether the lock is still held: see
    /// [`still_held`].
    pub(crate) async fn guard<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        HELD.scope(Arc::clone(&self.held), work).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_stop_once_the_lock_is_lost() {
        assert!(
            still_held().is_ok(),
            "outside a `migrate`, nothing to check"
        );
        let held = Arc::new(AtomicBool::new(true));
        let checks = HELD.scope(Arc::clone(&held), async {
            let before = still_held().is_ok();
            held.store(false, Ordering::SeqCst);
            (before, still_held())
        });
        let (before, after) = checks.await;
        assert!(before);
        assert!(
            after
                .unwrap_err()
                .to_string()
                .contains("lost the migration lock")
        );
    }
}
