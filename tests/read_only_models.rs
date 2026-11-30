//! Read-only models and locked rows: nobody, superusers included, changes them through the
//! admin or the REST API, while the project's own code still can.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod ledger {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "ledger")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub amount: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod price {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "price")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub cents: i32,
        pub in_effect: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

async fn site() -> (Router, DatabaseConnection, String) {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<ledger::Entity>(ModelOptions::new().label("Ledger").read_only())
        .model::<price::Entity>(
            ModelOptions::new()
                .label("Prices")
                .action("raise", "Raise", |_ids| async { Ok(()) })
                .locked_when(|row| row.get("in_effect") == Some(&Value::Bool(true))),
        );
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    // The project's own code still writes both.
    for amount in [100, -40] {
        ledger::ActiveModel {
            amount: Set(amount),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    for (cents, in_effect) in [(500, true), (700, false)] {
        price::ActiveModel {
            cents: Set(cents),
            in_effect: Set(in_effect),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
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
    let html = page(app, "/admin/price/new", &cookie).await.1;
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
async fn a_read_only_model_is_read_but_never_written_through_the_api() {
    let (app, db, token) = site().await;
    let (status, body) = call(&app, "GET", "/api/ledger", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    let (status, _) = call(&app, "GET", "/api/ledger/1", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);

    // Not even a superuser writes it.
    let refused = [
        call(
            &app,
            "POST",
            "/api/ledger",
            Some(&token),
            Some(json!({"amount": 1})),
        )
        .await,
        call(
            &app,
            "PATCH",
            "/api/ledger/1",
            Some(&token),
            Some(json!({"amount": 1})),
        )
        .await,
        call(
            &app,
            "PUT",
            "/api/ledger/1",
            Some(&token),
            Some(json!({"amount": 1})),
        )
        .await,
        call(&app, "DELETE", "/api/ledger/1", Some(&token), None).await,
    ];
    for (status, body) in refused {
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let row = ledger::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.amount, 100);

    // The API documentation offers reading only.
    let (_, docs) = call(&app, "GET", "/api/openapi.json", Some(&token), None).await;
    let list = &docs["paths"]["/api/ledger"];
    assert!(
        list.get("get").is_some() && list.get("post").is_none(),
        "{list}"
    );
    let one = &docs["paths"]["/api/ledger/{id}"];
    for method in ["put", "patch", "delete"] {
        assert!(one.get(method).is_none(), "{method}: {one}");
    }
    assert!(docs["paths"]["/api/price"].get("post").is_some());
}

#[tokio::test]
async fn a_read_only_model_is_view_only_in_the_admin() {
    let (app, db, _) = site().await;
    let (cookie, csrf) = admin(&app).await;
    let (status, list) = page(&app, "/admin/ledger", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.contains("View only"), "{list}");
    assert!(!list.contains("/admin/ledger/new"), "{list}");
    let (status, _) = page(&app, "/admin/ledger/new", &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, form) = page(&app, "/admin/ledger/1", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!form.contains(">Save</button>"), "{form}");

    let status = post_form(
        &app,
        "/admin/ledger/1",
        &cookie,
        format!("_csrf={csrf}&amount=5"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status = post_form(
        &app,
        "/admin/ledger/1/delete",
        &cookie,
        format!("_csrf={csrf}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(ledger::Entity::find().all(&db).await.unwrap().len(), 2);
}

#[tokio::test]
async fn locked_rows_stay_as_they_are_and_others_can_change() {
    let (app, db, token) = site().await;
    // Row 1 is in effect: locked. Row 2 is not.
    let (status, body) = call(
        &app,
        "PATCH",
        "/api/price/1",
        Some(&token),
        Some(json!({"cents": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("can no longer")
    );
    let (status, _) = call(&app, "DELETE", "/api/price/1", Some(&token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = call(
        &app,
        "PATCH",
        "/api/price/2",
        Some(&token),
        Some(json!({"cents": 750})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // New rows can still be added.
    let (status, body) = call(
        &app,
        "POST",
        "/api/price",
        Some(&token),
        Some(json!({"cents": 900, "in_effect": false})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // In the admin, the locked row is view-only and bulk changes pass it by.
    let (cookie, csrf) = admin(&app).await;
    let (_, form) = page(&app, "/admin/price/1", &cookie).await;
    assert!(!form.contains(">Save</button>"), "{form}");
    assert!(!form.contains("data-confirm=\"confirm-delete\""), "{form}");
    let (_, form) = page(&app, "/admin/price/2", &cookie).await;
    assert!(form.contains(">Save</button>"), "{form}");
    let status = post_form(
        &app,
        "/admin/price/1",
        &cookie,
        format!("_csrf={csrf}&cents=1&in_effect=true"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status = post_form(
        &app,
        "/admin/price/bulk",
        &cookie,
        format!("_csrf={csrf}&action=delete&back=&ids=1&ids=3"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let left: Vec<i32> = price::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(left, vec![1, 2], "the locked row stays, the other goes");
    let one = price::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(one.cents, 500);
}
