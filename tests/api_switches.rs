//! Keeping a model out of the REST API, and turning off the redirect of browsers that open an
//! API address.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use cadmus::{App, AuthConfig, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

mod wallet {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "wallet")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub credits: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "note")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub text: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

async fn app(redirect: bool) -> Router {
    let db = common::database().await;
    let links = Router::new().route("/api/v1/links/{token}", get(|| async { "the linked page" }));
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<wallet::Entity>(ModelOptions::new().label("Wallets").api(false))
        .model::<note::Entity>(ModelOptions::new().label("Notes"))
        .routes(links)
        .browser_redirect(redirect);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    app.router().unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, Option<String>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        String::from_utf8_lossy(&bytes).into_owned(),
        location,
    )
}

async fn token(app: &Router) -> String {
    let (_, body, _) = send(
        app,
        Request::post("/api/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"username": "root", "password": PASSWORD}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    serde_json::from_str::<Value>(&body).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn bearer(method: &str, path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(if method == "GET" {
            ""
        } else {
            "{\"credits\": 5}"
        }))
        .unwrap()
}

#[tokio::test]
async fn a_model_kept_out_of_the_api_is_only_in_the_admin() {
    let app = app(true).await;
    let token = token(&app).await;
    // Not even a superuser reaches it through the API.
    for (method, path) in [
        ("GET", "/api/wallet"),
        ("POST", "/api/wallet"),
        ("GET", "/api/wallet/1"),
        ("PATCH", "/api/wallet/1"),
        ("DELETE", "/api/wallet/1"),
    ] {
        let (status, body, _) = send(&app, bearer(method, path, &token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
    }
    let (status, _, _) = send(&app, bearer("GET", "/api/note", &token)).await;
    assert_eq!(status, StatusCode::OK);

    let (_, docs, _) = send(&app, bearer("GET", "/api/openapi.json", &token)).await;
    let docs: Value = serde_json::from_str(&docs).unwrap();
    assert!(docs["paths"].get("/api/wallet").is_none());
    assert!(docs["paths"].get("/api/note").is_some());

    // The admin still has it.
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
    let (status, page, _) = send(
        &app,
        Request::get("/admin/wallet")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
}

fn browser_visit(path: &str) -> Request<Body> {
    Request::get(path)
        .header("sec-fetch-mode", "navigate")
        .header(header::ACCEPT, "text/html")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn browsers_are_redirected_from_the_api_unless_it_is_turned_off() {
    let on = app(true).await;
    let (status, _, location) = send(&on, browser_visit("/api/v1/links/abc")).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location.as_deref(), Some("/"));

    let off = app(false).await;
    let (status, body, _) = send(&off, browser_visit("/api/v1/links/abc")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "the linked page");
}
