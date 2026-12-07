//! Traces sent to an OpenTelemetry collector, with the `otel` feature.
#![cfg(feature = "otel")]

use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use cadmus::{App, AuthConfig};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
/// The caller's trace, as a `traceparent` header carries it.
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT: &str = "00f067aa0ba902b7";

/// A collector of our own, on a runtime of its own: it keeps what it is sent.
fn collector() -> (String, Arc<Mutex<Vec<Bytes>>>) {
    let received = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&received);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            let app = Router::new().route(
                "/v1/traces",
                post(move |body: Bytes| {
                    let kept = Arc::clone(&kept);
                    async move {
                        kept.lock().unwrap().push(body);
                        ([("content-type", "application/x-protobuf")], Bytes::new())
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
    });
    (format!("http://{}", rx.recv().unwrap()), received)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_sent_as_spans_of_the_callers_trace() {
    let (endpoint, received) = collector();
    // SAFETY: this test binary has this one test, and nothing else reads the environment yet.
    unsafe {
        std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint);
        std::env::set_var("OTEL_SERVICE_NAME", "otel-test-shop");
    }
    let db = common::database().await;
    let router: Arc<OnceLock<Router>> = Arc::default();
    let shared = Arc::clone(&router);
    // The route queries the database and, with an e-mail service compiled in, sends a
    // message through one standing in on this machine: each call gets a span of its own.
    let queried = db.clone();
    #[cfg(feature = "resend")]
    let mailer = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let stand =
                Router::new().fallback(|| async { axum::Json(serde_json::json!({"id": "m1"})) });
            axum::serve(listener, stand).await.unwrap();
        });
        Arc::new(
            cadmus::HttpMailer::new(
                &format!("resend://re_key?endpoint=http://{address}"),
                "Shop <noreply@shop.example.com>",
            )
            .unwrap(),
        )
    };
    let hello = get(move || {
        let db = queried.clone();
        #[cfg(feature = "resend")]
        let mailer = Arc::clone(&mailer);
        async move {
            sea_orm::ConnectionTrait::execute_unprepared(&db, "SELECT 1")
                .await
                .unwrap();
            #[cfg(feature = "resend")]
            cadmus::Mailer::send(
                &*mailer,
                cadmus::Email {
                    to: "ada@example.com".into(),
                    subject: "Hello".into(),
                    text: "Hello".into(),
                    html: None,
                },
            )
            .await
            .unwrap();
            "hello"
        }
    });
    let app = App::new(db, AuthConfig::new(SECRET).unwrap())
        .routes(Router::new().route("/hello/{name}", hello))
        .command("probe", "Sends a request through the app", move |_ctx| {
            let router = Arc::clone(&shared);
            async move {
                let response = router
                    .get()
                    .unwrap()
                    .clone()
                    .oneshot(
                        Request::get("/hello/ada")
                            .header("traceparent", format!("00-{TRACE_ID}-{PARENT}-01"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                Ok(())
            }
        });
    router.set(app.router().unwrap()).unwrap();
    // The command sets the exporter up, and sends what is left when it ends.
    app.run_from(["shop", "probe"]).await.unwrap();

    let sent = received.lock().unwrap().concat();
    assert!(!sent.is_empty(), "nothing reached the collector");
    assert!(
        contains(&sent, b"GET /hello/{name}"),
        "the span is named after the route"
    );
    assert!(contains(&sent, b"otel-test-shop"), "the service is named");
    assert!(
        contains(&sent, &hex(TRACE_ID)),
        "the caller's trace is followed"
    );
    assert!(contains(&sent, &hex(PARENT)), "under the caller's span");
    assert!(contains(&sent, b"http.response.status_code"));
    // The query, as a client span of the database.
    assert!(contains(&sent, b"db.system"), "the query has a span");
    assert!(contains(&sent, b"sea_orm."), "named by SeaORM");
    #[cfg(feature = "resend")]
    {
        assert!(
            contains(&sent, b"url.full"),
            "the e-mail service call has a span"
        );
        assert!(contains(&sent, b"/emails"));
        assert!(
            !contains(&sent, b"endpoint="),
            "no query string is recorded"
        );
    }
}
