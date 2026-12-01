//! Authentication of the app's own (`authenticate_with`), such as API keys in a format of its
//! own, in front of the built-in login tokens and keys.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use cadmus::{
    Access, Action, AdminError, App, AuthConfig, Authenticated, CurrentUser, ModelOptions,
    create_superuser,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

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

/// What the app looked up about a key, for its handlers.
#[derive(Debug)]
struct KeyInfo {
    id: u32,
    family: &'static str,
}

async fn whoami(user: CurrentUser) -> String {
    match user.data::<KeyInfo>() {
        Some(key) => format!("{} key {} ({})", user.username(), key.id, key.family),
        None => user.username().to_owned(),
    }
}

async fn app() -> Router {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<note::Entity>(ModelOptions::new().label("Notes"))
        .routes(Router::new().route("/v1/whoami", get(whoami)))
        .authenticate_with(|request| async move {
            let Some(key) = request
                .headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
            else {
                return Ok(None);
            };
            Ok(match key {
                // A key of an existing account, with what the handler needs to know.
                "sk_root" => Some(Authenticated::account("root").data(KeyInfo {
                    id: 7,
                    family: "vision",
                })),
                // A service that is not an account, allowed to read notes only.
                "sk_reader" => Some(
                    Authenticated::account("svc-reader")
                        .access(Access::none().grant("note", Action::View)),
                ),
                "sk_blocked" => {
                    return Err(AdminError::Forbidden(
                        "this key may not be used from here".into(),
                    ));
                }
                _ => None,
            })
        });
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    app.router().unwrap()
}

async fn send(app: &Router, method: &str, path: &str, auth: (&str, &str)) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(auth.0, auth.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(if method == "POST" {
            json!({"text": "hi"}).to_string()
        } else {
            String::new()
        }))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn keys_of_the_app_act_as_their_account() {
    let app = app().await;
    let key = ("x-api-key", "sk_root");
    let (status, body) = send(&app, "POST", "/api/note", key).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = send(&app, "GET", "/v1/whoami", key).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body, "root key 7 (vision)",
        "the handler sees what was looked up"
    );
}

#[tokio::test]
async fn a_key_can_have_permissions_of_its_own() {
    let app = app().await;
    let key = ("x-api-key", "sk_reader");
    let (status, body) = send(&app, "GET", "/api/note", key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&app, "POST", "/api/note", key).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, body) = send(&app, "GET", "/v1/whoami", key).await;
    assert_eq!(body, "svc-reader");
}

#[tokio::test]
async fn refusals_are_kept_and_other_requests_go_to_the_built_in_checks() {
    let app = app().await;
    let (status, body) = send(&app, "GET", "/api/note", ("x-api-key", "sk_blocked")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("may not be used from here"), "{body}");
    // Not one of the app's keys, nor a valid built-in one.
    let (status, _) = send(&app, "GET", "/api/note", ("x-api-key", "sk_unknown")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Login tokens work as before.
    let (_, body) = {
        let request = Request::post("/api/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"username": "root", "password": PASSWORD}).to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let token = format!("Bearer {}", body["access_token"].as_str().unwrap());
    let (status, body) = send(&app, "GET", "/v1/whoami", ("authorization", &token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "root");
}
