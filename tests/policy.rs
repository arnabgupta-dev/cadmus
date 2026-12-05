//! A permission policy of the project's own (`App::policy`): who may do what to which record,
//! on top of the permissions given to accounts.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{
    Action, AdminError, App, AuthConfig, CurrentUser, Filter, FilterOp, ModelOptions, Policy, Row,
    create_superuser,
};
use http_body_util::BodyExt;
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, QueryOrder};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod post {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "post")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub title: String,
        pub desk: String,
        pub published: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

/// Editors add and change only posts of the news desk and never delete a published one;
/// nobody but superusers sees the vault desk; interns may not add posts whatever they were
/// granted; readers see posts without being granted anything.
struct Desks;

#[async_trait::async_trait]
impl Policy for Desks {
    fn allows(&self, user: &CurrentUser, model: &str, action: Action, allowed: bool) -> bool {
        match (user.username(), model, action) {
            ("intern", "post", Action::Add) => false,
            ("reader", "post", Action::View) => true,
            _ => allowed,
        }
    }

    async fn allows_record(
        &self,
        user: &CurrentUser,
        model: &str,
        action: Action,
        record: &Row,
    ) -> Result<bool, AdminError> {
        if model != "post" || user.is_superuser() {
            return Ok(true);
        }
        let desk = record
            .get("desk")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let published = record
            .get("published")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(match action {
            Action::View => desk != "vault",
            Action::Add | Action::Change => desk == "news",
            Action::Delete => desk == "news" && !published,
        })
    }

    async fn scope(&self, user: &CurrentUser, model: &str) -> Result<Vec<Filter>, AdminError> {
        if model != "post" || user.is_superuser() {
            return Ok(Vec::new());
        }
        // Desks are named so that "vault" sorts last.
        Ok(vec![Filter {
            field: "desk".into(),
            op: FilterOp::Less,
            value: "vault".into(),
        }])
    }
}

async fn setup() -> (Router, DatabaseConnection) {
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<post::Entity>(ModelOptions::new())
        .policy(Desks);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    for name in ["editor", "intern", "reader"] {
        common::create_staff(&db, name, PASSWORD).await;
    }
    for (name, actions) in [
        ("editor", &["view", "add", "change", "delete"][..]),
        ("intern", &["view", "add", "change"][..]),
    ] {
        let account = cadmus::user::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .find(|u| u.username == name)
            .unwrap();
        for action in actions {
            db.execute_unprepared(&format!(
                "INSERT INTO auth_user_permission (user_id, model, action) VALUES ({}, 'post', '{action}')",
                account.id
            ))
            .await
            .unwrap();
        }
    }
    // In order, so that their ids are 1 to 4.
    for (title, desk, published) in [
        ("Rates rise", "news", true),
        ("Draft", "news", false),
        ("Cup final", "sport", false),
        ("Merger", "vault", false),
    ] {
        db.execute_unprepared(&format!(
            "INSERT INTO post (title, desk, published) VALUES ('{title}', '{desk}', {})",
            if published { "TRUE" } else { "FALSE" }
        ))
        .await
        .unwrap();
    }
    (app.router().unwrap(), db)
}

async fn api(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn token(app: &Router, username: &str) -> String {
    let body = json!({ "username": username, "password": PASSWORD });
    let request = Request::post("/api/auth/token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    reply["token"].as_str().unwrap().to_owned()
}

fn titles(reply: &Value) -> Vec<String> {
    let mut titles: Vec<String> = reply["results"]
        .as_array()
        .or_else(|| reply["items"].as_array())
        .or_else(|| reply["data"].as_array())
        .or_else(|| reply.as_array())
        .unwrap_or_else(|| panic!("a list: {reply}"))
        .iter()
        .map(|row| row["title"].as_str().unwrap().to_owned())
        .collect();
    titles.sort();
    titles
}

#[tokio::test]
async fn the_policy_decides_per_record_and_lists_follow_it() {
    let (app, _db) = setup().await;
    let editor = token(&app, "editor").await;

    // Lists and single records leave out the vault desk.
    let (status, list) = api(&app, &editor, "GET", "/api/post", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(titles(&list), ["Cup final", "Draft", "Rates rise"]);
    let (status, _) = api(&app, &editor, "GET", "/api/post/4", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Changes only on the news desk.
    let change = |title: &str| Some(json!({ "title": title }));
    let (status, _) = api(&app, &editor, "PATCH", "/api/post/2", change("Draft 2")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, reply) = api(&app, &editor, "PATCH", "/api/post/3", change("Final")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    // Never a published post deleted; an unpublished news post may be.
    let (status, _) = api(&app, &editor, "DELETE", "/api/post/1", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api(&app, &editor, "DELETE", "/api/post/2", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Superusers are handed `allowed = true` and this policy leaves them be.
    let root = token(&app, "root").await;
    let (_, list) = api(&app, &root, "GET", "/api/post", None).await;
    assert_eq!(titles(&list), ["Cup final", "Merger", "Rates rise"]);
}

#[tokio::test]
async fn the_policy_narrows_and_widens_what_accounts_were_granted() {
    let (app, _db) = setup().await;
    let intern = token(&app, "intern").await;
    let new = Some(json!({ "title": "Scoop", "desk": "news", "published": false }));
    let (status, _) = api(&app, &intern, "POST", "/api/post", new.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let editor = token(&app, "editor").await;
    let (status, _) = api(&app, &editor, "POST", "/api/post", new).await;
    assert_eq!(status, StatusCode::CREATED);

    // Granted nothing, but the policy lets the reader view posts, not change them.
    let reader = token(&app, "reader").await;
    let (status, list) = api(&app, &reader, "GET", "/api/post", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(titles(&list), ["Cup final", "Draft", "Rates rise", "Scoop"]);
    let (status, _) = api(
        &app,
        &reader,
        "PATCH",
        "/api/post/2",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

async fn page(app: &Router, cookie: &str, path: &str) -> (StatusCode, String) {
    let request = Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn admin_pages_show_only_what_the_policy_allows() {
    let (app, _db) = setup().await;
    let login = Request::post("/admin/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username=editor&password={}",
            PASSWORD.replace(' ', "+")
        )))
        .unwrap();
    let response = app.clone().oneshot(login).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let (status, list) = page(&app, &cookie, "/admin/post").await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.contains("Cup final") && !list.contains("Merger"));
    let (status, _) = page(&app, &cookie, "/admin/post/4").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A sport post can be seen, not saved or deleted; a draft of the news desk can be both.
    let (_, sport) = page(&app, &cookie, "/admin/post/3").await;
    assert!(
        !sport.contains("form=\"delete-form\"") && !sport.contains(">Save<"),
        "{sport}"
    );
    let (_, draft) = page(&app, &cookie, "/admin/post/2").await;
    assert!(draft.contains(">Save"), "{draft}");
}

#[tokio::test]
async fn records_cannot_be_added_or_moved_where_the_policy_says_no() {
    let (app, db) = setup().await;
    let editor = token(&app, "editor").await;

    // Not added on another desk.
    let sport = Some(json!({ "title": "Transfer", "desk": "sport", "published": false }));
    let (status, reply) = api(&app, &editor, "POST", "/api/post", sport).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");

    // A news post is not moved to another desk, by PATCH or PUT; other changes go through.
    let (status, reply) = api(
        &app,
        &editor,
        "PATCH",
        "/api/post/2",
        Some(json!({ "desk": "sport" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    let whole = json!({ "title": "Draft", "desk": "vault", "published": false });
    let (status, _) = api(&app, &editor, "PUT", "/api/post/2", Some(whole)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api(
        &app,
        &editor,
        "PATCH",
        "/api/post/2",
        Some(json!({ "published": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let desks: Vec<String> = post::Entity::find()
        .order_by_asc(post::Column::Id)
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.desk)
        .collect();
    assert_eq!(desks, ["news", "news", "sport", "vault"]);

    // Nor through the admin's form.
    let login = Request::post("/admin/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username=editor&password={}",
            PASSWORD.replace(' ', "+")
        )))
        .unwrap();
    let response = app.clone().oneshot(login).await.unwrap();
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let (_, html) = page(&app, &cookie, "/admin/post/2").await;
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("a CSRF token") + marker.len();
    let csrf = html[start..].split('"').next().unwrap().to_owned();
    let post_form = |path: &str, body: String| {
        Request::post(path)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let moved = post_form(
        "/admin/post/2",
        format!("_csrf={csrf}&title=Draft&desk=sport&published=true"),
    );
    let response = app.clone().oneshot(moved).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let added = post_form(
        "/admin/post/new",
        format!("_csrf={csrf}&title=Leak&desk=vault&published=false"),
    );
    let response = app.clone().oneshot(added).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(post::Entity::find().all(&db).await.unwrap().len(), 4);
}
