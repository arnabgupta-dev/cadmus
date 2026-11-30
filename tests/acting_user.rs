//! `acting_user`: save hooks and actions know who made the change, through the admin, the
//! REST API and `act_as`.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, ModelOptions, acting_user, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "note")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub text: String,
        pub saved_by: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    #[async_trait::async_trait]
    impl ActiveModelBehavior for ActiveModel {
        async fn before_save<C: ConnectionTrait>(
            mut self,
            _db: &C,
            _insert: bool,
        ) -> Result<Self, DbErr> {
            let by =
                cadmus::acting_user().map(|actor| format!("{}/{:?}", actor.username, actor.via));
            self.saved_by = sea_orm::ActiveValue::Set(by);
            Ok(self)
        }
    }
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

type Seen = Arc<Mutex<Vec<Option<String>>>>;

async fn site() -> (Router, DatabaseConnection, Seen) {
    let db = common::database().await;
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    let options = ModelOptions::new()
        .label("Notes")
        .readonly_fields(["saved_by"])
        .action("touch", "Touch", move |_ids| {
            let record = Arc::clone(&record);
            async move {
                record
                    .lock()
                    .unwrap()
                    .push(acting_user().map(|actor| actor.username));
                Ok(())
            }
        });
    let own = db.clone();
    let routes = Router::new().route(
        "/v1/notes",
        axum::routing::post(move |user: cadmus::CurrentUser| {
            let db = own.clone();
            async move {
                cadmus::act_as(&user, async {
                    note::ActiveModel {
                        text: Set("mine".into()),
                        ..Default::default()
                    }
                    .insert(&db)
                    .await
                })
                .await
                .map_err(cadmus::ApiError::from)?;
                Ok::<_, cadmus::ApiError>(StatusCode::CREATED)
            }
        }),
    );
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<note::Entity>(options)
        .routes(routes);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    (app.router().unwrap(), db, seen)
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, Option<String>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned(), cookie)
}

async fn saved_by(db: &DatabaseConnection, id: i32) -> Option<String> {
    note::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .saved_by
}

fn form(path: &str, cookie: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn hooks_see_who_saves_through_the_api() {
    let (app, db, _) = site().await;
    let (_, body, _) = send(
        &app,
        Request::post("/api/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"username": "root", "password": PASSWORD}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    let token: Value = serde_json::from_str(&body).unwrap();
    let token = token["access_token"].as_str().unwrap().to_owned();
    let (status, body, _) = send(
        &app,
        Request::post("/api/note")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"text": "hello"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(saved_by(&db, 1).await.as_deref(), Some("root/Api"));

    // An API key is told apart from a login.
    let key = cadmus::new_api_key(&db, "root", "script", None, false)
        .await
        .unwrap();
    let (status, body, _) = send(
        &app,
        Request::patch("/api/note/1")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"text": "again"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(saved_by(&db, 1).await.as_deref(), Some("root/ApiKey"));

    // Your own route, through `act_as`.
    let (status, body, _) = send(
        &app,
        Request::post("/v1/notes")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(saved_by(&db, 2).await.as_deref(), Some("root/App"));
}

#[tokio::test]
async fn hooks_and_actions_see_who_works_in_the_admin() {
    let (app, db, seen) = site().await;
    let (status, _, cookie) = send(
        &app,
        Request::post("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username=root&password={}",
                PASSWORD.replace(' ', "+")
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = cookie.unwrap();
    let (_, html, _) = send(
        &app,
        Request::get("/admin/note/new")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("a CSRF token") + marker.len();
    let csrf = html[start..].split('"').next().unwrap().to_owned();

    let (status, body, _) = send(
        &app,
        form("/admin/note/new", &cookie, format!("_csrf={csrf}&text=hi")),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(saved_by(&db, 1).await.as_deref(), Some("root/Admin"));

    let (status, body, _) = send(
        &app,
        form(
            "/admin/note/bulk",
            &cookie,
            format!("_csrf={csrf}&action=touch&back=&ids=1"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(*seen.lock().unwrap(), vec![Some("root".to_owned())]);
}

#[tokio::test]
async fn outside_a_request_there_is_no_acting_user_unless_one_is_set() {
    let (_, db, _) = site().await;
    // A migration, command or background task.
    assert!(acting_user().is_none());
    note::ActiveModel {
        text: Set("from a task".into()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    assert_eq!(saved_by(&db, 1).await, None);
}
