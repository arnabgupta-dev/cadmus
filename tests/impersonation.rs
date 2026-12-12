//! Staff signing in as other accounts: the grant the token carries, checked on every
//! request, the rules on who may sign in as whom, and the audit log naming both.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use cadmus::audit::entry;
use cadmus::{App, AuthConfig, Impersonation, ModelOptions, create_superuser};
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
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";
const HANDOFF: &str = "https://console.example.com/impersonate";

fn new_app(db: &DatabaseConnection, impersonation: bool) -> App {
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<note::Entity>(ModelOptions::new().label("Notes"))
        .audit_log();
    if impersonation {
        app.impersonation(Impersonation::new().handoff_url(HANDOFF))
    } else {
        app
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The value of the cookie `name` this answer sets.
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|v| v.split(';').next())
            .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
            .map(str::to_owned)
    }

    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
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
    reply.json()["access_token"].as_str().unwrap().to_owned()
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
        let reply = send(router, request).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        Self::with_cookie(
            router,
            format!("admin_token={}", reply.cookie("admin_token").unwrap()),
        )
        .await
    }

    async fn with_cookie(router: &Router, cookie: String) -> Self {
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
            "username={username}&password={}&is_active=true&{extra}",
            PASSWORD.replace(' ', "+")
        );
        let reply = self.post(router, "/admin/auth/users/new", &fields).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }
}

async fn id_of(db: &DatabaseConnection, username: &str) -> i32 {
    cadmus::user::Entity::find()
        .filter(cadmus::user::Column::Username.eq(username))
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .id
}

/// Superusers `root` and `boss`; staff `helper` in the group Support (1), which may sign in
/// as others; staff `editor` without it; and `customer`, who uses the API only.
async fn setup(impersonation: bool) -> (Router, DatabaseConnection, Browser) {
    let db = common::database().await;
    let app = new_app(&db, impersonation);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    create_superuser(&db, "boss", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let root = Browser::login(&router, "root").await;
    let perms = if impersonation {
        "perm=auth_user:impersonate_user&perm=note:view"
    } else {
        "perm=note:view"
    };
    let made = root
        .post(
            &router,
            "/admin/auth/groups/new",
            &format!("name=Support&{perms}"),
        )
        .await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.body);
    root.add_user(&router, "helper", "is_staff=true&group=1")
        .await;
    root.add_user(&router, "editor", "is_staff=true&perm=note:view")
        .await;
    root.add_user(&router, "customer", "perm=note:view&perm=note:add")
        .await;
    (router, db, root)
}

async fn start(router: &Router, staff_token: &str, body: Value) -> Reply {
    api(
        router,
        "POST",
        "/api/auth/impersonate",
        staff_token,
        Some(body),
    )
    .await
}

#[tokio::test]
async fn staff_sign_in_as_an_account_through_the_api_and_the_audit_log_names_both() {
    let (router, db, _) = setup(true).await;
    let helper = token(&router, "helper").await;

    let started = start(
        &router,
        &helper,
        json!({ "username": "customer", "reason": "ticket 7", "minutes": 5 }),
    )
    .await;
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.body);
    let answer = started.json();
    assert_eq!(answer["impersonation"]["username"], "customer");
    assert_eq!(answer["impersonation"]["by"], "helper");
    assert_eq!(answer["impersonation"]["reason"], "ticket 7");
    let expires_in = answer["expires_in"].as_u64().unwrap();
    assert!((290..=300).contains(&expires_in), "{expires_in}");
    assert!(answer.get("refresh_token").is_none(), "never refreshed");
    let as_customer = answer["access_token"].as_str().unwrap().to_owned();

    let me = api(&router, "GET", "/api/auth/me", &as_customer, None).await;
    assert_eq!(me.json()["username"], "customer");
    assert_eq!(me.json()["impersonated_by"], "helper");
    assert_eq!(me.json()["staff"], false);

    // The account's permissions, not the member of staff's.
    let made = api(
        &router,
        "POST",
        "/api/note",
        &as_customer,
        Some(json!({"title": "hi"})),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let id = made.json()["id"].as_i64().unwrap();
    let history = api(
        &router,
        "GET",
        &format!("/api/note/{id}/history"),
        &as_customer,
        None,
    )
    .await;
    let first = &history.json()["entries"][0];
    assert_eq!(first["username"], "customer");
    assert_eq!(first["impersonator"], "helper");

    // Not the account's password, two-factor login or keys, and no sign-in from a sign-in.
    let password = api(
        &router,
        "POST",
        "/api/auth/me/password",
        &as_customer,
        Some(json!({"current": PASSWORD, "password": "another long passphrase"})),
    )
    .await;
    assert_eq!(password.status, StatusCode::FORBIDDEN, "{}", password.body);
    let keys = api(&router, "GET", "/api/auth/me/api-keys", &as_customer, None).await;
    assert_eq!(keys.status, StatusCode::FORBIDDEN);

    // The logins of the account show it.
    let logins: Vec<entry::Model> = entry::Entity::find()
        .filter(entry::Column::Model.eq("auth_login"))
        .filter(entry::Column::ObjectId.eq("customer"))
        .order_by_asc(entry::Column::Id)
        .all(&db)
        .await
        .unwrap();
    let started = logins
        .iter()
        .find(|e| e.action == "impersonation_started")
        .expect("an entry for the start");
    assert_eq!(started.username.as_deref(), Some("helper"));
    assert!(started.changes.contains("ticket 7"), "{}", started.changes);

    // Listed until it ends; ended by the request made under it.
    let list = api(&router, "GET", "/api/auth/impersonations", &helper, None).await;
    assert_eq!(list.json()["impersonations"].as_array().unwrap().len(), 1);
    let ended = api(
        &router,
        "POST",
        "/api/auth/impersonate/end",
        &as_customer,
        None,
    )
    .await;
    assert_eq!(ended.status, StatusCode::NO_CONTENT, "{}", ended.body);
    let after = api(&router, "GET", "/api/auth/me", &as_customer, None).await;
    assert_eq!(after.status, StatusCode::UNAUTHORIZED, "stops at once");
    let list = api(&router, "GET", "/api/auth/impersonations", &helper, None).await;
    assert_eq!(list.json()["impersonations"].as_array().unwrap().len(), 0);
    assert!(
        entry::Entity::find()
            .filter(entry::Column::Action.eq("impersonation_ended"))
            .one(&db)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn who_may_sign_in_as_whom() {
    let (router, _, _) = setup(true).await;
    let helper = token(&router, "helper").await;
    let refused = |reply: &Reply, why: &str| {
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{why}: {}", reply.body);
    };
    refused(
        &start(&router, &helper, json!({"username": "root"})).await,
        "a superuser",
    );
    refused(
        &start(&router, &helper, json!({"username": "editor"})).await,
        "staff, by someone who is not a superuser",
    );
    refused(
        &start(&router, &helper, json!({"username": "helper"})).await,
        "oneself",
    );
    let editor = token(&router, "editor").await;
    refused(
        &start(&router, &editor, json!({"username": "customer"})).await,
        "without the permission",
    );
    let customer = token(&router, "customer").await;
    refused(
        &start(&router, &customer, json!({"username": "customer"})).await,
        "not staff",
    );
    let root = token(&router, "root").await;
    refused(
        &start(&router, &root, json!({"username": "boss"})).await,
        "a superuser, even by one",
    );
    let as_editor = start(&router, &root, json!({"username": "editor"})).await;
    assert_eq!(
        as_editor.status,
        StatusCode::CREATED,
        "superusers may sign in as staff"
    );
    let as_editor = as_editor.json()["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    refused(
        &start(&router, &as_editor, json!({"username": "customer"})).await,
        "from a sign-in as someone",
    );
    let missing = start(&router, &root, json!({"username": "nobody"})).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ending_a_grant_or_taking_the_permission_away_stops_it_at_once() {
    let (router, db, root_browser) = setup(true).await;
    let helper = token(&router, "helper").await;
    let root = token(&router, "root").await;

    // Ended by someone else who may sign in as others.
    let started = start(
        &router,
        &helper,
        json!({"user_id": id_of(&db, "customer").await}),
    )
    .await;
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.body);
    let grant = started.json()["impersonation"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let as_customer = started.json()["access_token"].as_str().unwrap().to_owned();
    assert_eq!(
        api(&router, "GET", "/api/note", &as_customer, None)
            .await
            .status,
        StatusCode::OK
    );
    let ended = api(
        &router,
        "POST",
        "/api/auth/impersonate/end",
        &root,
        Some(json!({"id": grant})),
    )
    .await;
    assert_eq!(ended.status, StatusCode::NO_CONTENT, "{}", ended.body);
    assert_eq!(
        api(&router, "GET", "/api/note", &as_customer, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let again = api(
        &router,
        "POST",
        "/api/auth/impersonate/end",
        &root,
        Some(json!({"id": grant})),
    )
    .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "already ended");

    // The member of staff loses the permission.
    let started = start(&router, &helper, json!({"username": "customer"})).await;
    let as_customer = started.json()["access_token"].as_str().unwrap().to_owned();
    assert_eq!(
        api(&router, "GET", "/api/note", &as_customer, None)
            .await
            .status,
        StatusCode::OK
    );
    let saved = root_browser
        .post(
            &router,
            "/admin/auth/groups/1",
            "name=Support&perm=note:view",
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(
        api(&router, "GET", "/api/note", &as_customer, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn in_the_admin_a_superuser_signs_in_as_staff_and_back() {
    let (router, db, root) = setup(true).await;
    let editor = id_of(&db, "editor").await;

    // The account pages say who may be signed in as.
    let page = root
        .get(&router, &format!("/admin/auth/users/{editor}"))
        .await;
    assert!(page.body.contains("Sign in as editor"), "{}", page.body);
    let boss = root
        .get(
            &router,
            &format!("/admin/auth/users/{}", id_of(&db, "boss").await),
        )
        .await;
    assert!(boss.body.contains("Nobody can sign in as a superuser."));
    // And the permission is in the forms.
    assert!(page.body.contains("auth_user:impersonate_user"));

    let started = root
        .post(
            &router,
            &format!("/admin/auth/users/{editor}/impersonate"),
            "reason=checking",
        )
        .await;
    assert_eq!(started.status, StatusCode::SEE_OTHER, "{}", started.body);
    let own = started
        .cookie("admin_own_token")
        .expect("root's login is kept");
    let switched = Browser::with_cookie(
        &router,
        format!(
            "admin_token={}; admin_own_token={own}",
            started.cookie("admin_token").unwrap()
        ),
    )
    .await;
    let home = switched.get(&router, "/admin/").await;
    assert!(
        home.body
            .contains("You are signed in as <strong>editor</strong>, by root"),
        "{}",
        home.body
    );
    // With the editor's permissions: no account pages.
    assert_eq!(
        switched.get(&router, "/admin/auth/users").await.status,
        StatusCode::FORBIDDEN
    );

    // Root sees it on the editor's page, from another browser.
    let page = root
        .get(&router, &format!("/admin/auth/users/{editor}"))
        .await;
    assert!(
        page.body.contains("is signed in as this account"),
        "{}",
        page.body
    );

    let back = switched
        .post(&router, "/admin/auth/impersonation/end", "")
        .await;
    assert_eq!(back.status, StatusCode::SEE_OTHER, "{}", back.body);
    let restored = back.cookie("admin_token").expect("root's login again");
    assert_eq!(restored, own);
    let root_again = Browser::with_cookie(&router, format!("admin_token={restored}")).await;
    assert_eq!(
        root_again.get(&router, "/admin/auth/users").await.status,
        StatusCode::OK
    );
    // The editor's token from the sign-in no longer works.
    assert_eq!(
        switched.get(&router, "/admin/").await.status,
        StatusCode::SEE_OTHER,
        "sent to the login page"
    );
}

#[tokio::test]
async fn the_admin_hands_a_code_to_the_app_for_accounts_that_do_not_use_it() {
    let (router, db, root) = setup(true).await;
    let customer = id_of(&db, "customer").await;
    let started = root
        .post(
            &router,
            &format!("/admin/auth/users/{customer}/impersonate"),
            "reason=",
        )
        .await;
    assert_eq!(started.status, StatusCode::SEE_OTHER, "{}", started.body);
    let location = started.location().to_owned();
    let code = location
        .strip_prefix(&format!("{HANDOFF}#impersonation_code="))
        .unwrap_or_else(|| panic!("{location}"))
        .to_owned();

    let trade = |code: String| {
        let router = router.clone();
        async move {
            let request = Request::post("/api/auth/impersonate/code")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "code": code }).to_string()))
                .unwrap();
            send(&router, request).await
        }
    };
    let traded = trade(code.clone()).await;
    assert_eq!(traded.status, StatusCode::OK, "{}", traded.body);
    let as_customer = traded.json()["access_token"].as_str().unwrap().to_owned();
    let me = api(&router, "GET", "/api/auth/me", &as_customer, None).await;
    assert_eq!(me.json()["impersonated_by"], "root");
    assert_eq!(
        trade(code).await.status,
        StatusCode::UNAUTHORIZED,
        "once only"
    );
    assert_eq!(
        trade("made-up".into()).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn it_is_off_unless_turned_on() {
    let (router, db, root) = setup(false).await;
    let root_token = token(&router, "root").await;
    let reply = start(&router, &root_token, json!({"username": "customer"})).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    let customer = id_of(&db, "customer").await;
    let page = root
        .get(&router, &format!("/admin/auth/users/{customer}"))
        .await;
    assert!(!page.body.contains("Sign in as"), "no button");
    assert!(
        !page.body.contains("auth_user:impersonate_user"),
        "no permission"
    );
    let posted = root
        .post(
            &router,
            &format!("/admin/auth/users/{customer}/impersonate"),
            "",
        )
        .await;
    assert!(posted.status.is_client_error(), "{}", posted.status);
}

#[tokio::test]
async fn the_api_documentation_describes_it_when_it_is_on() {
    let db = common::database().await;
    let paths = [
        ("/api/auth/impersonate", "post"),
        ("/api/auth/impersonate/end", "post"),
        ("/api/auth/impersonate/code", "post"),
        ("/api/auth/impersonations", "get"),
    ];
    let on = new_app(&db, true).openapi().unwrap();
    for (path, method) in paths {
        let operation = &on["paths"][path][method];
        assert!(operation.is_object(), "{path} is not described");
        assert_eq!(operation["tags"][0], "Authentication", "{path}");
    }
    // Trading a code needs no login; the others do.
    assert_eq!(
        on["paths"]["/api/auth/impersonate/code"]["post"]["security"],
        json!([])
    );
    assert!(on["paths"]["/api/auth/impersonate"]["post"]["security"].is_null());
    assert_eq!(
        on["paths"]["/api/auth/impersonate"]["post"]["responses"]["201"]["content"]["application/json"]
            ["schema"]["$ref"],
        "#/components/schemas/ImpersonationToken"
    );
    let me = &on["paths"]["/api/auth/me"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"]["$ref"];
    assert_eq!(me, "#/components/schemas/Me");
    let account = &on["components"]["schemas"]["Me"]["properties"];
    assert!(account["impersonated_by"].is_object(), "{account}");
    assert!(account["email"].is_object(), "{account}");

    let off = new_app(&db, false).openapi().unwrap();
    for (path, _) in paths {
        assert!(off["paths"][path].is_null(), "{path} is described");
    }
    assert!(off["components"]["schemas"]["Me"]["properties"]["impersonated_by"].is_null());
    assert!(off["components"]["schemas"]["Impersonation"].is_null());
}
