//! Write-only and encrypted fields: set through forms and the REST API, never shown or
//! returned, and, when encrypted, stored sealed to their row with keys that rotate.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, FieldCipher, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod provider {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "provider")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        /// Encrypted.
        pub api_secret: String,
        /// Write-only, stored as it is.
        pub webhook: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const OLD_KEY: &str = "old encryption key, at least 32 bytes long";
const NEW_KEY: &str = "new encryption key, at least 32 bytes long";
const PASSWORD: &str = "correct horse battery staple";

fn options() -> ModelOptions {
    ModelOptions::new()
        .label("Providers")
        .encrypted_fields(["api_secret"])
        .write_only_fields(["webhook"])
}

fn build(db: &DatabaseConnection, keys: &[&str]) -> App {
    App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .audit_log()
        .encryption_keys(keys)
        .unwrap()
        .model::<provider::Entity>(options())
}

async fn site() -> (Router, DatabaseConnection, String) {
    let db = common::database().await;
    let app = build(&db, &[OLD_KEY]);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let (_, body) = call(
        &router,
        "POST",
        "/api/auth/token",
        None,
        Some(json!({"username": "root", "password": PASSWORD})),
    )
    .await;
    let token = body["access_token"].as_str().unwrap().to_owned();
    (router, db, token)
}

async fn stored(db: &DatabaseConnection, id: i32) -> provider::Model {
    provider::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

fn plain(model: &provider::Model, keys: &[&str]) -> String {
    FieldCipher::new(keys)
        .unwrap()
        .decrypt(provider::Column::ApiSecret, model.id, &model.api_secret)
        .unwrap()
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// Logs in to the admin: `(cookie, csrf token)`.
async fn admin(app: &Router) -> (String, String) {
    let response = app
        .clone()
        .oneshot(
            Request::post("/admin/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "username=root&password={}",
                    PASSWORD.replace(' ', "+")
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = page(app, "/admin/provider/new", &cookie).await.1;
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("a CSRF token") + marker.len();
    let csrf = html[start..].split('"').next().unwrap().to_owned();
    (cookie, csrf)
}

async fn page(app: &Router, path: &str, cookie: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn post_form(app: &Router, path: &str, cookie: &str, body: String) -> StatusCode {
    app.clone()
        .oneshot(
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn the_api_takes_write_only_values_and_never_gives_them_back() {
    let (app, db, token) = site().await;
    let (status, body) = call(
        &app,
        "POST",
        "/api/provider",
        Some(&token),
        Some(json!({"name": "Acme", "api_secret": "sk-live-123", "webhook": "whsec-9"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "Acme");
    assert!(
        body.get("api_secret").is_none() && body.get("webhook").is_none(),
        "{body}"
    );
    let id = body["id"].as_i64().unwrap() as i32;

    // Stored sealed (the encrypted one) and as given (the write-only one).
    let row = stored(&db, id).await;
    assert!(row.api_secret.starts_with("enc:v1:"), "{}", row.api_secret);
    assert!(!row.api_secret.contains("sk-live-123"));
    assert_eq!(plain(&row, &[OLD_KEY]), "sk-live-123");
    assert_eq!(row.webhook.as_deref(), Some("whsec-9"));

    // Never read back: not one row, not a list, not a search, sort or filter.
    let (_, one) = call(
        &app,
        "GET",
        &format!("/api/provider/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert!(
        one.get("api_secret").is_none() && one.get("webhook").is_none(),
        "{one}"
    );
    let (_, list) = call(&app, "GET", "/api/provider", Some(&token), None).await;
    assert!(
        !list.to_string().contains("whsec") && !list.to_string().contains("enc:v1"),
        "{list}"
    );
    let (_, found) = call(&app, "GET", "/api/provider?q=whsec", Some(&token), None).await;
    assert_eq!(found["meta"]["total"], 0, "{found}");
    for path in [
        "/api/provider?webhook=whsec-9",
        "/api/provider?sort=api_secret",
    ] {
        let (status, body) = call(&app, "GET", path, Some(&token), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
    }

    // Left out of a PATCH or a PUT, they are kept; given, replaced; null clears.
    let (status, body) = call(
        &app,
        "PATCH",
        &format!("/api/provider/{id}"),
        Some(&token),
        Some(json!({"name": "Acme Ltd"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &app,
        "PUT",
        &format!("/api/provider/{id}"),
        Some(&token),
        Some(json!({"name": "Acme plc"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = stored(&db, id).await;
    assert_eq!(
        (row.name.as_str(), plain(&row, &[OLD_KEY]).as_str()),
        ("Acme plc", "sk-live-123")
    );
    assert_eq!(row.webhook.as_deref(), Some("whsec-9"));
    let (status, body) = call(
        &app,
        "PATCH",
        &format!("/api/provider/{id}"),
        Some(&token),
        Some(json!({"api_secret": "sk-live-456", "webhook": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = stored(&db, id).await;
    assert_eq!(plain(&row, &[OLD_KEY]), "sk-live-456");
    assert_eq!(row.webhook, None);

    // The audit log says they changed, never to what.
    let (_, history) = call(
        &app,
        "GET",
        &format!("/api/provider/{id}/history"),
        Some(&token),
        None,
    )
    .await;
    let text = history.to_string();
    assert!(
        text.contains("api_secret") && text.contains("(hidden)"),
        "{text}"
    );
    assert!(
        !text.contains("sk-live") && !text.contains("whsec") && !text.contains("enc:v1"),
        "{text}"
    );

    // The documentation offers them as input only.
    let (_, docs) = call(&app, "GET", "/api/openapi.json", Some(&token), None).await;
    let schemas = &docs["components"]["schemas"];
    assert!(
        schemas["Provider"]["properties"]
            .get("api_secret")
            .is_none(),
        "{}",
        schemas["Provider"]
    );
    let input = schemas
        .as_object()
        .unwrap()
        .iter()
        .find(|(name, _)| name.starts_with("ProviderCreate") || name.as_str() == "ProviderInput")
        .unwrap()
        .1;
    assert_eq!(
        input["properties"]["api_secret"]["writeOnly"], true,
        "{input}"
    );
    assert_eq!(
        schemas["ProviderPatch"]["properties"]["webhook"]["writeOnly"],
        true
    );
}

#[tokio::test]
async fn the_admin_form_says_a_value_is_saved_and_keeps_it_unless_replaced() {
    let (app, db, token) = site().await;
    let (_, body) = call(
        &app,
        "POST",
        "/api/provider",
        Some(&token),
        Some(json!({"name": "Acme", "api_secret": "sk-live-123", "webhook": "whsec-9"})),
    )
    .await;
    let id = body["id"].as_i64().unwrap() as i32;
    let (cookie, csrf) = admin(&app).await;

    let (status, form) = page(&app, &format!("/admin/provider/{id}"), &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        form.contains(r#"name="api_secret" type="password" value="""#),
        "{form}"
    );
    assert!(form.contains("A value is saved"), "{form}");
    assert!(form.contains(r#"name="webhook__unset""#), "{form}");
    assert!(
        !form.contains("sk-live") && !form.contains("whsec") && !form.contains("enc:v1"),
        "{form}"
    );
    let (_, list) = page(&app, "/admin/provider", &cookie).await;
    assert!(
        !list.contains("whsec") && !list.contains("enc:v1"),
        "{list}"
    );

    // Empty boxes keep what is saved.
    let status = post_form(
        &app,
        &format!("/admin/provider/{id}"),
        &cookie,
        format!("_csrf={csrf}&name=Acme+Ltd&api_secret=&webhook="),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let row = stored(&db, id).await;
    assert_eq!(
        (row.name.as_str(), plain(&row, &[OLD_KEY]).as_str()),
        ("Acme Ltd", "sk-live-123")
    );
    assert_eq!(row.webhook.as_deref(), Some("whsec-9"));

    // A typed value replaces it; the remove box clears it.
    let status = post_form(
        &app,
        &format!("/admin/provider/{id}"),
        &cookie,
        format!("_csrf={csrf}&name=Acme+Ltd&api_secret=sk-new&webhook=&webhook__unset=true"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let row = stored(&db, id).await;
    assert_eq!(plain(&row, &[OLD_KEY]), "sk-new");
    assert_eq!(row.webhook, None);
    let (_, form) = page(&app, &format!("/admin/provider/{id}"), &cookie).await;
    assert!(
        !form.contains(r#"name="webhook__unset""#),
        "nothing left to remove"
    );

    // A new record from the admin is sealed for its own row.
    let status = post_form(
        &app,
        "/admin/provider/new",
        &cookie,
        format!("_csrf={csrf}&name=Beta&api_secret=sk-beta&webhook="),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let beta = provider::Entity::find()
        .filter(provider::Column::Name.eq("Beta"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plain(&beta, &[OLD_KEY]), "sk-beta");
    assert_eq!(beta.webhook, None);
}

#[tokio::test]
async fn a_sealed_value_copied_to_another_row_does_not_open() {
    let (app, db, token) = site().await;
    for name in ["A", "B"] {
        call(
            &app,
            "POST",
            "/api/provider",
            Some(&token),
            Some(json!({"name": name, "api_secret": format!("secret-{name}")})),
        )
        .await;
    }
    let a = stored(&db, 1).await;
    provider::Entity::update_many()
        .col_expr(
            provider::Column::ApiSecret,
            Expr::value(a.api_secret.clone()),
        )
        .filter(provider::Column::Id.eq(2))
        .exec(&db)
        .await
        .unwrap();
    let b = stored(&db, 2).await;
    let cipher = FieldCipher::new([OLD_KEY]).unwrap();
    assert!(
        cipher
            .decrypt(provider::Column::ApiSecret, 2, &b.api_secret)
            .is_err()
    );
    assert_eq!(
        cipher
            .decrypt(provider::Column::ApiSecret, 1, &a.api_secret)
            .unwrap(),
        "secret-A"
    );
    // Values the project's own code writes are sealed the same way.
    let sealed = cipher.encrypt(provider::Column::ApiSecret, 2, "secret-B");
    assert_eq!(
        cipher
            .decrypt(provider::Column::ApiSecret, 2, &sealed)
            .unwrap(),
        "secret-B"
    );
}

#[tokio::test]
async fn reencrypt_moves_every_value_to_the_first_key() {
    let (app, db, token) = site().await;
    for name in ["A", "B"] {
        call(
            &app,
            "POST",
            "/api/provider",
            Some(&token),
            Some(json!({"name": name, "api_secret": format!("secret-{name}")})),
        )
        .await;
    }
    // A value from before the column was encrypted, written as plain text.
    provider::Entity::update_many()
        .col_expr(provider::Column::ApiSecret, Expr::value("legacy-plain"))
        .filter(provider::Column::Id.eq(2))
        .exec(&db)
        .await
        .unwrap();

    // A new key first; the old one still opens what it sealed.
    build(&db, &[NEW_KEY, OLD_KEY])
        .run_from(["app", "reencrypt"])
        .await
        .unwrap();
    let cipher = FieldCipher::new([NEW_KEY]).unwrap();
    for (id, expected) in [(1, "secret-A"), (2, "legacy-plain")] {
        let row = stored(&db, id).await;
        assert!(!cipher.is_outdated(&row.api_secret), "{}", row.api_secret);
        assert_eq!(plain(&row, &[NEW_KEY]), expected);
    }
    // Run again, it has nothing to do.
    build(&db, &[NEW_KEY])
        .run_from(["app", "reencrypt"])
        .await
        .unwrap();
    assert_eq!(plain(&stored(&db, 1).await, &[NEW_KEY]), "secret-A");
}

#[tokio::test]
async fn encrypted_fields_need_keys_and_stay_out_of_what_shows_values() {
    let db = common::database().await;
    let no_keys =
        App::new(db.clone(), AuthConfig::new(SECRET).unwrap()).model::<provider::Entity>(options());
    let error = no_keys.router().expect_err("refused").to_string();
    assert!(error.contains("no encryption keys"), "{error}");

    let shown = App::new(db.clone(), AuthConfig::new(SECRET).unwrap()).model::<provider::Entity>(
        ModelOptions::new()
            .write_only_fields(["webhook"])
            .list_display(["name", "webhook"]),
    );
    let error = shown.router().expect_err("refused").to_string();
    assert!(error.contains("list_display"), "{error}");

    let missing = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<provider::Entity>(ModelOptions::new().write_only_fields(["nope"]));
    assert!(
        missing
            .router()
            .expect_err("refused")
            .to_string()
            .contains("no such column")
    );
}
