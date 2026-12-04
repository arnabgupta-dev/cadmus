//! Actions with pages of their own: on selected rows, on a record and on the list, with
//! fields, a question, a permission, and a message or a page of results.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use cadmus::{
    ActionField, ActionOutcome, AdminError, App, AuthConfig, ModelAction, ModelOptions,
    acting_user, create_superuser,
};
use http_body_util::BodyExt;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use tower::ServiceExt;

mod common;

mod invoice {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "invoice")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub number: String,
        pub status: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

/// What the actions saw: who asked (from the context and from `acting_user`), the ids and
/// the values.
type Seen = Arc<Mutex<Vec<String>>>;

fn options(db: &DatabaseConnection, seen: &Seen) -> ModelOptions {
    let (refund_db, refund_seen, sweep_seen) = (db.clone(), seen.clone(), seen.clone());
    ModelOptions::new()
        .label("Invoices")
        .permission("refund", "Refund invoices")
        .add_action(
            ModelAction::new("refund", "Refund", move |ctx| {
                let (db, seen) = (refund_db.clone(), refund_seen.clone());
                async move {
                    let amount = ctx.value("amount").unwrap().to_owned();
                    if amount == "666" {
                        return Err(AdminError::BadInput {
                            field: "amount".into(),
                            message: "that amount is cursed".into(),
                        });
                    }
                    let acting = acting_user().map(|a| a.username).unwrap_or_default();
                    seen.lock().unwrap().push(format!(
                        "refund {} by {} ({acting}) for {amount} because {}",
                        ctx.ids().join(","),
                        ctx.username(),
                        ctx.value("reason").unwrap_or("-"),
                    ));
                    invoice::Entity::update_many()
                        .col_expr(invoice::Column::Status, Expr::value("refunded"))
                        .filter(
                            invoice::Column::Id
                                .is_in(ctx.ids().iter().map(|id| id.parse::<i32>().unwrap())),
                        )
                        .exec(&db)
                        .await?;
                    Ok(ActionOutcome::message(format!(
                        "Refunded {} invoices.",
                        ctx.ids().len()
                    )))
                }
            })
            .on_record()
            .on_selected()
            .permission("refund")
            .field(ActionField::decimal("amount", "Amount").required())
            .field(ActionField::long_text("reason", "Reason"))
            .confirm("Refund the customer? This cannot be undone.")
            .danger(),
        )
        .add_action(
            ModelAction::new("portal_key", "New portal key", |ctx| async move {
                Ok(ActionOutcome::show("A new portal key")
                    .text(format!("For invoice {}.", ctx.ids()[0]))
                    .value("Key", "pk_live_0123456789"))
            })
            .on_record(),
        )
        .add_action(
            ModelAction::new("sweep", "Sweep", move |ctx| {
                let seen = sweep_seen.clone();
                async move {
                    seen.lock().unwrap().push(format!(
                        "sweep by {} on {:?}",
                        ctx.username(),
                        ctx.ids()
                    ));
                    Ok(ActionOutcome::done())
                }
            })
            .on_list(),
        )
}

struct Site {
    app: Router,
    db: DatabaseConnection,
    seen: Seen,
}

async fn setup() -> Site {
    let db = common::database().await;
    let seen = Seen::default();
    let app = App::new(
        db.clone(),
        AuthConfig::new(SECRET).unwrap().cookie_secure(false),
    )
    .model::<invoice::Entity>(options(&db, &seen));
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    common::create_staff(&db, "clerk", PASSWORD).await;
    for number in ["INV-1", "INV-2", "INV-3"] {
        invoice::ActiveModel {
            number: Set(number.into()),
            status: Set("open".into()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    Site {
        app: app.router().unwrap(),
        db,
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

    async fn bulk(
        &self,
        app: &Router,
        model: &str,
        action: &str,
        ids: &[&str],
        back: &str,
    ) -> Reply {
        let mut body = format!(
            "_csrf={}&action={action}&back={}",
            self.csrf,
            back.replace('&', "%26").replace('=', "%3D")
        );
        for id in ids {
            body.push_str(&format!("&ids={id}"));
        }
        send(
            app,
            Request::post(format!("/admin/{model}/bulk"))
                .header(header::COOKIE, &self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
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

async fn statuses(db: &DatabaseConnection) -> Vec<String> {
    let mut rows = invoice::Entity::find().all(db).await.unwrap();
    rows.sort_by_key(|r| r.id);
    rows.into_iter().map(|r| r.status).collect()
}

#[tokio::test]
async fn a_record_action_asks_first_then_runs_as_the_account_that_asked() {
    let site = setup().await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let page = root.get(&site.app, "/admin/invoice/2").await;
    assert!(
        page.body
            .contains(r#"invoice/actions/refund?id=2">Refund</a>"#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(">New portal key</button>"),
        "{}",
        page.body
    );

    let form = root
        .get(&site.app, "/admin/invoice/actions/refund?id=2")
        .await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    assert!(
        form.body
            .contains("Refund the customer? This cannot be undone.")
    );
    assert!(
        form.body.contains("INV-2") && form.body.contains(r#"name="amount""#),
        "{}",
        form.body
    );
    assert!(form.body.contains("solid-danger"));

    // Left out, a required value is asked for again; nothing runs.
    let missing = root
        .post(
            &site.app,
            "/admin/invoice/actions/refund",
            "ids=2&record=2&reason=late",
        )
        .await;
    assert_eq!(missing.status, StatusCode::OK);
    assert!(
        missing.body.contains("Amount: this field is required"),
        "{}",
        missing.body
    );
    assert!(
        missing.body.contains(">late</textarea>"),
        "what was typed stays"
    );
    // The action's own refusal is shown the same way.
    let cursed = root
        .post(
            &site.app,
            "/admin/invoice/actions/refund",
            "ids=2&record=2&amount=666",
        )
        .await;
    assert!(
        cursed.body.contains("that amount is cursed"),
        "{}",
        cursed.body
    );
    assert_eq!(statuses(&site.db).await, ["open", "open", "open"]);

    let done = root
        .post(
            &site.app,
            "/admin/invoice/actions/refund",
            "ids=2&record=2&amount=12.50&reason=late",
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let back = location(&done).to_owned();
    assert!(back.starts_with("/admin/invoice/2?message="), "{back}");
    assert_eq!(statuses(&site.db).await, ["open", "refunded", "open"]);
    assert_eq!(
        *site.seen.lock().unwrap(),
        ["refund 2 by root (root) for 12.50 because late"]
    );
    let page = root.get(&site.app, &back).await;
    assert!(page.body.contains("Refunded 1 invoices."), "{}", page.body);
    // A message cannot be made up in a link.
    let forged = root
        .get(&site.app, "/admin/invoice/2?message=Your+account+is+closed")
        .await;
    assert!(!forged.body.contains("account is closed"));
}

#[tokio::test]
async fn selected_rows_go_through_the_same_page() {
    let site = setup().await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let list = root.get(&site.app, "/admin/invoice").await;
    assert!(
        list.body
            .contains(r#"<option value="refund">Refund</option>"#),
        "{}",
        list.body
    );
    assert!(
        !list.body.contains(r#"<option value="portal_key">"#),
        "offered on records only"
    );

    let asked = root
        .bulk(&site.app, "invoice", "refund", &["1", "3"], "q=INV")
        .await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    assert!(
        asked.body.contains("For 2 selected records:"),
        "{}",
        asked.body
    );
    assert!(asked.body.contains("INV-1") && asked.body.contains("INV-3"));
    let done = root
        .post(
            &site.app,
            "/admin/invoice/actions/refund",
            "ids=1&ids=3&back=q%3DINV&amount=5",
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert!(
        location(&done).starts_with("/admin/invoice?q=INV&message="),
        "{}",
        location(&done)
    );
    assert_eq!(statuses(&site.db).await, ["refunded", "open", "refunded"]);
}

#[tokio::test]
async fn results_shown_once_and_list_actions() {
    let site = setup().await;
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    let shown = root
        .post(
            &site.app,
            "/admin/invoice/actions/portal_key",
            "ids=1&record=1",
        )
        .await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
    assert!(
        shown.body.contains("pk_live_0123456789") && shown.body.contains("Shown only now"),
        "{}",
        shown.body
    );
    assert!(shown.body.contains("For invoice 1."));

    let list = root.get(&site.app, "/admin/invoice").await;
    assert!(list.body.contains(">Sweep</button>"), "{}", list.body);
    let swept = root
        .post(&site.app, "/admin/invoice/actions/sweep", "back=")
        .await;
    assert_eq!(swept.status, StatusCode::SEE_OTHER);
    let page = root.get(&site.app, location(&swept)).await;
    assert!(page.body.contains("Sweep: done."), "{}", page.body);
    assert_eq!(*site.seen.lock().unwrap(), ["sweep by root on []"]);

    // Each runs only where it is offered.
    let many = root
        .post(
            &site.app,
            "/admin/invoice/actions/portal_key",
            "ids=1&ids=2",
        )
        .await;
    assert_eq!(
        many.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        many.body
    );
    let on_rows = root
        .post(&site.app, "/admin/invoice/actions/sweep", "ids=1")
        .await;
    assert_eq!(
        on_rows.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        on_rows.body
    );
    let none = root
        .post(&site.app, "/admin/invoice/actions/refund", "amount=1")
        .await;
    assert_eq!(none.status, StatusCode::UNPROCESSABLE_ENTITY);
    let missing = root
        .get(&site.app, "/admin/invoice/actions/refund?id=99")
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_action_needs_its_permission_and_the_csrf_token() {
    let site = setup().await;
    // The clerk may change invoices but not refund them.
    let root = Browser::login(&site.app, "root", PASSWORD).await;
    sea_orm::ConnectionTrait::execute_unprepared(
        &site.db,
        "INSERT INTO auth_user_permission (user_id, model, action) SELECT id, 'invoice', 'change' FROM auth_user WHERE username = 'clerk'",
    )
    .await
    .unwrap();
    let clerk = Browser::login(&site.app, "clerk", PASSWORD).await;
    let page = clerk.get(&site.app, "/admin/invoice/1").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("actions/refund"), "{}", page.body);
    assert!(page.body.contains("New portal key"), "needs only change");
    let refused = clerk
        .post(&site.app, "/admin/invoice/actions/refund", "ids=1&amount=1")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let refused = clerk
        .get(&site.app, "/admin/invoice/actions/refund?id=1")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let list = clerk.get(&site.app, "/admin/invoice").await;
    assert!(!list.body.contains(r#"<option value="refund">"#));

    let forged = send(
        &site.app,
        Request::post("/admin/invoice/actions/sweep")
            .header(header::COOKIE, &root.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("_csrf=wrong"))
            .unwrap(),
    )
    .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert!(site.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn misplaced_actions_are_refused_at_start() {
    let db = common::database().await;
    let no_permission = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<invoice::Entity>(
            ModelOptions::new().add_action(
                ModelAction::new("refund", "Refund", |_ctx| async {
                    Ok(ActionOutcome::done())
                })
                .permission("refund"),
            ),
        );
    let error = no_permission.router().expect_err("refused").to_string();
    assert!(error.contains("ModelOptions::permission"), "{error}");
    let twice = App::new(db.clone(), AuthConfig::new(SECRET).unwrap()).model::<invoice::Entity>(
        ModelOptions::new()
            .action("archive", "Archive", |_ids| async { Ok(()) })
            .add_action(ModelAction::new("archive", "Archive", |_ctx| async {
                Ok(ActionOutcome::done())
            })),
    );
    assert!(
        twice
            .router()
            .expect_err("refused")
            .to_string()
            .contains("twice")
    );
    let taken = App::new(db, AuthConfig::new(SECRET).unwrap()).model::<invoice::Entity>(
        ModelOptions::new().add_action(
            ModelAction::new("a", "A", |_ctx| async { Ok(ActionOutcome::done()) })
                .field(ActionField::text("ids", "Ids")),
        ),
    );
    assert!(
        taken
            .router()
            .expect_err("refused")
            .to_string()
            .contains("taken")
    );
}
