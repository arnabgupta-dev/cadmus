//! Imported accounts keep their passwords: PBKDF2 hashes are accepted, and
//! replaced by Argon2 at the first login.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, create_superuser, user};
use http_body_util::BodyExt;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
// A `pbkdf2_sha256` hash of "correct horse", computed with Python's `hashlib.pbkdf2_hmac`.
const IMPORTED_HASH: &str =
    "pbkdf2_sha256$1000$saltsaltsalt$F7o7+5VTVzFAO998X6s3AHrDsJVdMiIlgndIMe19NvY=";

async fn site() -> (Router, DatabaseConnection) {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    app.migrate().await.unwrap();
    create_superuser(&db, "ada", "a temporary password")
        .await
        .unwrap();
    // As if the row had been imported from another system.
    user::Entity::update_many()
        .col_expr(user::Column::PasswordHash, Expr::value(IMPORTED_HASH))
        .filter(user::Column::Username.eq("ada"))
        .exec(&db)
        .await
        .unwrap();
    (app.router().unwrap(), db)
}

async fn stored_hash(db: &DatabaseConnection) -> String {
    user::Entity::find()
        .filter(user::Column::Username.eq("ada"))
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .password_hash
}

async fn token(app: &Router, password: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/auth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "ada", "password": password}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn me(app: &Router, access: &str) -> StatusCode {
    app.clone()
        .oneshot(
            Request::get("/api/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {access}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn an_imported_password_logs_in_and_is_upgraded_to_argon2() {
    let (app, db) = site().await;

    // A wrong password neither logs in nor touches the hash.
    let (status, _) = token(&app, "wrong horse").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(stored_hash(&db).await, IMPORTED_HASH);

    let (status, body) = token(&app, "correct horse").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let upgraded = stored_hash(&db).await;
    assert!(upgraded.starts_with("$argon2id$"), "{upgraded}");
    // The token was signed with the new hash, so it works.
    let access = body["access_token"].as_str().unwrap();
    assert_eq!(me(&app, access).await, StatusCode::OK);

    // The next login uses the Argon2 hash and leaves it as it is.
    let (status, body) = token(&app, "correct horse").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(stored_hash(&db).await, upgraded);
}

#[tokio::test]
async fn an_imported_password_logs_in_to_the_admin() {
    let (app, db) = site().await;
    let response = app
        .clone()
        .oneshot(
            Request::post("/admin/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("username=ada&password=correct+horse"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert!(stored_hash(&db).await.starts_with("$argon2id$"));
    let dashboard = app
        .clone()
        .oneshot(
            Request::get("/admin/")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dashboard.status(), StatusCode::OK);
}
