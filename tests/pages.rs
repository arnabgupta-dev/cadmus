//! Pages of the project's own in the admin, and the dashboard on its home page.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use cadmus::{
    ActionField, AdminError, AdminPage, App, AuthConfig, Chart, ModelOptions, PageContent,
    PageForm, Stat, Table, acting_user, create_superuser,
};
use http_body_util::BodyExt;
use sea_orm::DatabaseConnection;
use tower::ServiceExt;

mod common;

mod store {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "store")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod page {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "pages")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

type Seen = Arc<Mutex<Vec<String>>>;

fn app(db: &DatabaseConnection, seen: &Seen, dashboard_fails: bool) -> App {
    let sweep_seen = seen.clone();
    App::new(
        db.clone(),
        AuthConfig::new(SECRET).unwrap().cookie_secure(false),
    )
    .model::<store::Entity>(
        ModelOptions::new()
            .label("Stores")
            .permission("sweep", "Sweep stores"),
    )
    .admin_page(AdminPage::new(
        "report",
        "Weekly report",
        |req| async move {
            Ok(PageContent::new()
                .heading("This week")
                .text(format!("Made for {}.", req.username()))
                .stats([Stat::new("Orders", "1,204").note("+12% on last week")])
                .table(
                    Table::new(["Store", "Orders"])
                        .link_row(["Lyon", "700"], req.admin_url("store/1"))
                        .row(["<b>Nice</b>", "504"]),
                )
                .chart(
                    Chart::bar("Orders by day")
                        .labels(["Mon", "Tue"])
                        .series("Orders", [3.0, 5.0]),
                )
                .links([("All stores", req.admin_url("store"))])
                .html("<p class=\"mine\">Raw</p>"))
        },
    ))
    .admin_page(
        AdminPage::new("sweep", "Store sweep", move |req| {
            let seen = sweep_seen.clone();
            async move {
                if req.is_post() {
                    let days: i64 = req.parse("older_than_days")?;
                    if days < 1 {
                        return Err(AdminError::BadInput {
                            field: "older_than_days".into(),
                            message: "at least one day".into(),
                        });
                    }
                    let acting = acting_user().map(|a| a.username).unwrap_or_default();
                    seen.lock().unwrap().push(format!(
                        "{} ({acting}) swept {days} via {:?}",
                        req.username(),
                        req.form_name()
                    ));
                    return Ok(PageContent::redirect(req.url())
                        .notice(format!("Swept stores older than {days} days.")));
                }
                Ok(PageContent::new().text("Moves unused stores away.").form(
                    PageForm::new("Sweep now")
                        .named("sweep")
                        .field(
                            ActionField::integer("older_than_days", "Unused for (days)")
                                .required()
                                .default("90"),
                        )
                        .field(ActionField::long_text("note", "Note"))
                        .danger(),
                ))
            }
        })
        .permission("store", "sweep"),
    )
    .admin_page(
        AdminPage::new("vault", "Vault", |req| async move {
            Ok(PageContent::new().text(format!("q={}", req.query("q").unwrap_or("-"))))
        })
        .superuser()
        .hidden(),
    )
    .dashboard(move |req| async move {
        if dashboard_fails {
            return Err(AdminError::Config("the warehouse is down".into()));
        }
        let mut content = PageContent::new().stats([Stat::new("Revenue", "€12,400")]);
        if req.has_permission("store", "sweep") {
            content = content.links([("Sweep", req.admin_url("pages/sweep"))]);
        }
        Ok(content.form(PageForm::new("Never shown")))
    })
}

struct Site {
    app: Router,
    seen: Seen,
}

async fn setup(dashboard_fails: bool) -> Site {
    let db = common::database().await;
    let seen = Seen::default();
    let app = app(&db, &seen, dashboard_fails);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    common::create_staff(&db, "clerk", PASSWORD).await;
    Site {
        app: app.router().unwrap(),
        seen,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

struct Browser {
    cookie: String,
    csrf: String,
}

impl Browser {
    async fn login(app: &Router, username: &str, password: &str) -> Self {
        let reply = send(
            app,
            Request::post("/admin/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "username={username}&password={}",
                    password.replace(' ', "+")
                )))
                .unwrap(),
        )
        .await;
        let cookie = reply
            .headers
            .get(header::SET_COOKIE)
            .expect("logged in")
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let mut browser = Self {
            cookie,
            csrf: String::new(),
        };
        let home = browser.get(app, "/admin/").await;
        browser.csrf = home
            .body
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .to_owned();
        browser
    }

    async fn get(&self, app: &Router, path: &str) -> Reply {
        send(
            app,
            Request::get(path)
                .header(header::COOKIE, &self.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post(&self, app: &Router, path: &str, fields: &str) -> Reply {
        send(
            app,
            Request::post(path)
                .header(header::COOKIE, &self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={}&{fields}", self.csrf)))
                .unwrap(),
        )
        .await
    }
}

fn location(reply: &Reply) -> &str {
    reply
        .headers
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_page_shows_its_blocks_in_the_admin_layout() {
    let site = setup(false).await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let home = root.get(&site.app, "/admin/").await;
    assert!(
        home.body.contains(">Weekly report</span>") && home.body.contains(">Store sweep</span>"),
        "{}",
        home.body
    );
    assert!(!home.body.contains(">Vault</span>"), "hidden from the menu");

    let page = root.get(&site.app, "/admin/pages/report").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for expected in [
        "<h1>Weekly report</h1>",
        "Made for root.",
        "1,204",
        "+12% on last week",
        r#"store&#x2f;1">Lyon</a>"#,
        "&lt;b&gt;Nice&lt;&#x2f;b&gt;",
        "<svg viewBox",
        "Orders by day",
        r#"<p class="mine">Raw</p>"#,
        r#"aria-current="page""#,
    ] {
        assert!(page.body.contains(expected), "{expected} in {}", page.body);
    }
    let vault = root.get(&site.app, "/admin/pages/vault?q=gold").await;
    assert!(vault.body.contains("q=gold"), "{}", vault.body);
    let missing = root.get(&site.app, "/admin/pages/nope").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn forms_go_back_to_their_page() {
    let site = setup(false).await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let page = root.get(&site.app, "/admin/pages/sweep").await;
    assert!(
        page.body.contains(r#"pages&#x2f;sweep" data-busy"#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"value="90""#) && page.body.contains("solid-danger"),
        "{}",
        page.body
    );

    let refused = root
        .post(
            &site.app,
            "/admin/pages/sweep",
            "_form=sweep&older_than_days=0&note=careful",
        )
        .await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused.body.contains("at least one day"),
        "{}",
        refused.body
    );
    assert!(
        refused.body.contains(">careful</textarea>") && refused.body.contains(r#"value="0""#),
        "what was typed stays"
    );
    let unparsed = root
        .post(&site.app, "/admin/pages/sweep", "older_than_days=soon")
        .await;
    assert!(
        unparsed
            .body
            .contains("older_than_days: this value is not valid"),
        "{}",
        unparsed.body
    );
    assert!(site.seen.lock().unwrap().is_empty());

    let done = root
        .post(
            &site.app,
            "/admin/pages/sweep",
            "_form=sweep&older_than_days=30",
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let to = location(&done).to_owned();
    assert!(to.starts_with("/admin/pages/sweep?message="), "{to}");
    assert_eq!(
        *site.seen.lock().unwrap(),
        [r#"root (root) swept 30 via Some("sweep")"#]
    );
    let after = root.get(&site.app, &to).await;
    assert!(
        after.body.contains("Swept stores older than 30 days."),
        "{}",
        after.body
    );
    let forged = root
        .get(&site.app, "/admin/pages/sweep?message=Hacked")
        .await;
    assert!(!forged.body.contains("Hacked"));

    let no_token = send(
        &site.app,
        Request::post("/admin/pages/sweep")
            .header(header::COOKIE, &root.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("_csrf=wrong&older_than_days=30"))
            .unwrap(),
    )
    .await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    assert_eq!(site.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pages_are_shown_only_to_who_may_open_them() {
    let site = setup(false).await;
    let clerk = Browser::login(&site.app, "clerk", PASSWORD).await;
    let home = clerk.get(&site.app, "/admin/").await;
    assert!(home.body.contains(">Weekly report</span>"), "{}", home.body);
    assert!(!home.body.contains(">Store sweep</span>"));
    assert_eq!(
        clerk.get(&site.app, "/admin/pages/report").await.status,
        StatusCode::OK
    );
    assert_eq!(
        clerk.get(&site.app, "/admin/pages/sweep").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        clerk.get(&site.app, "/admin/pages/vault").await.status,
        StatusCode::FORBIDDEN
    );
    let posted = clerk
        .post(&site.app, "/admin/pages/sweep", "older_than_days=5")
        .await;
    assert_eq!(posted.status, StatusCode::FORBIDDEN);
    assert!(site.seen.lock().unwrap().is_empty());
    // Not logged in: the login page.
    let visitor = send(
        &site.app,
        Request::get("/admin/pages/report")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(visitor.status.is_redirection(), "{}", visitor.status);
}

#[tokio::test]
async fn the_dashboard_sits_above_the_models() {
    let site = setup(false).await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let home = root.get(&site.app, "/admin/").await;
    assert!(home.body.contains("€12,400"), "{}", home.body);
    assert!(
        home.body.contains(r#"pages&#x2f;sweep">Sweep</a>"#),
        "{}",
        home.body
    );
    assert!(
        !home.body.contains("Never shown"),
        "no forms on the dashboard"
    );
    let clerk = Browser::login(&site.app, "clerk", PASSWORD).await;
    let home = clerk.get(&site.app, "/admin/").await;
    assert!(home.body.contains("€12,400") && !home.body.contains(">Sweep</a>"));

    let broken = setup(true).await;
    let root = Browser::login(&broken.app, "root", PASSWORD).await;
    let home = root.get(&broken.app, "/admin/").await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(
        home.body.contains("The dashboard is unavailable just now."),
        "{}",
        home.body
    );
    assert!(!home.body.contains("warehouse"));
}

#[tokio::test]
async fn misnamed_pages_are_refused_at_start() {
    let db = common::database().await;
    let page = || AdminPage::new("report", "Report", |_req| async { Ok(PageContent::new()) });
    let check = |app: App| app.router().expect_err("refused").to_string();
    let base = || {
        App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
            .model::<store::Entity>(ModelOptions::new())
    };
    assert!(check(base().admin_page(page()).admin_page(page())).contains("twice"));
    let bad = AdminPage::new("Big Page", "B", |_req| async { Ok(PageContent::new()) });
    assert!(check(base().admin_page(bad)).contains("lowercase"));
    assert!(
        check(base().admin_page(page().permission("shop", "view"))).contains("no model `shop`")
    );
    assert!(
        check(base().admin_page(page().permission("store", "sweep")))
            .contains("ModelOptions::permission")
    );
    let clash = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<page::Entity>(ModelOptions::new())
        .admin_page(page());
    assert!(check(clash).contains("`pages`"));
}
