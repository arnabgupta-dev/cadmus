//! Spans around the calls the app makes to other servers: Redis, and HTTPS calls to login
//! providers and e-mail services (SQL queries get theirs from SeaORM, with the `otel`
//! feature). They follow OpenTelemetry's conventions for clients, under the target
//! `cadmus::client`, and are sent with the request's trace when traces are on. URLs are
//! recorded without their query string, which can carry secrets.

#[cfg(feature = "redis")]
use std::future::Future;

#[cfg(feature = "redis")]
use tracing::Instrument;
#[cfg(feature = "redis")]
use tracing::field::Empty;

/// The target of these spans, which the app's own log set-up keeps out of the log unless
/// traces are sent.
pub(crate) const TARGET: &str = "cadmus::client";

/// Runs `call`, one Redis command (or script) named `operation`, inside a span.
#[cfg(feature = "redis")]
pub(crate) async fn redis<T, E: std::fmt::Display>(
    operation: &'static str,
    call: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let span = tracing::info_span!(
        target: "cadmus::client",
        "redis",
        otel.name = operation,
        otel.kind = "client",
        db.system = "redis",
        db.operation = operation,
        otel.status_code = Empty,
        exception.message = Empty,
    );
    let result = call.instrument(span.clone()).await;
    if let Err(error) = &result {
        span.record("otel.status_code", "ERROR");
        span.record("exception.message", tracing::field::display(error));
    }
    result
}

/// `url` as it is recorded and logged: without its query string, fragment or password.
#[cfg(any(
    feature = "oauth",
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
pub(crate) fn bare_url(url: &url::Url) -> String {
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_password(None);
    let _ = url.set_username("");
    url.to_string()
}

/// Sends `request` inside a span describing it, and records its status.
#[cfg(any(
    feature = "oauth",
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, reqwest::Error> {
    use tracing::Instrument;
    use tracing::field::Empty;

    let (client, request) = request.build_split();
    let request = request?;
    let url = request.url();
    let method = request.method().as_str().to_owned();
    let span = tracing::info_span!(
        target: "cadmus::client",
        "http",
        otel.name = %method,
        otel.kind = "client",
        http.request.method = %method,
        server.address = url.host_str().unwrap_or_default(),
        server.port = url.port_or_known_default().unwrap_or_default(),
        url.full = %bare_url(url),
        http.response.status_code = Empty,
        otel.status_code = Empty,
        "error.type" = Empty,
    );
    let result = client.execute(request).instrument(span.clone()).await;
    match &result {
        Ok(response) => {
            span.record("http.response.status_code", response.status().as_u16());
            if response.status().is_server_error() {
                span.record("otel.status_code", "ERROR");
                span.record("error.type", response.status().as_str());
            }
        }
        Err(error) => {
            span.record("otel.status_code", "ERROR");
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_connect() {
                "connect"
            } else {
                "request"
            };
            span.record("error.type", kind);
        }
    }
    result
}

#[cfg(all(test, feature = "oauth"))]
mod tests {
    use super::*;

    #[test]
    fn urls_are_recorded_without_secrets() {
        let url = url::Url::parse(
            "https://user:pw@graph.example.com/me?access_token=secret&fields=id#frag",
        )
        .unwrap();
        assert_eq!(bare_url(&url), "https://graph.example.com/me");
    }
}
