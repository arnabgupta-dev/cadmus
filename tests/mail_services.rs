//! E-mail through services' HTTP APIs, against a stand-in server on this machine: what each
//! service is sent, and trying again when a service is busy or failing. The real services
//! are not called.
#![cfg(all(
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use cadmus::{Email, HttpMailer, Mailer};
use serde_json::{Value, json};

/// One request the stand-in received.
#[derive(Debug, Clone)]
struct Received {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

impl Received {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// A status, and a `Retry-After` to send with it.
type Answer = (u16, Option<&'static str>);

#[derive(Clone, Default)]
struct Stand {
    received: Arc<Mutex<Vec<Received>>>,
    /// The answers to give, in order; `200` once they run out.
    answers: Arc<Mutex<VecDeque<Answer>>>,
}

impl Stand {
    /// Starts the stand-in, answering with `answers` first.
    async fn start(answers: &[Answer]) -> (Self, String) {
        let stand = Self::default();
        stand
            .answers
            .lock()
            .unwrap()
            .extend(answers.iter().copied());
        let state = stand.clone();
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let state = state.clone();
            async move {
                state.received.lock().unwrap().push(Received {
                    path: uri
                        .path_and_query()
                        .map_or_else(String::new, ToString::to_string),
                    headers,
                    body,
                });
                let (status, retry_after) = state
                    .answers
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or((200, None));
                let mut response: Response = (
                    StatusCode::from_u16(status).unwrap(),
                    "{\"message\":\"stand-in\"}",
                )
                    .into_response();
                if let Some(seconds) = retry_after {
                    response
                        .headers_mut()
                        .insert("retry-after", seconds.parse().unwrap());
                }
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (stand, format!("http://{address}"))
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

fn email(html: bool) -> Email {
    Email {
        to: "ada@example.com".into(),
        subject: "Your login link".into(),
        text: "Open https://shop.example.com/l/abc".into(),
        html: html.then(|| "<p>Open <a href=\"https://shop.example.com/l/abc\">it</a></p>".into()),
    }
}

const FROM: &str = "Shop <noreply@shop.example.com>";

/// The stand-in's address as `?endpoint=` (or `&endpoint=`) on `url`.
fn at(url: &str, endpoint: &str) -> String {
    let joiner = if url.contains('?') { '&' } else { '?' };
    format!("{url}{joiner}endpoint={endpoint}")
}

async fn one_request(url: &str, html: bool) -> Received {
    let (stand, endpoint) = Stand::start(&[]).await;
    let mailer = HttpMailer::new(&at(url, &endpoint), FROM).unwrap();
    mailer.send(email(html)).await.unwrap();
    let mut received = stand.received();
    assert_eq!(received.len(), 1);
    received.remove(0)
}

#[tokio::test]
async fn sendgrid_gets_its_json_and_bearer_key() {
    let request = one_request("sendgrid://SG.Key.Value", true).await;
    assert_eq!(request.path, "/v3/mail/send");
    assert_eq!(request.header("authorization"), "Bearer SG.Key.Value");
    assert_eq!(
        request.json(),
        json!({
            "personalizations": [{ "to": [{ "email": "ada@example.com" }] }],
            "from": { "email": "noreply@shop.example.com", "name": "Shop" },
            "subject": "Your login link",
            "content": [
                { "type": "text/plain", "value": "Open https://shop.example.com/l/abc" },
                { "type": "text/html", "value": "<p>Open <a href=\"https://shop.example.com/l/abc\">it</a></p>" },
            ],
        })
    );
}

#[tokio::test]
async fn postmark_gets_its_token_header_and_stream() {
    let request = one_request("postmark://server-token?stream=logins", false).await;
    assert_eq!(request.path, "/email");
    assert_eq!(request.header("x-postmark-server-token"), "server-token");
    assert_eq!(
        request.json(),
        json!({
            "From": FROM,
            "To": "ada@example.com",
            "Subject": "Your login link",
            "TextBody": "Open https://shop.example.com/l/abc",
            "MessageStream": "logins",
        })
    );
}

#[tokio::test]
async fn resend_gets_its_json_with_an_idempotency_key() {
    let request = one_request("resend://re_key", true).await;
    assert_eq!(request.path, "/emails");
    assert_eq!(request.header("authorization"), "Bearer re_key");
    assert_eq!(request.header("idempotency-key").len(), 36);
    let body = request.json();
    assert_eq!(body["from"], FROM);
    assert_eq!(body["to"], json!(["ada@example.com"]));
    assert!(body["html"].as_str().unwrap().starts_with("<p>"));
}

#[tokio::test]
async fn mailgun_gets_a_form_with_basic_auth_for_its_domain() {
    let request = one_request("mailgun://key-123@mg.shop.example.com", false).await;
    assert_eq!(request.path, "/v3/mg.shop.example.com/messages");
    // `api:key-123`
    assert_eq!(request.header("authorization"), "Basic YXBpOmtleS0xMjM=");
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    assert_eq!(
        form,
        [
            ("from".to_owned(), FROM.to_owned()),
            ("to".to_owned(), "ada@example.com".to_owned()),
            ("subject".to_owned(), "Your login link".to_owned()),
            (
                "text".to_owned(),
                "Open https://shop.example.com/l/abc".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn acs_gets_its_json_signed_with_the_access_key() {
    // The access key as the Azure portal shows it: base64, here of "a test access key".
    let request = one_request(
        "acs://YSB0ZXN0IGFjY2VzcyBrZXk=@shop.communication.azure.com",
        true,
    )
    .await;
    assert_eq!(request.path, "/emails:send?api-version=2023-03-31");
    assert_eq!(
        request.json(),
        json!({
            "senderAddress": "noreply@shop.example.com",
            "content": {
                "subject": "Your login link",
                "plainText": "Open https://shop.example.com/l/abc",
                "html": "<p>Open <a href=\"https://shop.example.com/l/abc\">it</a></p>",
            },
            "recipients": { "to": [{ "address": "ada@example.com" }] },
        })
    );
    let authorization = request.header("authorization");
    assert!(
        authorization
            .starts_with("HMAC-SHA256 SignedHeaders=x-ms-date;host;x-ms-content-sha256&Signature="),
        "{authorization}"
    );
    assert!(!request.header("x-ms-date").is_empty());
    assert!(!request.header("x-ms-content-sha256").is_empty());
    assert!(!request.header("repeatability-request-id").is_empty());
}

#[tokio::test]
async fn acs_takes_the_connection_string_too() {
    let (stand, endpoint) = Stand::start(&[]).await;
    let url = format!("endpoint={endpoint}/;accesskey=YSB0ZXN0IGFjY2VzcyBrZXk=");
    // A connection string has no `?endpoint=`; its own endpoint must be https:// …
    assert!(HttpMailer::new(&url, FROM).is_err());
    // … as the portal gives it.
    let real = "endpoint=https://shop.communication.azure.com/;accesskey=YSB0ZXN0IGFjY2VzcyBrZXk=";
    assert!(HttpMailer::new(real, FROM).is_ok());
    assert!(stand.received().is_empty());
}

#[tokio::test]
async fn ses_gets_its_json_signed_for_the_region() {
    let request = one_request("ses://AKIDEXAMPLE:secret/with+chars@eu-west-1", true).await;
    assert_eq!(request.path, "/v2/email/outbound-emails");
    let authorization = request.header("authorization");
    assert!(
        authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/")
            && authorization.contains("/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date, Signature="),
        "{authorization}"
    );
    assert_eq!(request.header("x-amz-date").len(), 16);
    let body = request.json();
    assert_eq!(body["FromEmailAddress"], FROM);
    assert_eq!(
        body["Destination"]["ToAddresses"],
        json!(["ada@example.com"])
    );
    assert_eq!(
        body["Content"]["Simple"]["Subject"]["Data"],
        "Your login link"
    );
    assert!(body["Content"]["Simple"]["Body"]["Html"]["Data"].is_string());
}

#[tokio::test]
async fn a_busy_or_failing_service_is_tried_again() {
    let (stand, endpoint) = Stand::start(&[(503, None), (429, Some("0"))]).await;
    let mailer = HttpMailer::new(&at("resend://re_key", &endpoint), FROM)
        .unwrap()
        .attempts(4, Duration::from_millis(1));
    mailer.send(email(false)).await.unwrap();
    let received = stand.received();
    assert_eq!(received.len(), 3, "two failures, then sent");
    // The same message each time, so the service can drop a repeat.
    assert_eq!(
        received[0].header("idempotency-key"),
        received[2].header("idempotency-key")
    );
}

#[tokio::test]
async fn a_refused_message_is_not_tried_again() {
    let (stand, endpoint) = Stand::start(&[(401, None)]).await;
    let mailer = HttpMailer::new(&at("sendgrid://wrong", &endpoint), FROM)
        .unwrap()
        .attempts(4, Duration::from_millis(1));
    let error = mailer.send(email(false)).await.unwrap_err().to_string();
    assert!(error.contains("SendGrid answered 401"), "{error}");
    assert!(error.contains("stand-in"), "the service's words: {error}");
    assert_eq!(stand.received().len(), 1);
}

#[tokio::test]
async fn retries_stop_after_the_last_attempt() {
    let (stand, endpoint) = Stand::start(&[(500, None), (502, None), (503, None)]).await;
    let mailer = HttpMailer::new(&at("postmark://token", &endpoint), FROM)
        .unwrap()
        .attempts(3, Duration::from_millis(1));
    let error = mailer.send(email(false)).await.unwrap_err().to_string();
    assert!(error.contains("Postmark answered 503"), "{error}");
    assert_eq!(stand.received().len(), 3);
}

#[test]
fn addresses_missing_what_the_service_needs_are_refused() {
    for (url, words) in [
        ("sendgrid://", "API key"),
        ("mailgun://mg.example.com", "API key"),
        ("mailgun://key@", "sending domain"),
        ("acs://shop.communication.azure.com", "access key"),
        ("acs://not base64!@shop.communication.azure.com", "base64"),
        ("ses://KEYONLY@eu-west-1", "KEY_ID:SECRET"),
        ("ses://K:S@Not_A_Region", "region"),
        ("resend://k?endpoint=http://example.com", "https"),
        ("pigeon://coo", "smtps://"),
    ] {
        let error = HttpMailer::new(url, FROM).unwrap_err().to_string();
        assert!(error.contains(words), "{url}: {error}");
    }
    let error = HttpMailer::new("resend://k", "Shop")
        .unwrap_err()
        .to_string();
    assert!(error.contains("mail.from"), "{error}");
}
