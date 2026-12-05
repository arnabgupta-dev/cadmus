//! The database's clock, for times that several servers compare: leases, and when tasks and
//! jobs are due. Each server reads how far its own clock is from the database's every few
//! minutes and corrects its times by that much, so servers whose clocks disagree still agree
//! on whose turn it is.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{ConnectionTrait, DatabaseBackend};

/// How far the database's clock is ahead of this server's, in seconds.
static OFFSET: AtomicI64 = AtomicI64::new(0);
/// When the offset was last read, by this server's clock (seconds); `0` for never.
static READ_AT: AtomicI64 = AtomicI64::new(0);
static WARNED: AtomicBool = AtomicBool::new(false);
/// How often the offset is read again.
const READ_EVERY_SECS: i64 = 300;
/// Smaller differences are left alone: the database's clock is read to the second.
const IGNORED_SECS: i64 = 2;

/// The database's clock, in seconds since 1970, as SQL.
pub(crate) fn now_sql(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => "CAST(EXTRACT(EPOCH FROM CURRENT_TIMESTAMP) AS BIGINT)",
        DatabaseBackend::MySql => "CAST(UNIX_TIMESTAMP() AS SIGNED)",
        _ => "CAST(strftime('%s', 'now') AS INTEGER)",
    }
}

/// The time by the database's clock, as far as this server last read it.
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::seconds(OFFSET.load(Ordering::Relaxed))
}

/// Reads the database's clock again if it was not read for a few minutes. A failure is
/// logged and the last offset kept.
pub(crate) async fn sync(db: &impl ConnectionTrait) {
    let local = Utc::now().timestamp();
    let read_at = READ_AT.load(Ordering::Relaxed);
    if local - read_at < READ_EVERY_SECS
        || READ_AT
            .compare_exchange(read_at, local, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let query = Query::select()
        .expr_as(
            Expr::cust(now_sql(db.get_database_backend())),
            sea_orm::sea_query::Alias::new("now"),
        )
        .take();
    let read: Result<i64, String> = match db.query_one(&query).await {
        Ok(Some(row)) => row.try_get::<i64>("", "now").map_err(|e| e.to_string()),
        Ok(None) => Err("no answer".into()),
        Err(error) => Err(error.to_string()),
    };
    match read {
        Ok(database) => {
            let midway = (local + Utc::now().timestamp()) / 2;
            let offset = database - midway;
            let offset = if offset.abs() < IGNORED_SECS {
                0
            } else {
                offset
            };
            if offset != 0 && !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    seconds = offset,
                    "this server's clock is off the database's; leases and due times follow \
                     the database's (keep clocks in step, with NTP)"
                );
            }
            OFFSET.store(offset, Ordering::Relaxed);
        }
        Err(error) => tracing::warn!(%error, "could not read the database's clock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_database_clock_is_read() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        READ_AT.store(0, Ordering::Relaxed);
        sync(&db).await;
        assert!(READ_AT.load(Ordering::Relaxed) > 0);
        // The same machine: no correction.
        assert_eq!(OFFSET.load(Ordering::Relaxed), 0);
        assert!((now() - Utc::now()).num_seconds().abs() <= 1);
    }
}
