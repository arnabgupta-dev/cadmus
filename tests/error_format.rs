//! A site's own shape for JSON errors (`App::error_format`), and details on custom errors.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use cadmus::{AdminError, ApiResult, App, AuthConfig, ModelOptions};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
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

const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn short() -> AdminError {
    AdminError::custom(
        StatusCode::PAYMENT_REQUIRED,
        "insufficient_credits",
        "not enough credits",
    )
    .with_details(json!({"needed": 12, "available": 3}))
}

async fn credits() -> ApiResult<Json<u8>> {
    Err(short().into())
}

async fn plain() -> Result<String, AdminError> {
    Err(short())
}

/// The shape of the Django REST framework: `{"detail", "code"}` plus the details.
fn drf(error: &cadmus::ErrorReply<'_>) -> Value {
    let mut body = error.details.clone();
    body.insert("detail".into(), error.message.into());
    body.insert("code".into(), error.code.into());
    if let Some(field) = error.field {
        body.insert(
            "errors".into(),
            json!([{ "field": field, "detail": error.message }]),
        );
    }
    Value::Object(body)
}

async fn app(format: bool) -> Router {
    let db = common::database().await;
    let routes = Router::new()
        // Outside the API path: JSON because the handler returns `ApiError`.
        .route("/v1/credits", get(credits))
        .route("/v1/plain", get(plain))
        .route("/api/shop/credits", get(credits));
    let mut app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<note::Entity>(ModelOptions::new().label("Notes"))
        .routes(routes);
    if format {
        app = app.error_format(drf);
    }
    app.migrate().await.unwrap();
    app.router().unwrap()
}

async fn send(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
async fn details_go_next_to_the_error_by_default() {
    let app = app(false).await;
    let (status, body) = send(&app, "GET", "/v1/credits", None).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        body,
        json!({
            "error": {"code": "insufficient_credits", "message": "not enough credits", "field": null},
            "needed": 12,
            "available": 3,
        })
    );
    // The built-in shape is unchanged for errors without details.
    let (status, body) = send(&app, "GET", "/api/a/b/c/d", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test]
async fn the_site_format_is_used_for_every_json_error() {
    let app = app(true).await;

    // Your own handlers, inside and outside the API path.
    for path in ["/v1/credits", "/api/shop/credits"] {
        let (status, body) = send(&app, "GET", path, None).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{path}");
        assert_eq!(
            body,
            json!({"detail": "not enough credits", "code": "insufficient_credits", "needed": 12, "available": 3}),
            "{path}"
        );
    }

    // Unknown URLs and wrong methods under the API path.
    let (status, body) = send(&app, "GET", "/api/a/b/c/d", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
    assert!(body.get("error").is_none(), "{body}");
    let (status, body) = send(&app, "DELETE", "/api/note", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["code"], "method_not_allowed");

    // Cadmus's own errors, with the field at fault.
    let (status, body) = send(&app, "GET", "/api/note", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthorized");
    let (status, body) = send(
        &app,
        "POST",
        "/api/auth/token",
        Some(json!({"username": "nobody"})),
    )
    .await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(body.get("code").is_some(), "{body}");
    assert!(body.get("error").is_none(), "{body}");
}

#[tokio::test]
async fn errors_that_are_not_json_are_left_alone() {
    let app = app(true).await;
    // Outside the API path, a handler returning `AdminError` answers in plain text.
    let (status, body) = send(&app, "GET", "/v1/plain", None).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(body, Value::String("not enough credits".into()));
}
