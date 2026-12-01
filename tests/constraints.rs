//! Check constraints and unique constraints over some rows only: declared on the model,
//! written by `makemigrations`, kept by the database.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::migrations::{Check, Column, Index, Migration, Table, Type};
use cadmus::{App, AuthConfig, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{DatabaseConnection, DbBackend};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";
const XOR: &str = "(user_id IS NULL) <> (org_id IS NULL)";
static NEXT: AtomicU32 = AtomicU32::new(0);

mod subscription {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "subscription")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub user_id: Option<i32>,
        pub org_id: Option<i32>,
        pub status: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cadmus-constraints-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// MySQL has no partial indexes, so the conditional unique constraint is PostgreSQL and
/// SQLite only.
fn partial(db: &DatabaseConnection) -> bool {
    db.get_database_backend() != DbBackend::MySql
}

fn options(db: &DatabaseConnection, with_check: bool) -> ModelOptions {
    let mut options = ModelOptions::new().label("Subscriptions");
    if with_check {
        options = options.check("subscription_owner_xor", XOR);
    }
    if partial(db) {
        options = options.unique_where("subscription_one_live", ["user_id"], "status = 'live'");
    }
    options
}

/// The first migration, as `makemigrations` writes it for `options(db, true)`.
fn initial(db: &DatabaseConnection) -> Migration {
    let mut table = Table::new("subscription")
        .column(
            Column::new("id", Type::Integer)
                .primary_key()
                .auto_increment(),
        )
        .column(Column::new("user_id", Type::Integer).null())
        .column(Column::new("org_id", Type::Integer).null())
        .column(Column::new("status", Type::String(None)));
    if partial(db) {
        table = table.index(
            Index::new("subscription_one_live", ["user_id"])
                .unique()
                .condition("status = 'live'"),
        );
    }
    Migration::new("0001_initial")
        .create_table(table.check(Check::new("subscription_owner_xor", XOR)))
}

async fn token(app: &Router) -> String {
    let (_, body) = call(
        app,
        "POST",
        "/api/auth/token",
        None,
        json!({"username": "root", "password": PASSWORD}),
    )
    .await;
    body["access_token"].as_str().unwrap().to_owned()
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn makemigrations_writes_checks_and_conditional_unique_constraints() {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<subscription::Entity>(options(&db, true));
    let dir = scratch_dir();
    let made = app.make_migration(&dir, Some("initial")).unwrap().unwrap();
    assert_eq!(made.changes, ["+ table subscription"]);
    let code = std::fs::read_to_string(&made.path).unwrap();
    assert!(
        code.contains(".check(Check::new(\"subscription_owner_xor\", \"(user_id IS NULL) <> (org_id IS NULL)\"))"),
        "{code}"
    );
    if partial(&db) {
        assert!(code.contains(".condition(\"status = 'live'\")"), "{code}");
    }

    // The migration as written matches the models.
    let app = app.migrations(vec![initial(&db)]);
    assert!(app.pending_changes().unwrap().is_empty());

    // Taking the check off the model drops it in the next migration.
    let without = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<subscription::Entity>(options(&db, false))
        .migrations(vec![initial(&db)]);
    assert_eq!(
        without.pending_changes().unwrap(),
        ["- check subscription_owner_xor"]
    );
}

#[tokio::test]
async fn the_database_keeps_the_rules_and_a_check_can_be_dropped_again() {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<subscription::Entity>(options(&db, true))
        .migrations(vec![initial(&db)]);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let token = token(&router).await;
    let create = |body: Value| {
        let router = router.clone();
        let token = token.clone();
        async move { call(&router, "POST", "/api/subscription", Some(&token), body).await }
    };

    let (status, body) = create(json!({"user_id": 1, "status": "live"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Both owners, or neither: the check refuses it.
    for row in [
        json!({"user_id": 2, "org_id": 7, "status": "trial"}),
        json!({"status": "trial"}),
    ] {
        let (status, body) = create(row).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("check constraint"),
            "{body}"
        );
    }
    if partial(&db) {
        // A second live subscription for user 1 is refused; an ended one is fine.
        let (status, body) = create(json!({"user_id": 1, "status": "live"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = create(json!({"user_id": 1, "status": "ended"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    // Dropping the check (on SQLite, by rebuilding the table) keeps the rows.
    let dropped = Migration::new("0002_drop_check")
        .drop_check("subscription", Check::new("subscription_owner_xor", XOR));
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<subscription::Entity>(options(&db, false))
        .migrations(vec![initial(&db), dropped]);
    app.migrate().await.unwrap();
    assert!(app.pending_changes().unwrap().is_empty());
    let router = app.router().unwrap();
    let (status, body) = call(
        &router,
        "POST",
        "/api/subscription",
        Some(&token),
        json!({"status": "trial"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the check is gone: {body}");
    let (_, list) = call(
        &router,
        "GET",
        "/api/subscription",
        Some(&token),
        Value::Null,
    )
    .await;
    let expected = if partial(&db) { 3 } else { 2 };
    assert_eq!(list["data"].as_array().unwrap().len(), expected, "{list}");

    // And back: adding it again checks the rows already there.
    let readded = Migration::new("0003_readd")
        .add_check("subscription", Check::new("subscription_owner_xor", XOR));
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<subscription::Entity>(options(&db, true))
        .migrations(vec![
            initial(&db),
            Migration::new("0002_drop_check")
                .drop_check("subscription", Check::new("subscription_owner_xor", XOR)),
            readded,
        ]);
    let error = app.migrate().await.unwrap_err();
    assert!(
        error.to_string().contains("0003"),
        "a row without an owner breaks it: {error}"
    );
}
