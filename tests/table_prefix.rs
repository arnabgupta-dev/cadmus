//! A prefix for the built-in tables, for a database that already has an `auth_group` and an
//! `auth_user` of its own. The prefix holds for the whole process, so these tests live in a
//! test binary of their own and all use the same one.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, create_superuser, set_table_prefix, user};
use sea_orm::EntityName;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde_json::json;
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PREFIX: &str = "cadmus_";

async fn tables(db: &DatabaseConnection) -> Vec<String> {
    let backend = db.get_database_backend();
    let sql = match backend {
        sea_orm::DbBackend::Sqlite => {
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name"
        }
        sea_orm::DbBackend::Postgres => {
            "SELECT table_name AS name FROM information_schema.tables \
             WHERE table_schema = current_schema() ORDER BY table_name"
        }
        _ => {
            "SELECT table_name AS name FROM information_schema.tables \
             WHERE table_schema = DATABASE() ORDER BY table_name"
        }
    };
    db.query_all_raw(Statement::from_string(backend, sql))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("", "name").unwrap())
        .collect()
}

#[tokio::test]
async fn built_in_tables_take_the_prefix_and_leave_existing_ones_alone() {
    let db = common::database().await;
    // Tables of the same names, from another system, with other columns.
    for sql in [
        "CREATE TABLE auth_group (id INTEGER PRIMARY KEY, title VARCHAR(80) NOT NULL)",
        "CREATE TABLE auth_user (id INTEGER PRIMARY KEY, login VARCHAR(150) NOT NULL)",
        "INSERT INTO auth_group (id, title) VALUES (1, 'theirs')",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }

    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .table_prefix(PREFIX)
        .unwrap();
    app.migrate().await.unwrap();
    assert_eq!(user::Entity.table_name(), "cadmus_auth_user");
    let names = tables(&db).await;
    for table in [
        "cadmus_auth_user",
        "cadmus_auth_group",
        "cadmus_auth_api_key",
    ] {
        assert!(names.iter().any(|n| n == table), "{table} in {names:?}");
    }
    // Theirs are untouched.
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT title FROM auth_group WHERE id = 1",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<String>("", "title").unwrap(), "theirs");

    // Accounts work as usual.
    create_superuser(&db, "root", "correct horse battery")
        .await
        .unwrap();
    let response = app
        .router()
        .unwrap()
        .oneshot(
            Request::post("/api/auth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "root", "password": "correct horse battery"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Migrating again finds nothing to do.
    app.migrate().await.unwrap();
}

#[tokio::test]
async fn one_process_uses_one_prefix() {
    set_table_prefix(PREFIX).unwrap();
    let error = set_table_prefix("other_").unwrap_err().to_string();
    assert!(error.contains("already"), "{error}");
    let error = set_table_prefix("Bad-Prefix").unwrap_err().to_string();
    assert!(error.contains("lowercase"), "{error}");
}
