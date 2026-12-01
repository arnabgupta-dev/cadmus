//! Management commands of the project's own (`App::command`), run like the built-in ones.

use std::sync::{Arc, Mutex};

use cadmus::{AdminError, App, AuthConfig};
use sea_orm::{ConnectionTrait, Statement};

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn a_command_of_the_project_runs_with_its_arguments_and_the_database() {
    let db = common::database().await;
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap()).command(
        "close_expired",
        "Close subscriptions whose period ended",
        move |ctx| {
            let record = Arc::clone(&record);
            async move {
                let backend = ctx.db.get_database_backend();
                let row = ctx
                    .db
                    .query_one_raw(Statement::from_string(backend, "SELECT 1 AS one"))
                    .await?
                    .unwrap();
                let one: i32 = row.try_get("", "one")?;
                let mut seen = record.lock().unwrap();
                seen.push(one.to_string());
                seen.extend(ctx.args);
                Ok(())
            }
        },
    );
    app.run_from(["app", "close_expired", "--dry-run", "2026-12-01"])
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["1", "--dry-run", "2026-12-01"]);
}

#[tokio::test]
async fn a_failing_command_reports_its_error_and_built_in_commands_still_run() {
    let db = common::database().await;
    let app = || {
        App::new(db.clone(), AuthConfig::new(SECRET).unwrap()).command(
            "fail",
            "Always fails",
            |_| async { Err(AdminError::Config("nothing to do".into())) },
        )
    };
    let error = app().run_from(["app", "fail"]).await.unwrap_err();
    assert!(error.to_string().contains("nothing to do"), "{error}");
    app().run_from(["app", "migrate"]).await.unwrap();
}

#[test]
#[should_panic(expected = "exists already")]
fn a_command_cannot_take_the_name_of_a_built_in_one() {
    let db = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(common::database());
    let _ = App::new(db, AuthConfig::new(SECRET).unwrap()).command(
        "migrate",
        "Not allowed",
        |_| async { Ok(()) },
    );
}
