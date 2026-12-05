//! Metrics for Prometheus: the framework's own, the project's, and who may read them.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use cadmus::settings::{Rate, RateLimitSettings};
use cadmus::{App, AuthConfig, Job, ModelOptions, metrics};
use http_body_util::BodyExt;
use sea_orm::DatabaseConnection;
use tower::ServiceExt;

mod common;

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

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const TOKEN: &str = "scrape-me-please";

fn app(db: &DatabaseConnection) -> App {
    app_with(db, AuthConfig::new(SECRET).unwrap())
}

fn app_with(db: &DatabaseConnection, auth: AuthConfig) -> App {
    let routes = Router::new().route(
        "/orders/{id}",
        get(|| async {
            metrics::counter("test_orders_viewed_total", "Orders viewed")
                .with(&[("source", "web")])
                .inc();
            "an order"
        }),
    );
    App::new(db.clone(), auth)
        .model::<note::Entity>(ModelOptions::new())
        .routes(routes)
        .job(Job::every(
            "tidy",
            Duration::from_secs(3600),
            |_ctx| async { Ok(()) },
        ))
}

async fn get_path(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::get(path).header("X-Forwarded-For", "203.0.113.9");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn requests_jobs_and_the_projects_own_are_counted() {
    let db = common::database().await;
    let app = app(&db).metrics("/metrics").metrics_token(TOKEN);
    app.migrate().await.unwrap();
    app.run_job("tidy").await.unwrap();
    let router = app.router().unwrap();
    for id in [1, 2, 3] {
        let (status, _) = get_path(&router, &format!("/orders/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _) = get_path(&router, "/api/note", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Only with the token.
    let (status, body) = get_path(&router, "/metrics", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!body.contains("http_requests_total"));
    let (status, _) = get_path(&router, "/metrics", Some("wrong")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, text) = get_path(&router, "/metrics", Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "{text}");

    // Routes by pattern, so each id is not a series of its own.
    let line = |prefix: &str| {
        text.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} in\n{text}"))
            .to_owned()
    };
    assert!(
        line(r#"http_requests_total{method="GET",route="/orders/{id}",status="200"}"#)
            .ends_with(" 3")
    );
    assert!(!text.contains("/orders/1"));
    line(r#"http_requests_total{method="GET",route="/api/"#);
    line(r#"http_request_duration_seconds_bucket{method="GET",route="/orders/{id}",le="+Inf"} 3"#);
    line("# TYPE http_request_duration_seconds histogram");
    line(r#"test_orders_viewed_total{source="web"} 3"#);
    line(r#"cadmus_job_runs_total{job="tidy",status="succeeded"} 1"#);
    line(r#"cadmus_job_duration_seconds_count{job="tidy"} 1"#);
    line(r#"cadmus_db_connections{state="idle"}"#);
    line(&format!(
        r#"cadmus_info{{version="{}"}} 1"#,
        env!("CARGO_PKG_VERSION")
    ));
    line("process_start_time_seconds ");
    line("http_requests_in_flight ");
}

#[tokio::test]
async fn scrapers_are_not_rate_limited_and_paths_are_checked() {
    let db = common::database().await;
    let auth = AuthConfig::new(SECRET)
        .unwrap()
        .client_ip_header("X-Forwarded-For")
        .unwrap();
    let limited = app_with(&db, auth)
        .metrics("/internal/metrics")
        .rate_limit(RateLimitSettings {
            anonymous: Rate::per_minute(1),
            ..Default::default()
        });
    limited.migrate().await.unwrap();
    let router = limited.router().unwrap();
    for _ in 0..3 {
        let (status, body) = get_path(&router, "/internal/metrics", None).await;
        assert_eq!(status, StatusCode::OK, "no token set: open; {body}");
    }
    let (_, _) = get_path(&router, "/api/openapi.json", None).await;
    let (status, _) = get_path(&router, "/api/openapi.json", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    for bad in ["metrics", "/admin/metrics", "/api/metrics", "/api"] {
        let refused = app(&db)
            .metrics(bad)
            .router()
            .expect_err("refused")
            .to_string();
        assert!(refused.contains("outside the admin"), "{bad}: {refused}");
    }
}

#[tokio::test]
async fn made_up_methods_share_one_series_and_dropped_requests_leave_the_count() {
    let db = common::database().await;
    let slow = Router::new().route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            "never"
        }),
    );
    let app = app(&db)
        .routes(slow)
        .metrics("/metrics")
        .metrics_token(TOKEN);
    app.migrate().await.unwrap();
    let router = app.router().unwrap();
    for n in 0..20 {
        let method = axum::http::Method::from_bytes(format!("MADEUP{n}").as_bytes()).unwrap();
        let request = Request::builder()
            .method(method)
            .uri("/orders/1")
            .header("X-Forwarded-For", "203.0.113.10")
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(request).await.unwrap();
    }

    // A client that goes away before the answer.
    let gone = tokio::spawn(
        router
            .clone()
            .oneshot(Request::get("/slow").body(Body::empty()).unwrap()),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    gone.abort();
    let _ = gone.await;

    let (_, text) = get_path(&router, "/metrics", Some(TOKEN)).await;
    assert!(!text.contains("MADEUP"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("http_requests_total{method=\"other\"")),
        "{text}"
    );
    // Once other tests' requests are done, only the scrape itself is being answered: the
    // request whose client went away is not counted for ever.
    let mut in_flight = f64::MAX;
    for _ in 0..100 {
        let (_, text) = get_path(&router, "/metrics", Some(TOKEN)).await;
        in_flight = text
            .lines()
            .find_map(|l| l.strip_prefix("http_requests_in_flight "))
            .unwrap()
            .parse()
            .unwrap();
        if in_flight <= 1.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(in_flight <= 1.0, "{in_flight}");
}
