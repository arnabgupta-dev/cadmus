//! Messages of the app's own, from templates, sent through its mailer by handlers (`Mail`)
//! and by jobs, tasks and commands (`App::mail`).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use cadmus::routing::{ApiRoutes, post as api_post};
use cadmus::{AdminError, ApiResult, App, AuthConfig, Email, EmailTemplates, Mail, Mailer};
use serde_json::json;
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

#[derive(Clone, Default)]
struct Outbox(Arc<Mutex<Vec<Email>>>);

#[async_trait]
impl Mailer for Outbox {
    async fn send(&self, email: Email) -> Result<(), AdminError> {
        self.0.lock().unwrap().push(email);
        Ok(())
    }
}

async fn shipped(mail: Mail) -> ApiResult<StatusCode> {
    mail.send_template(
        "orders/shipped",
        "ada@example.com",
        json!({"order": {"id": 42, "items": ["tea", "cups"]}}),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[tokio::test]
async fn handlers_and_jobs_send_messages_from_templates() {
    let templates = EmailTemplates::new()
        .add_file("base.html", "<div>{% block body %}{% endblock %}</div>")
        .unwrap()
        .add(
            "orders/shipped",
            "Order {{ order.id }} is on its way",
            "Order {{ order.id }}: {{ order.items | join(', ') }}.",
            Some("{% extends 'base.html' %}{% block body %}{% for item in order.items %}<li>{{ item }}</li>{% endfor %}{% endblock %}"),
        )
        .unwrap();
    let outbox = Outbox::default();
    let db = common::database().await;
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .mailer(outbox.clone())
        .email_templates(templates)
        .routes(Router::new().route("/api/shop/shipped", post(shipped)))
        .api_routes(ApiRoutes::new().route("/api/shop/resent", api_post(shipped)));
    app.migrate().await.unwrap();
    let router = app.router().unwrap();

    for path in ["/api/shop/shipped", "/api/shop/resent"] {
        let response = router
            .clone()
            .oneshot(Request::post(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{path}");
    }
    {
        let mut sent = outbox.0.lock().unwrap();
        assert_eq!(sent.len(), 2, "one message from each route");
        assert_eq!(sent[0].subject, sent[1].subject);
        sent.truncate(1);
    }
    let sent = outbox.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "ada@example.com");
    assert_eq!(sent[0].subject, "Order 42 is on its way");
    assert_eq!(sent[0].text, "Order 42: tea, cups.");
    assert_eq!(
        sent[0].html.as_deref(),
        Some("<div><li>tea</li><li>cups</li></div>")
    );

    // Outside a request, as a job would.
    let mail = app.mail();
    let email = mail
        .render(
            "orders/shipped",
            "bo@example.com",
            json!({"order": {"id": 7, "items": []}}),
        )
        .unwrap();
    mail.send(email).await.unwrap();
    assert_eq!(outbox.0.lock().unwrap()[1].subject, "Order 7 is on its way");
    // A message that does not exist is an error, not an empty e-mail.
    assert!(
        mail.send_template("nope", "a@b.c", json!({}))
            .await
            .is_err()
    );
}
