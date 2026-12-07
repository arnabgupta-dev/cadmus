//! The audit log: who changed what, through the admin, the API and the app's own code.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::audit::entry;
use cadmus::{App, AuditEntry, AuthConfig, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "note")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub title: String,
        pub body: Option<String>,
        pub owner: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    #[async_trait::async_trait]
    impl ActiveModelBehavior for ActiveModel {
        async fn before_save<C: ConnectionTrait>(
            self,
            _db: &C,
            _insert: bool,
        ) -> Result<Self, DbErr> {
            if matches!(&self.title, sea_orm::ActiveValue::Set(t) if t == "forbidden") {
                return Err(cadmus::invalid("title", "is not allowed"));
            }
            Ok(self)
        }
    }
}

mod tag {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "tag")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod note_tag {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "note_tag")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub note_id: i32,
        pub tag_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::note::Entity",
            from = "Column::NoteId",
            to = "super::note::Column::Id",
            on_delete = "Cascade"
        )]
        Note,
        #[sea_orm(
            belongs_to = "super::tag::Entity",
            from = "Column::TagId",
            to = "super::tag::Column::Id",
            on_delete = "Cascade"
        )]
        Tag,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

fn new_app(db: &DatabaseConnection, audit: bool) -> App {
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap().api_keys(true))
        .model::<note::Entity>(
            ModelOptions::new()
                .label("Notes")
                .owned_by("owner")
                .many_to_many::<note_tag::Entity>(
                    "tags",
                    note_tag::Column::NoteId,
                    note_tag::Column::TagId,
                ),
        )
        .model::<tag::Entity>(ModelOptions::new().label("Tags").not_audited());
    if audit { app.audit_log() } else { app }
}

/// Tags `red` (1) and `blue` (2); superuser root.
async fn setup(audit: bool) -> (Router, DatabaseConnection, Browser) {
    let db = common::database().await;
    let app = new_app(&db, audit);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let root = Browser::login(&router, "root").await;
    for name in ["red", "blue"] {
        let reply = root
            .post(&router, "/admin/tag/new", &format!("name={name}"))
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }
    (router, db, root)
}

async fn entries(db: &DatabaseConnection, model: &str) -> Vec<entry::Model> {
    entry::Entity::find()
        .filter(entry::Column::Model.eq(model))
        .order_by_asc(entry::Column::Id)
        .all(db)
        .await
        .unwrap()
}

fn changes(entry: &entry::Model) -> Value {
    serde_json::from_str(&entry.changes).unwrap()
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    /// The page's error, or its status line, for failed assertions.
    fn why(&self) -> String {
        let alert = self
            .body
            .split("role=\"alert\"")
            .nth(1)
            .map(|rest| rest.split("</div>").next().unwrap_or_default().to_owned());
        format!(
            "{}: {}",
            self.status,
            alert.unwrap_or_else(|| self.body.chars().take(300).collect())
        )
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

async fn api(router: &Router, method: &str, path: &str, token: &str, body: Option<Value>) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    send(router, request).await
}

async fn token(router: &Router, username: &str) -> String {
    let body = json!({ "username": username, "password": PASSWORD });
    let request = Request::post("/api/auth/token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let reply = send(router, request).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json()["token"].as_str().unwrap().to_owned()
}

struct Browser {
    cookie: String,
    csrf: String,
}

impl Browser {
    async fn login(router: &Router, username: &str) -> Self {
        let request = Request::post("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password={}",
                PASSWORD.replace(' ', "+")
            )))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let cookie = response.headers()[header::SET_COOKIE]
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
        let home = browser.get(router, "/admin/").await;
        let marker = "name=\"_csrf\" value=\"";
        let start = home.body.find(marker).expect("a CSRF token") + marker.len();
        browser.csrf = home.body[start..].split('"').next().unwrap().to_owned();
        browser
    }

    async fn get(&self, router: &Router, path: &str) -> Reply {
        let request = Request::get(path)
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
            .unwrap();
        send(router, request).await
    }

    async fn post(&self, router: &Router, path: &str, fields: &str) -> Reply {
        let request = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={}&{fields}", self.csrf)))
            .unwrap();
        send(router, request).await
    }

    async fn add_user(&self, router: &Router, username: &str, extra: &str) {
        let fields = format!(
            "username={username}&password={}&is_active=true&is_staff=true&{extra}",
            PASSWORD.replace(' ', "+")
        );
        let reply = self.post(router, "/admin/auth/users/new", &fields).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }
}

#[tokio::test]
async fn admin_changes_are_recorded_with_who_and_what() {
    let (router, db, root) = setup(true).await;
    let made = root
        .post(
            &router,
            "/admin/note/new",
            "title=Plan&body=&owner=root&tags=1",
        )
        .await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.why());
    let changed = root
        .post(
            &router,
            "/admin/note/1",
            "title=Plan+B&body=Details&owner=root&tags=2,%201",
        )
        .await;
    assert_eq!(changed.status, StatusCode::SEE_OTHER, "{}", changed.why());
    // Saving again as it is records nothing.
    root.post(
        &router,
        "/admin/note/1",
        "title=Plan+B&body=Details&owner=root&tags=1,%202",
    )
    .await;
    let deleted = root.post(&router, "/admin/note/1/delete", "").await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.body);

    let log = entries(&db, "note").await;
    let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["create", "update", "delete"]);
    for e in &log {
        assert_eq!(e.username.as_deref(), Some("root"));
        assert_eq!(e.via, "admin");
        assert_eq!(e.object_id, "1");
    }
    assert_eq!(log[0].label, "Plan");
    assert_eq!(changes(&log[0])["title"], json!([null, "Plan"]));
    assert_eq!(changes(&log[0])["tags"], json!([null, [1]]));
    assert_eq!(log[1].label, "Plan B");
    assert_eq!(
        changes(&log[1]),
        json!({
            "title": ["Plan", "Plan B"],
            "body": ["", "Details"],
            "tags": [[1], [1, 2]],
        })
    );
    assert_eq!(changes(&log[2])["title"], json!(["Plan B", null]));
    // A model left out of the log.
    assert!(entries(&db, "tag").await.is_empty());
}

#[tokio::test]
async fn api_changes_say_how_they_were_made_and_refused_ones_leave_nothing() {
    let (router, db, root) = setup(true).await;
    let token = token(&router, "root").await;
    let made = api(
        &router,
        "POST",
        "/api/note",
        &token,
        Some(json!({ "title": "From the API", "owner": "root" })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    // The model's own check refuses it: no change, no entry.
    let refused = api(
        &router,
        "PATCH",
        "/api/note/1",
        &token,
        Some(json!({ "title": "forbidden" })),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.body
    );

    let page = root
        .post(&router, "/admin/auth/api-keys", "name=Script&expires=30")
        .await;
    let key = page
        .body
        .split("data-secret>")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap()
        .to_owned();
    let changed = api(
        &router,
        "PATCH",
        "/api/note/1",
        &key,
        Some(json!({ "body": "by key" })),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);

    let log = entries(&db, "note").await;
    let how: Vec<(&str, &str)> = log
        .iter()
        .map(|e| (e.action.as_str(), e.via.as_str()))
        .collect();
    assert_eq!(how, [("create", "api"), ("update", "api_key")]);

    // The history, through the API.
    let history = api(&router, "GET", "/api/note/1/history", &token, None).await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.body);
    let body = history.json();
    assert_eq!(body["pages"], 1);
    assert_eq!(body["entries"][0]["action"], "update");
    assert_eq!(
        body["entries"][0]["changes"]["body"],
        json!([null, "by key"])
    );
    assert_eq!(body["entries"][1]["username"], "root");
    let docs = api(&router, "GET", "/api/openapi.json", &token, None)
        .await
        .json();
    assert!(docs["paths"]["/api/note/{id}/history"]["get"].is_object());
    assert!(docs["paths"]["/api/tag/{id}/history"].is_null());
}

#[tokio::test]
async fn without_the_table_a_change_is_refused_whole() {
    let db = common::database().await;
    // The log turned on after `migrate` ran without it.
    new_app(&db, false).migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = new_app(&db, true).router().unwrap();
    let token = token(&router, "root").await;
    let made = api(
        &router,
        "POST",
        "/api/note",
        &token,
        Some(json!({ "title": "x", "owner": "root" })),
    )
    .await;
    assert_eq!(made.status, StatusCode::INTERNAL_SERVER_ERROR);
    let listed = api(&router, "GET", "/api/note", &token, None).await;
    assert_eq!(
        listed.json()["meta"]["total"],
        0,
        "the row went with the entry: {}",
        listed.body
    );
}

#[tokio::test]
async fn the_history_and_log_pages_show_what_each_account_may_see() {
    let (router, db, root) = setup(true).await;
    root.post(&router, "/admin/note/new", "title=Root%27s&owner=root")
        .await;
    root.add_user(
        &router,
        "sam",
        "perm=note:view&perm=note:add&perm=note:change",
    )
    .await;
    let sam = Browser::login(&router, "sam").await;
    let made = sam.post(&router, "/admin/note/new", "title=Sam%27s").await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.why());
    let page = sam.get(&router, "/admin/note/2").await;
    assert!(page.body.contains("/note/2/history\""), "a History link");
    let history = sam.get(&router, "/admin/note/2/history").await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.body);
    assert!(history.body.contains("History of Sam&#x27;s"));
    assert!(history.body.contains("Added"));
    // Only their own notes.
    assert_eq!(
        sam.get(&router, "/admin/note/1/history").await.status,
        StatusCode::NOT_FOUND
    );
    // The whole log is for superusers.
    assert_eq!(
        sam.get(&router, "/admin/system/audit").await.status,
        StatusCode::FORBIDDEN
    );
    assert!(!sam.get(&router, "/admin/").await.body.contains("Audit log"));

    let log = root.get(&router, "/admin/system/audit").await;
    assert_eq!(log.status, StatusCode::OK);
    assert!(log.body.contains("Root&#x27;s") && log.body.contains("Sam&#x27;s"));
    assert!(
        log.body.contains("sam"),
        "the account made by root is there too"
    );
    let by_sam = root.get(&router, "/admin/system/audit?user=sam").await;
    assert!(by_sam.body.contains("Sam&#x27;s") && !by_sam.body.contains("Root&#x27;s"));
    let users = root
        .get(&router, "/admin/system/audit?model=auth_user")
        .await;
    assert!(users.body.contains("note:view") && !users.body.contains("Sam&#x27;s"));

    // A deleted note's history stays, for superusers.
    root.post(&router, "/admin/note/2/delete", "").await;
    let gone = root.get(&router, "/admin/note/2/history").await;
    assert_eq!(gone.status, StatusCode::OK);
    assert!(gone.body.contains("This record was deleted"));
    assert_eq!(
        sam.get(&router, "/admin/note/2/history").await.status,
        StatusCode::NOT_FOUND
    );
    // A model left out has no History.
    assert!(
        !root
            .get(&router, "/admin/tag/1")
            .await
            .body
            .contains("History")
    );
    assert_eq!(entries(&db, "note").await.len(), 3);
}

#[tokio::test]
async fn account_and_group_changes_are_recorded_without_passwords() {
    let (router, db, root) = setup(true).await;
    let made = root
        .post(
            &router,
            "/admin/auth/groups/new",
            "name=Editors&perm=note:change",
        )
        .await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.why());
    root.add_user(&router, "sam", "perm=note:view&group=1")
        .await;
    let id = cadmus::user::Entity::find()
        .filter(cadmus::user::Column::Username.eq("sam"))
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .id;
    let changed = root
        .post(
            &router,
            &format!("/admin/auth/users/{id}"),
            "username=sam&password=another+long+password&is_active=true&is_staff=true&is_superuser=true",
        )
        .await;
    assert_eq!(changed.status, StatusCode::SEE_OTHER, "{}", changed.why());
    root.post(&router, "/admin/auth/groups/1/delete", "").await;

    let groups = entries(&db, "auth_group").await;
    assert_eq!(groups.len(), 2);
    assert_eq!(
        changes(&groups[0])["permissions"],
        json!([null, ["note:change"]])
    );
    assert_eq!(groups[1].action, "delete");
    let users = entries(&db, "auth_user").await;
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].action, "create");
    assert_eq!(changes(&users[0])["groups"], json!([null, ["Editors"]]));
    assert_eq!(
        changes(&users[1]),
        json!({
            "is_superuser": [false, true],
            "groups": [["Editors"], []],
            "permissions": [["note:view"], []],
            "password": ["(hidden)", "(hidden)"],
        })
    );
    assert!(
        users
            .iter()
            .all(|e| !e.changes.contains("argon2") && !e.changes.contains("another"))
    );
}

#[tokio::test]
async fn app_code_records_entries_of_its_own_and_nothing_is_kept_when_off() {
    let (router, db, root) = setup(false).await;
    root.post(&router, "/admin/note/new", "title=Quiet&owner=root")
        .await;
    let page = root.get(&router, "/admin/note/1").await;
    assert!(!page.body.contains("History"));
    assert_eq!(
        root.get(&router, "/admin/system/audit").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        root.get(&router, "/admin/note/1/history").await.status,
        StatusCode::NOT_FOUND
    );

    let (_router, db_on, _root) = setup(true).await;
    let entry = AuditEntry::new("note", "7", "settle")
        .label("Invoice 7")
        .change("status", "open", "settled");
    cadmus::audit::record(&db_on, entry).await.unwrap();
    let log = entries(&db_on, "note").await;
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].via.as_str(), log[0].username.as_deref()),
        ("system", None)
    );
    assert_eq!(changes(&log[0]), json!({ "status": ["open", "settled"] }));
    drop(db);
}

#[tokio::test]
async fn logins_failures_lockouts_and_logouts_are_recorded() {
    let db = common::database().await;
    let auth = AuthConfig::new(SECRET)
        .unwrap()
        .login_limit(2, 120)
        .api_keys(true)
        .client_ip_header("X-Forwarded-For")
        .unwrap();
    let app = App::new(db.clone(), auth)
        .model::<tag::Entity>(ModelOptions::new())
        .audit_log();
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    create_superuser(&db, "ada", PASSWORD).await.unwrap();
    let router = app.router().unwrap();

    let login = |username: &str, password: &str| {
        let body = json!({ "username": username, "password": password });
        Request::post("/api/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-Forwarded-For", "203.0.113.7")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    // An admin login, then logout.
    let root = Browser::login(&router, "root").await;
    let reply = root.post(&router, "/admin/logout", "").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.why());
    // Through the API: a wrong password, then a login and its logout.
    assert_eq!(send(&router, login("ada", "wrong")).await.status, 401);
    let tokens = send(&router, login("ada", PASSWORD)).await.json();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let request = Request::post("/api/auth/logout")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "refresh_token": refresh }).to_string()))
        .unwrap();
    assert_eq!(send(&router, request).await.status, 204);
    // A name that matches no account, until it runs out of attempts; refused again and
    // again while the lock lasts, it is recorded once.
    for expected in [401, 401, 429, 429, 429] {
        assert_eq!(send(&router, login("ghost", "x")).await.status, expected);
    }

    let logged: Vec<(String, String, Option<String>, String)> = entries(&db, "auth_login")
        .await
        .iter()
        .map(|e| {
            (
                e.object_id.clone(),
                e.action.clone(),
                e.username.clone(),
                e.via.clone(),
            )
        })
        .collect();
    let row = |id: &str, action: &str, via: &str| {
        (
            id.to_owned(),
            action.to_owned(),
            Some(id.to_owned()),
            via.to_owned(),
        )
    };
    assert_eq!(
        logged,
        [
            row("root", "login", "admin"),
            row("root", "logout", "admin"),
            row("ada", "login_failed", "api"),
            row("ada", "login", "api"),
            row("ada", "logout", "api"),
            row("ghost", "login_failed", "api"),
            row("ghost", "login_failed", "api"),
            row("ghost", "locked_out", "api"),
        ]
    );
    // A name longer than any account's is kept cut.
    let long = "g".repeat(300);
    assert_eq!(send(&router, login(&long, "x")).await.status, 401);
    let last = entries(&db, "auth_login").await.pop().unwrap();
    assert_eq!(last.object_id.len(), 254);

    let failed = &entries(&db, "auth_login").await[2];
    assert_eq!(
        changes(failed),
        json!({ "address": [null, "203.0.113.7"], "reason": [null, "wrong password"] })
    );

    // An API key made by its owner is recorded on the account.
    let access = tokens["token"].as_str().unwrap();
    let made = api(
        &router,
        "POST",
        "/api/auth/me/api-keys",
        access,
        Some(json!({ "name": "laptop", "password": PASSWORD })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let key = entries(&db, "auth_user").await;
    let key = key
        .iter()
        .find(|e| e.action == "api_key_created")
        .expect("an entry");
    assert_eq!(
        (key.label.as_str(), key.username.as_deref()),
        ("ada", Some("ada"))
    );
    assert_eq!(changes(key)["name"], json!([null, "laptop"]));

    // The audit log page lists them under Logins.
    let root = Browser::login(&router, "root").await;
    let page = root
        .get(&router, "/admin/system/audit?model=auth_login")
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.why());
    assert!(
        page.body.contains("Logins") && page.body.contains("locked_out"),
        "{}",
        page.why()
    );
}

/// A server of the new version on a database `migrate` has not yet given the column for staff
/// signed in as others still records changes.
#[tokio::test]
async fn changes_are_recorded_before_migrate_adds_the_impersonator_column() {
    use sea_orm::ConnectionTrait;
    let (router, db, root) = setup(true).await;
    db.execute_unprepared("ALTER TABLE audit_entry DROP COLUMN impersonator")
        .await
        .unwrap();
    let reply = root
        .post(&router, "/admin/note/new", "title=later&owner=root")
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.why());
    assert_eq!(entries(&db, "note").await.len(), 1);
}

/// `audit_log_keep` deletes the entries past their time with a job, and keeps the rest.
#[tokio::test]
async fn entries_past_their_time_are_deleted_by_a_job() {
    use sea_orm::sea_query::Expr;
    let db = common::database().await;
    let app = new_app(&db, false).audit_log_keep(std::time::Duration::from_secs(30 * 24 * 3600));
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let root = Browser::login(&router, "root").await;
    for title in ["old", "older", "new"] {
        let reply = root
            .post(
                &router,
                "/admin/note/new",
                &format!("title={title}&owner=root"),
            )
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.why());
    }
    let notes = entries(&db, "note").await;
    assert_eq!(notes.len(), 3, "the audit log is on");
    let long_ago = chrono::Utc::now() - chrono::Duration::days(40);
    entry::Entity::update_many()
        .col_expr(entry::Column::At, Expr::value(long_ago))
        .filter(entry::Column::Id.is_in([notes[0].id, notes[1].id]))
        .exec(&db)
        .await
        .unwrap();

    app.run_job("audit_log_trim").await.unwrap();
    let left = entries(&db, "note").await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].label, "new");
}
