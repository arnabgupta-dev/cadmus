//! Sending e-mail through a service's HTTP API instead of SMTP: Azure Communication Services,
//! Amazon SES, SendGrid, Mailgun, Postmark and Resend, each behind its own Cargo feature.
// A project compiles only its own service; the rest of the module is then partly unused.
#![cfg_attr(
    not(all(
        feature = "acs",
        feature = "ses",
        feature = "sendgrid",
        feature = "mailgun",
        feature = "postmark",
        feature = "resend"
    )),
    allow(unused_imports, unused_variables, dead_code)
)]

use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use super::{Email, Mailer};
use crate::error::AdminError;

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The longest wait between two attempts, whatever the service asks for.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Who messages come from: `Shop <noreply@shop.example.com>` or a bare address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sender {
    name: Option<String>,
    address: String,
}

impl Sender {
    pub(crate) fn parse(text: &str) -> Result<Self, AdminError> {
        let text = text.trim();
        let (name, address) = match (text.rfind('<'), text.strip_suffix('>')) {
            (Some(open), Some(rest)) => {
                let name = text[..open].trim().trim_matches('"').trim();
                (
                    Some(name.to_owned()).filter(|name| !name.is_empty()),
                    rest[open + 1..].trim(),
                )
            }
            _ => (None, text),
        };
        if !valid_address(address) {
            return Err(AdminError::Config(format!(
                "mail.from `{text}` is not an e-mail address, such as `Shop <noreply@shop.example.com>`"
            )));
        }
        Ok(Self {
            name,
            address: address.to_owned(),
        })
    }

    /// `Shop <noreply@shop.example.com>`, the name quoted when it needs to be.
    fn mailbox(&self) -> String {
        match &self.name {
            Some(name) if name.contains(|c: char| ",;:<>@\"()[]\\.".contains(c)) => format!(
                "\"{}\" <{}>",
                name.replace('\\', "\\\\").replace('"', "\\\""),
                self.address
            ),
            Some(name) => format!("{name} <{}>", self.address),
            None => self.address.clone(),
        }
    }
}

fn valid_address(address: &str) -> bool {
    address.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && !domain.is_empty()
            && !address.contains(|c: char| c.is_whitespace() || "<>,;\"".contains(c))
    })
}

/// A service and what it needs to accept messages.
#[derive(Clone)]
enum Service {
    #[cfg(feature = "acs")]
    Acs { endpoint: String, key: Vec<u8> },
    #[cfg(feature = "ses")]
    Ses {
        endpoint: String,
        region: String,
        key_id: String,
        secret: String,
        token: Option<String>,
    },
    #[cfg(feature = "sendgrid")]
    SendGrid { endpoint: String, key: String },
    #[cfg(feature = "mailgun")]
    Mailgun {
        endpoint: String,
        domain: String,
        key: String,
    },
    #[cfg(feature = "postmark")]
    Postmark {
        endpoint: String,
        token: String,
        stream: Option<String>,
    },
    #[cfg(feature = "resend")]
    Resend { endpoint: String, key: String },
}

/// One request, ready to send.
struct Prepared {
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

/// Sends messages through an e-mail service's HTTP API, retrying when the service is busy or
/// failing. Made from `mail.url` (see [`HttpMailer::new`]).
#[derive(Clone)]
pub struct HttpMailer {
    service: Service,
    from: Sender,
    client: reqwest::Client,
    attempts: u32,
    first_wait: Duration,
}

impl std::fmt::Debug for HttpMailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpMailer")
            .field("service", &self.service.name())
            .field("from", &self.from.mailbox())
            .finish_non_exhaustive()
    }
}

/// `mail.url` taken apart: `scheme://secret@place?name=value`.
struct Address {
    scheme: String,
    secret: Option<String>,
    place: String,
    query: Vec<(String, String)>,
}

impl Address {
    fn parse(text: &str) -> Result<Self, AdminError> {
        let text = text.trim();
        // An Azure connection string, as the portal shows it.
        if text.len() > 9 && text[..9].eq_ignore_ascii_case("endpoint=") {
            let mut endpoint = None;
            let mut key = None;
            for part in text.split(';') {
                if let Some((name, value)) = part.split_once('=') {
                    match name.trim().to_ascii_lowercase().as_str() {
                        "endpoint" => endpoint = Some(value.trim().to_owned()),
                        "accesskey" => key = Some(value.trim().to_owned()),
                        _ => {}
                    }
                }
            }
            let endpoint = endpoint.unwrap_or_default();
            let place = endpoint
                .strip_prefix("https://")
                .ok_or_else(|| {
                    AdminError::Config(
                        "mail.url: the connection string's endpoint must be https://…".into(),
                    )
                })?
                .trim_end_matches('/')
                .to_owned();
            return Ok(Self {
                scheme: "acs".into(),
                secret: key,
                place,
                query: Vec::new(),
            });
        }
        let (scheme, rest) = text.split_once("://").ok_or_else(|| {
            AdminError::Config(
                "mail.url is not an address such as smtps://… or sendgrid://…".into(),
            )
        })?;
        let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
        let authority = authority.trim_end_matches('/');
        let (secret, place) = match authority.rsplit_once('@') {
            Some((secret, place)) => (Some(percent_decoded(secret)), place),
            None => (None, authority),
        };
        Ok(Self {
            scheme: scheme.to_ascii_lowercase(),
            secret,
            place: percent_decoded(place),
            query: url::form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect(),
        })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// The API's address: `default`, or `?endpoint=` (a regional address or a test server).
    fn endpoint(&self, default: &str) -> Result<String, AdminError> {
        let Some(endpoint) = self.get("endpoint") else {
            return Ok(default.to_owned());
        };
        let parsed = url::Url::parse(endpoint).map_err(|_| {
            AdminError::Config(format!("mail.url: endpoint `{endpoint}` is not a URL"))
        })?;
        let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if parsed.scheme() != "https" && !(parsed.scheme() == "http" && local) {
            return Err(AdminError::Config(format!(
                "mail.url: endpoint `{endpoint}` must be https:// (http:// only to this machine)"
            )));
        }
        Ok(endpoint.trim_end_matches('/').to_owned())
    }

    /// A secret that must be there, such as an API key.
    fn secret(&self, what: &str, example: &str) -> Result<String, AdminError> {
        self.secret
            .clone()
            .or_else(|| (!self.place.is_empty()).then(|| self.place.clone()))
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| AdminError::Config(format!("mail.url has no {what}: {example}")))
    }
}

/// `%40` -> `@`; anything else as it is (base64 keys keep their `+` and `/`).
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A query value holding base64: a `+` became a space when the query was decoded.
#[cfg(feature = "acs")]
fn base64_value(text: &str) -> String {
    text.replace(' ', "+")
}

impl HttpMailer {
    /// A mailer for the service `url` names, sending as `from` (e.g.
    /// `Shop <noreply@shop.example.com>`, an address the service lets you send from). Each
    /// service needs its Cargo feature.
    ///
    /// | `url` | Service | Feature |
    /// |---|---|---|
    /// | `acs://ACCESS_KEY@NAME.communication.azure.com`, or the connection string `endpoint=https://…;accesskey=…` | Azure Communication Services | `acs` |
    /// | `ses://KEY_ID:SECRET@eu-west-1`, or `ses://eu-west-1` with `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`) set | Amazon SES | `ses` |
    /// | `sendgrid://API_KEY` (`?region=eu` for EU accounts) | SendGrid | `sendgrid` |
    /// | `mailgun://API_KEY@mg.example.com` (`?region=eu`) | Mailgun | `mailgun` |
    /// | `postmark://SERVER_TOKEN` (`?stream=…` for a message stream other than `outbound`) | Postmark | `postmark` |
    /// | `resend://API_KEY` | Resend | `resend` |
    ///
    /// Keys may be written as they are; `%XX` is decoded. `?endpoint=https://…` sends to
    /// another address of the API, such as a regional one or a test server (`http://` only to
    /// this machine).
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if `url` names no service built in, misses what the
    /// service needs, or `from` is not an address.
    pub fn new(url: &str, from: &str) -> Result<Self, AdminError> {
        let address = Address::parse(url)?;
        let service = Service::from_address(&address)?;
        let client = crate::https::client(TIMEOUT)
            .map_err(|e| AdminError::Config(format!("mail.url: {e}")))?;
        Ok(Self {
            service,
            from: Sender::parse(from)?,
            client,
            attempts: 4,
            first_wait: Duration::from_secs(1),
        })
    }

    /// How many times a message is tried (default 4) and how long to wait after the first
    /// failure (default a second; each wait is twice the one before, and a `Retry-After`
    /// from the service is honoured, up to a minute). Only a busy (`429`) or failing (`5xx`)
    /// service, or one that cannot be reached, is tried again.
    #[must_use]
    pub fn attempts(mut self, attempts: u32, first_wait: Duration) -> Self {
        self.attempts = attempts.max(1);
        self.first_wait = first_wait;
        self
    }

    /// The request for `email`, signed at `now`. `id` and `first_sent` stay the same across
    /// attempts, for services that use them to drop a repeated message.
    fn prepare(
        &self,
        email: &Email,
        now: DateTime<Utc>,
        id: &str,
        first_sent: DateTime<Utc>,
    ) -> Prepared {
        let _ = (now, id, first_sent);
        match &self.service {
            #[cfg(feature = "acs")]
            Service::Acs { endpoint, key } => {
                let mut content = Map::new();
                content.insert("subject".into(), json!(email.subject));
                content.insert("plainText".into(), json!(email.text));
                if let Some(html) = &email.html {
                    content.insert("html".into(), json!(html));
                }
                let body = json!({
                    "senderAddress": self.from.address,
                    "content": content,
                    "recipients": { "to": [{ "address": email.to }] },
                })
                .to_string()
                .into_bytes();
                let path = "/emails:send?api-version=2023-03-31";
                let date = http_date(now);
                let headers = acs_headers(endpoint, path, &date, key, &body);
                let mut headers = headers;
                headers.push(("content-type", "application/json".into()));
                headers.push(("repeatability-request-id", id.to_owned()));
                headers.push(("repeatability-first-sent", http_date(first_sent)));
                Prepared {
                    url: format!("{endpoint}{path}"),
                    headers,
                    body,
                }
            }
            #[cfg(feature = "ses")]
            Service::Ses {
                endpoint,
                region,
                key_id,
                secret,
                token,
            } => {
                let mut body_parts = Map::new();
                body_parts.insert(
                    "Text".into(),
                    json!({ "Data": email.text, "Charset": "UTF-8" }),
                );
                if let Some(html) = &email.html {
                    body_parts.insert("Html".into(), json!({ "Data": html, "Charset": "UTF-8" }));
                }
                let body = json!({
                    "FromEmailAddress": self.from.mailbox(),
                    "Destination": { "ToAddresses": [email.to] },
                    "Content": { "Simple": {
                        "Subject": { "Data": email.subject, "Charset": "UTF-8" },
                        "Body": body_parts,
                    }},
                })
                .to_string()
                .into_bytes();
                let path = "/v2/email/outbound-emails";
                let headers = sigv4_headers(&SigV4 {
                    endpoint,
                    path,
                    region,
                    service: "ses",
                    key_id,
                    secret,
                    token: token.as_deref(),
                    now,
                    body: &body,
                });
                Prepared {
                    url: format!("{endpoint}{path}"),
                    headers,
                    body,
                }
            }
            #[cfg(feature = "sendgrid")]
            Service::SendGrid { endpoint, key } => {
                let mut from = Map::new();
                from.insert("email".into(), json!(self.from.address));
                if let Some(name) = &self.from.name {
                    from.insert("name".into(), json!(name));
                }
                let mut content = vec![json!({ "type": "text/plain", "value": email.text })];
                if let Some(html) = &email.html {
                    content.push(json!({ "type": "text/html", "value": html }));
                }
                let body = json!({
                    "personalizations": [{ "to": [{ "email": email.to }] }],
                    "from": from,
                    "subject": email.subject,
                    "content": content,
                });
                Prepared {
                    url: format!("{endpoint}/v3/mail/send"),
                    headers: vec![
                        ("authorization", format!("Bearer {key}")),
                        ("content-type", "application/json".into()),
                    ],
                    body: body.to_string().into_bytes(),
                }
            }
            #[cfg(feature = "mailgun")]
            Service::Mailgun {
                endpoint,
                domain,
                key,
            } => {
                let mut form = url::form_urlencoded::Serializer::new(String::new());
                form.append_pair("from", &self.from.mailbox())
                    .append_pair("to", &email.to)
                    .append_pair("subject", &email.subject)
                    .append_pair("text", &email.text);
                if let Some(html) = &email.html {
                    form.append_pair("html", html);
                }
                Prepared {
                    url: format!("{endpoint}/v3/{domain}/messages"),
                    headers: vec![
                        (
                            "authorization",
                            format!("Basic {}", BASE64.encode(format!("api:{key}"))),
                        ),
                        ("content-type", "application/x-www-form-urlencoded".into()),
                    ],
                    body: form.finish().into_bytes(),
                }
            }
            #[cfg(feature = "postmark")]
            Service::Postmark {
                endpoint,
                token,
                stream,
            } => {
                let mut body = Map::new();
                body.insert("From".into(), json!(self.from.mailbox()));
                body.insert("To".into(), json!(email.to));
                body.insert("Subject".into(), json!(email.subject));
                body.insert("TextBody".into(), json!(email.text));
                if let Some(html) = &email.html {
                    body.insert("HtmlBody".into(), json!(html));
                }
                if let Some(stream) = stream {
                    body.insert("MessageStream".into(), json!(stream));
                }
                Prepared {
                    url: format!("{endpoint}/email"),
                    headers: vec![
                        ("x-postmark-server-token", token.clone()),
                        ("accept", "application/json".into()),
                        ("content-type", "application/json".into()),
                    ],
                    body: Value::Object(body).to_string().into_bytes(),
                }
            }
            #[cfg(feature = "resend")]
            Service::Resend { endpoint, key } => {
                let mut body = Map::new();
                body.insert("from".into(), json!(self.from.mailbox()));
                body.insert("to".into(), json!([email.to]));
                body.insert("subject".into(), json!(email.subject));
                body.insert("text".into(), json!(email.text));
                if let Some(html) = &email.html {
                    body.insert("html".into(), json!(html));
                }
                Prepared {
                    url: format!("{endpoint}/emails"),
                    headers: vec![
                        ("authorization", format!("Bearer {key}")),
                        ("content-type", "application/json".into()),
                        ("idempotency-key", id.to_owned()),
                    ],
                    body: Value::Object(body).to_string().into_bytes(),
                }
            }
        }
    }
}

impl Service {
    fn from_address(address: &Address) -> Result<Self, AdminError> {
        // Unused when every service is built in.
        #[allow(unused_variables)]
        let missing = |feature: &str| {
            AdminError::Config(format!(
                "mail.url starts with {}://, but cadmus was built without its `{feature}` \
                 feature. In Cargo.toml: cadmus = {{ ..., features = [\"{feature}\"] }} (or \
                 `cadmus add {feature}`)",
                address.scheme
            ))
        };
        match address.scheme.as_str() {
            "acs" => {
                #[cfg(feature = "acs")]
                {
                    let example =
                        "acs://ACCESS_KEY@NAME.communication.azure.com, or the connection string";
                    let place = address.place.trim_start_matches("https://").to_owned();
                    let key = address
                        .secret
                        .clone()
                        .or_else(|| address.get("key").map(base64_value))
                        .filter(|key| !key.is_empty())
                        .ok_or_else(|| {
                            AdminError::Config(format!("mail.url has no access key: {example}"))
                        })?;
                    if place.is_empty() {
                        return Err(AdminError::Config(format!(
                            "mail.url has no resource address: {example}"
                        )));
                    }
                    let key = BASE64.decode(key.trim()).map_err(|_| {
                        AdminError::Config(
                            "mail.url: the access key is not base64, as the Azure portal shows it"
                                .into(),
                        )
                    })?;
                    return Ok(Self::Acs {
                        endpoint: address.endpoint(&format!("https://{place}"))?,
                        key,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("acs"))
            }
            "ses" => {
                #[cfg(feature = "ses")]
                {
                    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
                    let region = Some(address.place.clone())
                        .filter(|place| !place.is_empty())
                        .or_else(|| env("AWS_REGION"))
                        .or_else(|| env("AWS_DEFAULT_REGION"))
                        .ok_or_else(|| {
                            AdminError::Config(
                                "mail.url has no region: ses://eu-west-1 (or set AWS_REGION)"
                                    .into(),
                            )
                        })?;
                    if !region
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    {
                        return Err(AdminError::Config(format!(
                            "mail.url: `{region}` is not an AWS region, such as eu-west-1"
                        )));
                    }
                    let (key_id, secret, token) = match address.secret.as_deref() {
                        Some(secret) => {
                            let (key_id, secret) = secret.split_once(':').ok_or_else(|| {
                                AdminError::Config(
                                    "mail.url: write the keys as ses://KEY_ID:SECRET@region".into(),
                                )
                            })?;
                            (key_id.to_owned(), secret.to_owned(), None)
                        }
                        None => (
                            env("AWS_ACCESS_KEY_ID").ok_or_else(|| {
                                AdminError::Config(
                                    "mail.url has no keys: ses://KEY_ID:SECRET@region, or set \
                                     AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"
                                        .into(),
                                )
                            })?,
                            env("AWS_SECRET_ACCESS_KEY").ok_or_else(|| {
                                AdminError::Config(
                                    "AWS_ACCESS_KEY_ID is set but AWS_SECRET_ACCESS_KEY is not"
                                        .into(),
                                )
                            })?,
                            env("AWS_SESSION_TOKEN"),
                        ),
                    };
                    return Ok(Self::Ses {
                        endpoint: address
                            .endpoint(&format!("https://email.{region}.amazonaws.com"))?,
                        region,
                        key_id,
                        secret,
                        token,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("ses"))
            }
            "sendgrid" => {
                #[cfg(feature = "sendgrid")]
                {
                    let default = if address.get("region") == Some("eu") {
                        "https://api.eu.sendgrid.com"
                    } else {
                        "https://api.sendgrid.com"
                    };
                    return Ok(Self::SendGrid {
                        key: address.secret("API key", "sendgrid://API_KEY")?,
                        endpoint: address.endpoint(default)?,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("sendgrid"))
            }
            "mailgun" => {
                #[cfg(feature = "mailgun")]
                {
                    let example = "mailgun://API_KEY@mg.example.com";
                    let key = address
                        .secret
                        .clone()
                        .filter(|key| !key.is_empty())
                        .ok_or_else(|| {
                            AdminError::Config(format!("mail.url has no API key: {example}"))
                        })?;
                    if address.place.is_empty() || address.place.contains('/') {
                        return Err(AdminError::Config(format!(
                            "mail.url has no sending domain: {example}"
                        )));
                    }
                    let default = if address.get("region") == Some("eu") {
                        "https://api.eu.mailgun.net"
                    } else {
                        "https://api.mailgun.net"
                    };
                    return Ok(Self::Mailgun {
                        endpoint: address.endpoint(default)?,
                        domain: address.place.clone(),
                        key,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("mailgun"))
            }
            "postmark" => {
                #[cfg(feature = "postmark")]
                {
                    return Ok(Self::Postmark {
                        token: address.secret("server token", "postmark://SERVER_TOKEN")?,
                        stream: address.get("stream").map(str::to_owned),
                        endpoint: address.endpoint("https://api.postmarkapp.com")?,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("postmark"))
            }
            "resend" => {
                #[cfg(feature = "resend")]
                {
                    return Ok(Self::Resend {
                        key: address.secret("API key", "resend://API_KEY")?,
                        endpoint: address.endpoint("https://api.resend.com")?,
                    });
                }
                #[allow(unreachable_code)]
                Err(missing("resend"))
            }
            other => Err(AdminError::Config(format!(
                "mail.url starts with {other}://; it must be smtps://, smtp://, acs://, ses://, \
                 sendgrid://, mailgun://, postmark:// or resend://"
            ))),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            #[cfg(feature = "acs")]
            Self::Acs { .. } => "Azure Communication Services",
            #[cfg(feature = "ses")]
            Self::Ses { .. } => "Amazon SES",
            #[cfg(feature = "sendgrid")]
            Self::SendGrid { .. } => "SendGrid",
            #[cfg(feature = "mailgun")]
            Self::Mailgun { .. } => "Mailgun",
            #[cfg(feature = "postmark")]
            Self::Postmark { .. } => "Postmark",
            #[cfg(feature = "resend")]
            Self::Resend { .. } => "Resend",
        }
    }
}

#[async_trait]
impl Mailer for HttpMailer {
    async fn send(&self, email: Email) -> Result<(), AdminError> {
        if !valid_address(&email.to) {
            return Err(mail_failed(format!(
                "cannot send to `{}`: not an address",
                email.to
            )));
        }
        let service = self.service.name();
        let id = uuid::Uuid::new_v4().to_string();
        let first_sent = Utc::now();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let prepared = self.prepare(&email, Utc::now(), &id, first_sent);
            let mut request = self.client.post(&prepared.url).body(prepared.body);
            for (name, value) in prepared.headers {
                request = request.header(name, value);
            }
            let backoff = self.first_wait.saturating_mul(1 << (attempt - 1).min(16));
            let (error, wait) = match request.send().await {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    let status = response.status();
                    let asked = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(retry_after);
                    let text = response.text().await.unwrap_or_default();
                    let error = mail_failed(format!(
                        "{service} answered {}: {}",
                        status.as_u16(),
                        shortened(&text)
                    ));
                    if status.as_u16() != 429 && !status.is_server_error() {
                        return Err(error);
                    }
                    (error, asked.unwrap_or(backoff))
                }
                Err(e) => (mail_failed(format!("cannot reach {service}: {e}")), backoff),
            };
            if attempt >= self.attempts {
                return Err(error);
            }
            let wait = wait.min(LONGEST_WAIT);
            tracing::warn!(%error, to = %email.to, attempt, wait_ms = wait.as_millis() as u64, "e-mail not sent yet; trying again");
            tokio::time::sleep(wait).await;
        }
    }
}

/// A `Retry-After` value: seconds, or a date.
fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = DateTime::parse_from_rfc2822(value.trim()).ok()?;
    (when.with_timezone(&Utc) - Utc::now()).to_std().ok()
}

/// The start of a service's answer, for the log.
fn shortened(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(300) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None if text.is_empty() => "(no details)".into(),
        None => text.to_owned(),
    }
}

fn mail_failed(message: String) -> AdminError {
    AdminError::custom(StatusCode::BAD_GATEWAY, "mail_failed", message)
}

/// `Thu, 05 Dec 2026 07:30:00 GMT`.
#[cfg(feature = "acs")]
fn http_date(time: DateTime<Utc>) -> String {
    time.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

#[cfg(any(feature = "acs", feature = "ses"))]
fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::{KeyInit, Mac};
    let mut mac =
        hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

#[cfg(any(feature = "acs", feature = "ses"))]
fn sha256(data: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha256::digest(data).to_vec()
}

/// `host` (with its port unless it is the usual one), as the `Host` header carries it.
#[cfg(any(feature = "acs", feature = "ses"))]
fn host_of(endpoint: &str) -> String {
    let parsed = url::Url::parse(endpoint).expect("checked when the mailer was made");
    match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str().unwrap_or_default()),
        None => parsed.host_str().unwrap_or_default().to_owned(),
    }
}

/// Azure's HMAC-SHA256 request signature with an access key.
#[cfg(feature = "acs")]
fn acs_headers(
    endpoint: &str,
    path_and_query: &str,
    date: &str,
    key: &[u8],
    body: &[u8],
) -> Vec<(&'static str, String)> {
    let hash = BASE64.encode(sha256(body));
    let host = host_of(endpoint);
    let to_sign = format!("POST\n{path_and_query}\n{date};{host};{hash}");
    let signature = BASE64.encode(hmac_sha256(key, to_sign.as_bytes()));
    vec![
        ("x-ms-date", date.to_owned()),
        ("x-ms-content-sha256", hash),
        (
            "authorization",
            format!(
                "HMAC-SHA256 SignedHeaders=x-ms-date;host;x-ms-content-sha256&Signature={signature}"
            ),
        ),
    ]
}

/// What an AWS Signature Version 4 covers.
#[cfg(feature = "ses")]
struct SigV4<'a> {
    endpoint: &'a str,
    path: &'a str,
    region: &'a str,
    service: &'a str,
    key_id: &'a str,
    secret: &'a str,
    token: Option<&'a str>,
    now: DateTime<Utc>,
    body: &'a [u8],
}

#[cfg(feature = "ses")]
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The headers of a JSON `POST` signed with AWS Signature Version 4.
#[cfg(feature = "ses")]
fn sigv4_headers(request: &SigV4<'_>) -> Vec<(&'static str, String)> {
    let amz_date = request.now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = request.now.format("%Y%m%d").to_string();
    let host = host_of(request.endpoint);
    let mut signed: Vec<(&'static str, String)> = vec![
        ("content-type", "application/json".into()),
        ("host", host),
        ("x-amz-date", amz_date.clone()),
    ];
    if let Some(token) = request.token {
        signed.push(("x-amz-security-token", token.to_owned()));
    }
    let canonical_headers: String = signed
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_names = signed
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let canonical = format!(
        "POST\n{}\n\n{canonical_headers}\n{signed_names}\n{}",
        request.path,
        hex(&sha256(request.body))
    );
    let scope = format!("{day}/{}/{}/aws4_request", request.region, request.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&sha256(canonical.as_bytes()))
    );
    let mut key = hmac_sha256(format!("AWS4{}", request.secret).as_bytes(), day.as_bytes());
    for part in [request.region, request.service, "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
    // reqwest sets `host` itself, from the URL.
    signed.retain(|(name, _)| *name != "host");
    signed.push((
        "authorization",
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_names}, Signature={signature}",
            request.key_id
        ),
    ));
    signed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senders_are_read_with_or_without_a_name() {
        let shop = Sender::parse("Shop <noreply@shop.example.com>").unwrap();
        assert_eq!(shop.name.as_deref(), Some("Shop"));
        assert_eq!(shop.address, "noreply@shop.example.com");
        assert_eq!(shop.mailbox(), "Shop <noreply@shop.example.com>");
        let quoted = Sender::parse("\"Acme, Inc.\" <a@acme.com>").unwrap();
        assert_eq!(quoted.mailbox(), "\"Acme, Inc.\" <a@acme.com>");
        assert_eq!(Sender::parse("a@b.com").unwrap().mailbox(), "a@b.com");
        assert!(Sender::parse("Shop").is_err());
        assert!(Sender::parse("Shop <>").is_err());
    }

    #[test]
    fn addresses_keep_keys_as_written() {
        let address = Address::parse("acs://ab+c/d==@shop.communication.azure.com/").unwrap();
        assert_eq!(address.scheme, "acs");
        assert_eq!(address.secret.as_deref(), Some("ab+c/d=="));
        assert_eq!(address.place, "shop.communication.azure.com");
        let address = Address::parse("SendGrid://SG.AbC.dEf?region=eu").unwrap();
        assert_eq!(address.scheme, "sendgrid");
        assert_eq!(address.place, "SG.AbC.dEf", "case is kept");
        assert_eq!(address.get("region"), Some("eu"));
        let address = Address::parse("mailgun://key%40x@mg.example.com").unwrap();
        assert_eq!(address.secret.as_deref(), Some("key@x"));
        let address =
            Address::parse("endpoint=https://shop.communication.azure.com/;accesskey=a2V5+/==")
                .unwrap();
        assert_eq!(address.scheme, "acs");
        assert_eq!(address.place, "shop.communication.azure.com");
        assert_eq!(address.secret.as_deref(), Some("a2V5+/=="));
    }

    #[test]
    fn endpoints_must_be_https_unless_local() {
        let address = Address::parse("resend://k?endpoint=http://example.com").unwrap();
        assert!(address.endpoint("https://api.resend.com").is_err());
        let address = Address::parse("resend://k?endpoint=http://127.0.0.1:9000/").unwrap();
        assert_eq!(
            address.endpoint("https://api.resend.com").unwrap(),
            "http://127.0.0.1:9000"
        );
        let address = Address::parse("resend://k").unwrap();
        assert_eq!(
            address.endpoint("https://api.resend.com").unwrap(),
            "https://api.resend.com"
        );
    }

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        assert_eq!(retry_after("7"), Some(Duration::from_secs(7)));
        assert_eq!(retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None, "past");
        let soon = (Utc::now() + chrono::Duration::seconds(30))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert!(retry_after(&soon).is_some_and(|wait| wait <= Duration::from_secs(30)));
        assert_eq!(retry_after("soon"), None);
    }

    #[test]
    fn long_answers_are_shortened() {
        assert_eq!(shortened(""), "(no details)");
        assert_eq!(shortened(&"é".repeat(400)).chars().count(), 301);
    }

    fn at_half_past_seven() -> DateTime<Utc> {
        "2026-12-05T07:30:00Z".parse().unwrap()
    }

    // The signatures below were computed by botocore, the AWS SDK for Python.
    #[cfg(feature = "ses")]
    #[test]
    fn ses_requests_are_signed_as_aws_signs_them() {
        let sign = |token| {
            let headers = sigv4_headers(&SigV4 {
                endpoint: "https://email.eu-west-1.amazonaws.com",
                path: "/v2/email/outbound-emails",
                region: "eu-west-1",
                service: "ses",
                key_id: "AKIDEXAMPLE",
                secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                token,
                now: at_half_past_seven(),
                body: br#"{"hello":"world"}"#,
            });
            headers
                .into_iter()
                .find(|(name, _)| *name == "authorization")
                .unwrap()
                .1
        };
        assert_eq!(
            sign(None),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261205/eu-west-1/ses/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=979698840073207132956418c456ee8660dfb209a91308fe62575573045adbe6"
        );
        assert_eq!(
            sign(Some("SESSIONTOKEN")),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261205/eu-west-1/ses/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, \
             Signature=1dd7c6c71d9ad75cbb1d3d385d54cc112cdd1b363fdd1ea4b1410ec27a964850"
        );
    }

    // Computed separately, following Azure's description of HMAC request signing.
    #[cfg(feature = "acs")]
    #[test]
    fn acs_requests_are_signed_as_azure_describes() {
        let date = http_date(at_half_past_seven());
        assert_eq!(date, "Sat, 05 Dec 2026 07:30:00 GMT");
        let headers = acs_headers(
            "https://shop.communication.azure.com",
            "/emails:send?api-version=2023-03-31",
            &date,
            b"a test access key",
            br#"{"hello":"world"}"#,
        );
        let get = |wanted: &str| {
            headers
                .iter()
                .find(|(name, _)| *name == wanted)
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(
            get("x-ms-content-sha256"),
            "k6I5cakU5erL8KjSUVTNownDwccvu5kU1Hxg88toFYg="
        );
        assert_eq!(
            get("authorization"),
            "HMAC-SHA256 SignedHeaders=x-ms-date;host;x-ms-content-sha256\
             &Signature=WKPbpuirjfvbx3TQZ+clqtHFESaNlBghWlUfAoNYRak="
        );
    }
}
