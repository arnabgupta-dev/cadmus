//! Where login attempts are counted when several copies of the server must count together:
//! [`LoginAttemptStore`], with [`DatabaseLoginStore`] built in. Without one, each copy counts
//! in its own memory.

use std::time::Duration;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityName, EntityTrait};

use crate::error::AdminError;

pub(crate) mod login_attempt {
    use sea_orm::entity::prelude::*;

    /// The `auth_login_attempt` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("auth_login_attempt")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// `account:<username>` or `address:<ip>`.
        #[sea_orm(primary_key, auto_increment = false)]
        pub subject: String,
        pub attempts: i32,
        /// When the window ends, in seconds since 1970.
        pub window_end: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// A shared count of login attempts per key (an account or a client address), in windows
/// that start with a key's first attempt and last a fixed time. Pass one to
/// [`crate::App::login_attempt_store`].
#[async_trait]
pub trait LoginAttemptStore: Send + Sync {
    /// Counts one attempt for `key`, starting a window of `window` if none is running, and
    /// returns the attempts in the window so far and the seconds until it ends.
    ///
    /// # Errors
    /// A failure of the store. Cadmus then does what
    /// [`crate::App::login_attempt_store_down`] says: by default, counts in this process's
    /// memory until the store answers again.
    async fn add(&self, key: &str, window: Duration) -> Result<(u32, u64), AdminError>;

    /// Forgets `key`'s attempts (an account that has just logged in).
    ///
    /// # Errors
    /// A failure of the store; it is logged.
    async fn forget(&self, key: &str) -> Result<(), AdminError>;

    /// Takes one attempt off `key`'s count (the address of an account that has just logged
    /// in, so that people behind one address are not held back by a success).
    ///
    /// # Errors
    /// A failure of the store; it is logged.
    async fn take_back(&self, key: &str) -> Result<(), AdminError>;
}

/// Counts in the app's own database, in the `auth_login_attempt` table: shared by every copy
/// of the server with nothing else to run.
#[derive(Clone)]
pub struct DatabaseLoginStore {
    db: DatabaseConnection,
}

impl DatabaseLoginStore {
    /// A store over `db`, the app's database.
    #[must_use]
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[async_trait]
impl LoginAttemptStore for DatabaseLoginStore {
    async fn add(&self, key: &str, window: Duration) -> Result<(u32, u64), AdminError> {
        use login_attempt::Column;
        let table = login_attempt::Entity.table_ref();
        let secs = Ord::max(window.as_secs(), 1) as i64;
        // Expired windows are cleared now and then, so the table stays small.
        if rand::random::<u8>() == 0 {
            let sweep = Query::delete()
                .from_table(table.clone())
                .and_where(Expr::col(Column::WindowEnd).lt(now()))
                .take();
            self.db.execute(&sweep).await?;
        }
        let mut clash = None;
        for _ in 0..3 {
            let now = now();
            // One more in a running window.
            let more = Query::update()
                .table(table.clone())
                .value(Column::Attempts, Expr::col(Column::Attempts).add(1))
                .and_where(Expr::col(Column::Subject).eq(key))
                .and_where(Expr::col(Column::WindowEnd).gt(now))
                .take();
            if self.db.execute(&more).await?.rows_affected() == 1 {
                let row = login_attempt::Entity::find_by_id(key.to_owned())
                    .one(&self.db)
                    .await?;
                if let Some(row) = row {
                    return Ok((
                        u32::try_from(row.attempts).unwrap_or(u32::MAX),
                        Ord::max(u64::try_from(row.window_end - now).unwrap_or(0), 1),
                    ));
                }
                continue;
            }
            // A new window: over an expired one, or the key's first.
            let fresh = Query::update()
                .table(table.clone())
                .values([
                    (Column::Attempts, 1.into()),
                    (Column::WindowEnd, (now + secs).into()),
                ])
                .and_where(Expr::col(Column::Subject).eq(key))
                .and_where(Expr::col(Column::WindowEnd).lte(now))
                .take();
            if self.db.execute(&fresh).await?.rows_affected() == 1 {
                return Ok((1, secs as u64));
            }
            let insert = Query::insert()
                .into_table(table.clone())
                .columns([Column::Subject, Column::Attempts, Column::WindowEnd])
                .values_panic([key.into(), 1.into(), (now + secs).into()])
                .take();
            match self.db.execute(&insert).await {
                Ok(_) => return Ok((1, secs as u64)),
                // Another copy made the row meanwhile: count on it.
                Err(error) => clash = Some(error),
            }
        }
        Err(clash.map_or_else(
            || AdminError::Config("login attempts could not be counted in the database".into()),
            AdminError::from,
        ))
    }

    async fn forget(&self, key: &str) -> Result<(), AdminError> {
        login_attempt::Entity::delete_by_id(key.to_owned())
            .exec(&self.db)
            .await?;
        Ok(())
    }

    async fn take_back(&self, key: &str) -> Result<(), AdminError> {
        use login_attempt::Column;
        let update = Query::update()
            .table(login_attempt::Entity.table_ref())
            .value(Column::Attempts, Expr::col(Column::Attempts).sub(1))
            .and_where(Expr::col(Column::Subject).eq(key))
            .and_where(Expr::col(Column::Attempts).gt(0))
            .take();
        self.db.execute(&update).await?;
        Ok(())
    }
}
