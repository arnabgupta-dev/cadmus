//! What a request costs inside the process, without a network: plain axum against the same
//! route through Cadmus, and the main kinds of request. For catching regressions between
//! commits (`cargo bench -p cadmus-bench`); `cadmus-bench run` measures latency under load.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use cadmus_bench::app;
use criterion::{Criterion, criterion_group, criterion_main};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn send(router: &Router, request: Request<Body>) -> Vec<u8> {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("routers do not fail");
    assert!(response.status().is_success() || response.status().is_redirection());
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

fn overhead(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (bare, cadmus, token, cookie) = runtime.block_on(async {
        // One connection: each pooled connection to `:memory:` would be a database of its own.
        let db = app::connect("sqlite::memory:", 1).await.unwrap();
        let cadmus = app::app(&db, 1_000).await.unwrap().router().unwrap();
        let login = format!(
            r#"{{"username": "{}", "password": "{}"}}"#,
            app::USERNAME,
            app::PASSWORD
        );
        let reply = send(
            &cadmus,
            Request::post("/api/auth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(login))
                .unwrap(),
        )
        .await;
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        let token = reply["token"]
            .as_str()
            .or_else(|| reply["access_token"].as_str())
            .unwrap()
            .to_owned();
        let form = format!(
            "username={}&password={}",
            app::USERNAME,
            app::PASSWORD.replace(' ', "+")
        );
        let response = cadmus
            .clone()
            .oneshot(
                Request::post("/admin/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with("admin_token="))
            .and_then(|v| v.split(';').next())
            .unwrap()
            .to_owned();
        (app::bare(), cadmus, token, cookie)
    });

    let mut group = c.benchmark_group("per request");
    group.bench_function("plain axum route", |b| {
        b.to_async(&runtime).iter(|| {
            send(
                &bare,
                Request::get("/bench/hello").body(Body::empty()).unwrap(),
            )
        });
    });
    group.bench_function("same route through Cadmus", |b| {
        b.to_async(&runtime).iter(|| {
            send(
                &cadmus,
                Request::get("/bench/hello").body(Body::empty()).unwrap(),
            )
        });
    });
    group.bench_function("API page of 25 items", |b| {
        b.to_async(&runtime).iter(|| {
            send(
                &cadmus,
                Request::get("/api/item?per_page=25")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
        });
    });
    group.bench_function("admin list page", |b| {
        b.to_async(&runtime).iter(|| {
            send(
                &cadmus,
                Request::get("/admin/item")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
        });
    });
    group.finish();
}

criterion_group!(benches, overhead);
criterion_main!(benches);
