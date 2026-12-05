//! Who may sign up, edited by superusers on the admin's Sign-up page: domains and invited
//! addresses, each with groups and an end date, on top of `auth.signup` in the settings.

// Needs these features: cargo test --all-features
#![cfg(feature = "magic-link")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::settings::*;
use cadmus::{AdminError, App, Email, Mailer, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery";
const APP: &str = "https://app.example.com";

#[derive(Clone, Default)]
struct Outbox(Arc<Mutex<Vec<Email>>>);

#[async_trait]
impl Mailer for Outbox {
    async fn send(&self, email: Email) -> Result<(), AdminError> {
        self.0.lock().unwrap().push(email);
        Ok(())
    }
}

impl Outbox {
    async fn last_to(&self, to: &str) -> Email {
        for _ in 0..100 {
            if let Some(email) = self.0.lock().unwrap().iter().rev().find(|e| e.to == to) {
                return email.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no message to {to} was sent");
    }

    async fn count_to(&self, to: &str) -> usize {
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.0.lock().unwrap().iter().filter(|e| e.to == to).count()
    }
}

fn token_in(email: &Email, path: &str) -> String {
    let start = email
        .text
        .find(&format!("{APP}{path}?token="))
        .unwrap_or_else(|| panic!("no {path} link in: {}", email.text));
    let rest = &email.text[start + APP.len() + path.len() + "?token=".len()..];
    rest.split_whitespace().next().unwrap().to_owned()
}

struct Reply {
    status: StatusCode,
    body: String,
}

struct Site {
    app: Router,
    db: DatabaseConnection,
    outbox: Outbox,
    root: Browser,
}

async fn send(app: &Router, request: Request<Body>) -> (Reply, Option<String>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    (Reply { status, body }, cookie)
}

struct Browser {
    cookie: String,
    csrf: String,
}

impl Browser {
    async fn login(app: &Router, username: &str) -> Self {
        let request = Request::post("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password={}",
                PASSWORD.replace(' ', "+")
            )))
            .unwrap();
        let (reply, cookie) = send(app, request).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let mut browser = Self {
            cookie: cookie.unwrap(),
            csrf: String::new(),
        };
        let home = browser.get(app, "/admin/").await;
        let marker = "name=\"_csrf\" value=\"";
        let start = home.body.find(marker).unwrap() + marker.len();
        browser.csrf = home.body[start..].split('"').next().unwrap().to_owned();
        browser
    }

    async fn get(&self, app: &Router, path: &str) -> Reply {
        let request = Request::get(path)
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
            .unwrap();
        send(app, request).await.0
    }

    async fn post(&self, app: &Router, path: &str, fields: &str) -> Reply {
        let request = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={}&{fields}", self.csrf)))
            .unwrap();
        send(app, request).await.0
    }

    /// Adds a rule on the Sign-up page.
    async fn add_rule(&self, app: &Router, fields: &str) -> Reply {
        self.post(app, "/admin/auth/signup", fields).await
    }
}

async fn site(signup: Signup) -> Site {
    let settings = Settings {
        secret_key: SECRET.into(),
        server: ServerSettings {
            public_url: Some("http://localhost:3000".into()),
            ..Default::default()
        },
        auth: AuthSettings {
            methods: vec![AuthMethod::Password, AuthMethod::MagicLink],
            signup,
            signup_groups: vec!["everyone".into()],
            app: AppSettings {
                url: Some(format!("{APP}/")),
                ..Default::default()
            },
            cookie_secure: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let db = common::database().await;
    let outbox = Outbox::default();
    let app = App::with_settings(db.clone(), settings)
        .unwrap()
        .mailer(outbox.clone());
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    common::create_staff(&db, "staff", PASSWORD).await;
    for name in ["everyone", "customers", "partners"] {
        cadmus::group::ActiveModel {
            name: Set(name.into()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    let app = app.router().unwrap();
    let root = Browser::login(&app, "root").await;
    Site {
        app,
        db,
        outbox,
        root,
    }
}

impl Site {
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (reply, _) = send(&self.app, request).await;
        (
            reply.status,
            serde_json::from_str(&reply.body).unwrap_or(Value::Null),
        )
    }

    /// Signs `email` up through the app: registration, then the confirmation link.
    async fn register(&self, email: &str) -> StatusCode {
        let (status, reply) = self
            .post("/api/auth/register", json!({ "email": email }))
            .await;
        if status != StatusCode::ACCEPTED {
            return status;
        }
        let token = token_in(
            &self.outbox.last_to(&email.to_lowercase()).await,
            "/register/verify",
        );
        let (status, reply_after) = self
            .post(
                "/api/auth/register/verify",
                json!({ "token": token, "password": "a long enough password" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply} {reply_after}");
        status
    }

    /// The groups of the account `username`, in order.
    async fn groups_of(&self, username: &str) -> Vec<String> {
        let rows = self
            .db
            .query_all_raw(sea_orm::Statement::from_sql_and_values(
                self.db.get_database_backend(),
                match self.db.get_database_backend() {
                    sea_orm::DbBackend::Postgres => {
                        "SELECT g.name FROM auth_group g JOIN auth_user_group m ON m.group_id = g.id \
                         JOIN auth_user u ON u.id = m.user_id WHERE u.username = $1 ORDER BY g.name"
                    }
                    _ => {
                        "SELECT g.name FROM auth_group g JOIN auth_user_group m ON m.group_id = g.id \
                         JOIN auth_user u ON u.id = m.user_id WHERE u.username = ? ORDER BY g.name"
                    }
                },
                [username.into()],
            ))
            .await
            .unwrap();
        rows.iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }
}

#[tokio::test]
async fn a_domain_rule_opens_sign_up_for_its_addresses_with_its_groups() {
    let site = site(Signup::Closed).await;
    assert_eq!(site.register("cal@acme.com").await, StatusCode::FORBIDDEN);

    let page = site.root.get(&site.app, "/admin/auth/signup").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("sign-up is closed"), "{}", page.body);
    assert!(page.body.contains("No rules yet"));
    let added = site
        .root
        .add_rule(
            &site.app,
            "kind=domain&value=%40Acme.com&group=customers&note=Acme+staff",
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);

    assert_eq!(site.register("cal@acme.com").await, StatusCode::OK);
    assert_eq!(
        site.groups_of("cal@acme.com").await,
        ["customers", "everyone"]
    );
    // Only that domain, not one that ends the same way.
    assert_eq!(
        site.register("eve@notacme.com").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        site.register("eve@acme.com.evil.io").await,
        StatusCode::FORBIDDEN
    );

    let page = site.root.get(&site.app, "/admin/auth/signup").await;
    assert!(page.body.contains("Anyone at acme.com"), "{}", page.body);
    assert!(page.body.contains("Acme staff"));
    assert!(page.body.contains("by root"));
    assert!(
        !page.body.contains("Never"),
        "the rule was used: {}",
        page.body
    );
}

#[tokio::test]
async fn an_invited_address_signs_up_until_its_end_date() {
    let site = site(Signup::Closed).await;
    let yesterday = (chrono::Utc::now() - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    site.root
        .add_rule(
            &site.app,
            &format!("kind=address&value=old%40elsewhere.com&expires={yesterday}"),
        )
        .await;
    site.root
        .add_rule(
            &site.app,
            &format!("kind=address&value=Bob%40Elsewhere.com&group=partners&expires={today}"),
        )
        .await;

    assert_eq!(
        site.register("old@elsewhere.com").await,
        StatusCode::FORBIDDEN
    );
    // Through a login link this time; the last day still counts, and case does not matter.
    let (status, _) = site
        .post("/api/auth/link", json!({ "email": "bob@elsewhere.com" }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let token = token_in(
        &site.outbox.last_to("bob@elsewhere.com").await,
        "/login/link",
    );
    let (status, reply) = site
        .post("/api/auth/link/verify", json!({ "token": token }))
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        site.groups_of("bob@elsewhere.com").await,
        ["everyone", "partners"]
    );
    // Only that address of its domain.
    assert_eq!(
        site.register("carol@elsewhere.com").await,
        StatusCode::FORBIDDEN
    );

    let page = site.root.get(&site.app, "/admin/auth/signup").await;
    assert!(
        page.body.contains(&format!("Ended {yesterday}")),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn rules_add_to_the_settings() {
    let site = site(Signup::Domains(vec!["acme.com".into()])).await;
    site.root
        .add_rule(
            &site.app,
            "kind=address&value=ann%40acme.com&group=partners",
        )
        .await;
    assert_eq!(site.register("cal@acme.com").await, StatusCode::OK);
    assert_eq!(site.groups_of("cal@acme.com").await, ["everyone"]);
    // Allowed by the settings anyway, the invitation still brings its groups.
    assert_eq!(site.register("ann@acme.com").await, StatusCode::OK);
    assert_eq!(
        site.groups_of("ann@acme.com").await,
        ["everyone", "partners"]
    );
    let page = site.root.get(&site.app, "/admin/auth/signup").await;
    assert!(
        page.body
            .contains("addresses at acme.com may make an account")
    );
}

#[tokio::test]
async fn the_page_checks_what_it_is_given() {
    let site = site(Signup::Closed).await;
    for (fields, error) in [
        ("kind=domain&value=acme", "is not a domain"),
        ("kind=domain&value=ada%40acme.com", "is not a domain"),
        ("kind=address&value=ada", "is not an e-mail address"),
        ("kind=other&value=acme.com", "choose a domain or an address"),
        (
            "kind=domain&value=acme.com&group=nobody",
            "there is no group",
        ),
        ("kind=domain&value=acme.com&expires=soon", "is not a date"),
    ] {
        let reply = site.root.add_rule(&site.app, fields).await;
        assert_eq!(reply.status, StatusCode::OK, "{fields}");
        assert!(reply.body.contains(error), "{fields}: {}", reply.body);
    }
    site.root
        .add_rule(&site.app, "kind=domain&value=acme.com")
        .await;
    let twice = site
        .root
        .add_rule(&site.app, "kind=domain&value=ACME.com")
        .await;
    assert!(
        twice.body.contains("a rule for `acme.com` already"),
        "{}",
        twice.body
    );
}

#[tokio::test]
async fn only_superusers_change_the_rules_and_removing_one_closes_it_again() {
    let site = site(Signup::Closed).await;
    let staff = Browser::login(&site.app, "staff").await;
    assert_eq!(
        staff.get(&site.app, "/admin/auth/signup").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        staff
            .add_rule(&site.app, "kind=domain&value=acme.com")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let forged = Request::post("/admin/auth/signup")
        .header(header::COOKIE, &site.root.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("_csrf=wrong&kind=domain&value=acme.com"))
        .unwrap();
    assert_eq!(
        send(&site.app, forged).await.0.status,
        StatusCode::FORBIDDEN
    );

    site.root
        .add_rule(&site.app, "kind=domain&value=acme.com")
        .await;
    let page = site.root.get(&site.app, "/admin/auth/signup").await;
    // The template writes `{{ base }}/auth/signup/<id>/delete`; the base comes out escaped.
    let marker = "/auth/signup/";
    let start = page.body.find(marker).unwrap() + marker.len();
    let id: String = page.body[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let removed = site
        .root
        .post(&site.app, &format!("/admin/auth/signup/{id}/delete"), "")
        .await;
    assert_eq!(removed.status, StatusCode::SEE_OTHER, "{}", removed.body);
    assert_eq!(site.register("cal@acme.com").await, StatusCode::FORBIDDEN);
    assert_eq!(site.outbox.count_to("cal@acme.com").await, 0);
}
