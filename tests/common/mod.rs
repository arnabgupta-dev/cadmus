//! Shared by the integration tests: the database every test runs against.
//!
//! SQLite in memory by default. Set `TEST_DATABASE_URL` to a PostgreSQL or MySQL URL to run
//! the same tests there.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};

static NEXT: AtomicU32 = AtomicU32::new(0);
static SWEPT: AtomicBool = AtomicBool::new(false);

/// Whether the process `pid` still runs: from `/proc` on Linux, from `ps` on macOS and other
/// Unix systems. `true` when that cannot be told (on Windows, say), so that nothing in use is
/// dropped.
fn running(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        return std::path::Path::new(&format!("/proc/{pid}")).exists();
    }
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |status| status.success())
}

/// Drops the schemas (MySQL: databases) that test processes no longer running left behind,
/// once per process. Left there, they slow PostgreSQL's `information_schema`, which SeaORM
/// reads when it compares a schema with the models, until a test takes an hour. A process is
/// told by the id in the name.
async fn sweep(setup: &DatabaseConnection, mysql: bool) {
    if SWEPT.swap(true, Ordering::Relaxed) {
        return;
    }
    let list = if mysql {
        "SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata WHERE schema_name LIKE 'test\\_%'"
    } else {
        "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE 'test\\_%'"
    };
    let Ok(rows) = setup
        .query_all_raw(sea_orm::Statement::from_string(
            setup.get_database_backend(),
            list,
        ))
        .await
    else {
        return;
    };
    let ours = std::process::id().to_string();
    for row in rows {
        let Ok(name) = row.try_get_by_index::<String>(0) else {
            continue;
        };
        let pid = name.split('_').nth(1).unwrap_or_default();
        let gone = pid != ours && pid.parse::<u32>().is_ok_and(|pid| !running(pid));
        if gone {
            let drop = if mysql {
                format!("DROP DATABASE IF EXISTS {name}")
            } else {
                format!("DROP SCHEMA IF EXISTS {name} CASCADE")
            };
            let _ = setup.execute_unprepared(&drop).await;
        }
    }
}

/// A fresh, empty database for one test.
///
/// On PostgreSQL that is a new schema, so tests can run in parallel against one server
/// without seeing each other's tables.
pub async fn database() -> DatabaseConnection {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        // One connection: every pooled connection to `:memory:` would otherwise be its own
        // database.
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        return Database::connect(options).await.unwrap();
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let schema = format!(
        "test_{}_{}_{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    if url.starts_with("mysql:") {
        // MySQL's schemas are databases: make one and connect to it.
        let setup = Database::connect(&url).await.unwrap();
        sweep(&setup, true).await;
        setup
            .execute_unprepared(&format!("CREATE DATABASE {schema}"))
            .await
            .unwrap();
        setup.close().await.unwrap();
        let base = url.rsplit_once('/').map_or(url.as_str(), |(base, _)| base);
        let mut options = ConnectOptions::new(format!("{base}/{schema}"));
        options.max_connections(4);
        return Database::connect(options).await.unwrap();
    }
    let setup = Database::connect(&url).await.unwrap();
    sweep(&setup, false).await;
    setup
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    setup.close().await.unwrap();

    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema).max_connections(4);
    Database::connect(options).await.unwrap()
}

/// What a login token carries to show which password it was issued under, as Cadmus
/// computes it: for tests that make their own tokens.
#[allow(dead_code)]
pub async fn password_print(db: &DatabaseConnection, username: &str) -> String {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use sha2::Digest;
    let account = cadmus::user::Entity::find()
        .filter(cadmus::user::Column::Username.eq(username))
        .one(db)
        .await
        .unwrap()
        .expect("the account exists");
    sha2::Sha256::digest(account.password_hash.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Makes an active staff account that is not a superuser. Logins through another site link
/// such accounts by e-mail address; superusers they refuse.
#[allow(dead_code)]
pub async fn create_staff(db: &DatabaseConnection, username: &str, password: &str) {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    cadmus::create_superuser(db, username, password)
        .await
        .unwrap();
    let account = cadmus::user::Entity::find()
        .filter(cadmus::user::Column::Username.eq(username))
        .one(db)
        .await
        .unwrap()
        .expect("the account exists");
    let mut account: cadmus::user::ActiveModel = account.into();
    account.is_superuser = Set(false);
    account.update(db).await.unwrap();
}
