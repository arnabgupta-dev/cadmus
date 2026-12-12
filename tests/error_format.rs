//! A site's own shape for JSON errors (`App::error_format`), and details on custom errors.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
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
const PASSWORD: &str = "a long enough password";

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

/// Another common shape: `{"detail", "code"}` plus the details.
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

#[derive(serde::Deserialize)]
struct Order {
    #[allow(dead_code)]
    quantity: u32,
}

async fn order(Json(_): Json<Order>) -> ApiResult<Json<u8>> {
    Ok(Json(1))
}

async fn app(format: bool) -> Router {
    let db = common::database().await;
    let routes = Router::new()
        // Outside the API path: JSON because the handler returns `ApiError`.
        .route("/v1/credits", get(credits))
        .route("/v1/plain", get(plain))
        .route("/v1/order", post(order))
        .route("/api/shop/credits", get(credits))
        .route("/api/shop/order", post(order));
    let mut app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<note::Entity>(ModelOptions::new().label("Notes"))
        .routes(routes);
    if format {
        app = app.error_format(drf);
    }
    app.migrate().await.unwrap();
    common::create_staff(&db, "staff", PASSWORD).await;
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

/// Sends `body` as it is, with `content_type` if given, and a bearer token if given.
async fn raw(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let kind = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        kind,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
async fn bodies_paths_and_queries_that_cannot_be_read_are_refused_in_json() {
    const JSON: Option<&str> = Some("application/json");
    for format in [false, true] {
        let app = app(format).await;
        let (_, body) = send(
            &app,
            "POST",
            "/api/auth/token",
            Some(json!({"username": "staff", "password": PASSWORD})),
        )
        .await;
        let token = body["access_token"].as_str().unwrap().to_owned();
        let token = Some(token.as_str());
        let cases = [
            // Cadmus's own endpoints: a missing field, broken JSON, no content type.
            (
                "POST",
                "/api/auth/me/password",
                token,
                JSON,
                r#"{"current":"x"}"#,
                422,
                "invalid_body",
            ),
            (
                "POST",
                "/api/auth/me/password",
                token,
                JSON,
                "{not json",
                400,
                "bad_request",
            ),
            (
                "POST",
                "/api/auth/me/password",
                token,
                None,
                "{}",
                415,
                "unsupported_media_type",
            ),
            (
                "POST",
                "/api/auth/refresh",
                None,
                JSON,
                "{}",
                422,
                "invalid_body",
            ),
            (
                "DELETE",
                "/api/auth/me/api-keys/abc",
                token,
                None,
                "",
                400,
                "bad_request",
            ),
            (
                "GET",
                "/api/note?page=abc",
                token,
                None,
                "",
                400,
                "bad_request",
            ),
            // A project's own handler under the API path.
            (
                "POST",
                "/api/shop/order",
                None,
                JSON,
                r#"{"quantity":-1}"#,
                422,
                "invalid_body",
            ),
        ];
        for (method, path, token, content_type, sent, status, code) in cases {
            let (got, kind, body) = raw(&app, method, path, token, content_type, sent).await;
            let case = format!("{method} {path} {sent:?} (format: {format})");
            assert_eq!(got.as_u16(), status, "{case}: {body}");
            assert_eq!(kind.as_deref(), Some("application/json"), "{case}");
            let (code_at, message) = if format {
                (&body["code"], &body["detail"])
            } else {
                (&body["error"]["code"], &body["error"]["message"])
            };
            assert_eq!(code_at, code, "{case}: {body}");
            assert!(
                message.as_str().is_some_and(|m| !m.is_empty()),
                "{case}: {body}"
            );
        }
        // Outside the API path, the project's own handler answers as axum does.
        let (status, kind, _) = raw(&app, "POST", "/v1/order", None, JSON, "{}").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(kind.unwrap().starts_with("text/plain"));
    }
}
