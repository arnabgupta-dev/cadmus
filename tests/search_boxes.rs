//! Search boxes: a field pointing to a model with more rows than a dropdown lists is offered
//! as a box that looks rows up as they are typed.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, Inline, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{DatabaseConnection, EntityTrait, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod author {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "author")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        pub owner: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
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

mod publisher {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "publisher")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod book {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "book")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub title: String,
        pub author_id: i32,
        pub publisher_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::author::Entity",
            from = "Column::AuthorId",
            to = "super::author::Column::Id"
        )]
        Author,
        #[sea_orm(
            belongs_to = "super::publisher::Entity",
            from = "Column::PublisherId",
            to = "super::publisher::Column::Id"
        )]
        Publisher,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod book_tag {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "book_tag")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub book_id: i32,
        pub tag_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::book::Entity",
            from = "Column::BookId",
            to = "super::book::Column::Id",
            on_delete = "Cascade"
        )]
        Book,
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
/// More than the 200 rows a dropdown lists.
const MANY: i32 = 205;

fn new_app(db: &DatabaseConnection) -> App {
    App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<author::Entity>(ModelOptions::new().label("Authors").owned_by("owner"))
        .model::<tag::Entity>(ModelOptions::new().label("Tags"))
        .model::<publisher::Entity>(
            ModelOptions::new()
                .label("Publishers")
                .inline(Inline::new("book").fields(["title", "author_id"])),
        )
        .model::<book::Entity>(
            ModelOptions::new()
                .label("Books")
                .list_filter(["author_id", "tags"])
                .many_to_many::<book_tag::Entity>(
                    "tags",
                    book_tag::Column::BookId,
                    book_tag::Column::TagId,
                ),
        )
}

/// Authors and tags `Author 001` (1) to `Author 205` (205), the first three of the authors
/// sam's; publisher 1; book 1, "Dune" by author 7, tagged 4 and 9.
async fn setup() -> (Router, DatabaseConnection, Browser) {
    let db = common::database().await;
    let app = new_app(&db);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    author::Entity::insert_many((1..=MANY).map(|n| author::ActiveModel {
        name: Set(format!("Author {n:03}")),
        owner: Set(if n <= 3 { "sam" } else { "root" }.into()),
        ..Default::default()
    }))
    .exec(&db)
    .await
    .unwrap();
    tag::Entity::insert_many((1..=MANY).map(|n| tag::ActiveModel {
        name: Set(format!("Tag {n:03}")),
        ..Default::default()
    }))
    .exec(&db)
    .await
    .unwrap();
    publisher::Entity::insert(publisher::ActiveModel {
        name: Set("Ace".into()),
        ..Default::default()
    })
    .exec(&db)
    .await
    .unwrap();
    book::Entity::insert(book::ActiveModel {
        title: Set("Dune".into()),
        author_id: Set(7),
        publisher_id: Set(1),
        ..Default::default()
    })
    .exec(&db)
    .await
    .unwrap();
    book_tag::Entity::insert_many([4, 9].map(|tag_id| book_tag::ActiveModel {
        book_id: Set(1),
        tag_id: Set(tag_id),
        ..Default::default()
    }))
    .exec(&db)
    .await
    .unwrap();
    let router = app.router().unwrap();
    let root = Browser::login(&router, "root").await;
    (router, db, root)
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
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
        self.send(router, Request::get(path), Body::empty()).await
    }

    async fn post(&self, router: &Router, path: &str, fields: &str) -> Reply {
        let body = format!("_csrf={}&{fields}", self.csrf);
        let request =
            Request::post(path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.send(router, request, Body::from(body)).await
    }

    async fn send(
        &self,
        router: &Router,
        request: axum::http::request::Builder,
        body: Body,
    ) -> Reply {
        let request = request
            .header(header::COOKIE, &self.cookie)
            .body(body)
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }
}

fn labels(reply: &Reply) -> Vec<String> {
    reply.json()["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["label"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_search_finds_rows_by_name_and_by_id() {
    let (router, _db, root) = setup().await;
    let reply = root
        .get(&router, "/admin/author/_choices?q=Author+01")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
    let names: Vec<String> = (10..20).map(|n| format!("Author {n:03}")).collect();
    assert_eq!(labels(&reply), names);
    assert_eq!(reply.json()["more"], json!(false));
    assert_eq!(
        reply.json()["results"][0],
        json!({ "value": "10", "label": "Author 010" })
    );

    // An id typed in full comes first, then the names containing it.
    let reply = root.get(&router, "/admin/author/_choices?q=7").await;
    let found = labels(&reply);
    assert_eq!(found[0], "Author 007");
    assert_eq!(found[1], "Author 017");
    assert_eq!(found.iter().filter(|l| *l == "Author 007").count(), 1);
    assert_eq!(found.len(), 20);
    assert_eq!(reply.json()["more"], json!(true));

    // Nothing typed: the first names, and a note that there are more.
    let reply = root.get(&router, "/admin/author/_choices").await;
    assert_eq!(labels(&reply)[0], "Author 001");
    assert_eq!(reply.json()["more"], json!(true));

    for q in ["nobody", "%25", "_"] {
        let reply = root
            .get(&router, &format!("/admin/author/_choices?q={q}"))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{q}");
        assert_eq!(labels(&reply), Vec::<String>::new(), "{q}");
    }
    let reply = root.get(&router, "/admin/nothing/_choices?q=a").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_search_shows_only_rows_the_account_may_see() {
    let (router, _db, root) = setup().await;
    let reply = root
        .post(
            &router,
            "/admin/auth/users/new",
            &format!(
                "username=sam&password={}&is_active=true&is_staff=true&perm=book:view",
                PASSWORD.replace(' ', "+")
            ),
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let sam = Browser::login(&router, "sam").await;
    let reply = sam.get(&router, "/admin/author/_choices?q=Author").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    let path = "/admin/auth/users/2";
    let reply = root
        .post(
            &router,
            path,
            "username=sam&is_active=true&is_staff=true&perm=book:view&perm=author:view",
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let sam = Browser::login(&router, "sam").await;
    // Only sam's own authors.
    let reply = sam.get(&router, "/admin/author/_choices?q=Author").await;
    assert_eq!(labels(&reply), ["Author 001", "Author 002", "Author 003"]);
    let reply = sam.get(&router, "/admin/author/_choices?q=7").await;
    assert_eq!(labels(&reply), Vec::<String>::new());
}

#[tokio::test]
async fn forms_offer_a_search_box_and_still_take_ids() {
    let (router, db, root) = setup().await;
    let page = root.get(&router, "/admin/book/1").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // The input keeps the id, for browsers without JavaScript.
    assert!(
        page.body.contains("name=\"author_id\" value=\"7\""),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains("data-choices=\"&#x2f;admin&#x2f;author&#x2f;_choices\" data-choice-labels=\"[[&quot;7&quot;,&quot;Author 007&quot;]]\"")
    );
    assert!(
        page.body
            .contains("data-choices-hint>Currently: Author 007.")
    );
    // Many-to-many: one search box adding tags one by one.
    assert!(page.body.contains("name=\"tags\" value=\"4, 9\""));
    assert!(page.body.contains(
        "data-choices=\"&#x2f;admin&#x2f;tag&#x2f;_choices\" data-choices-multiple data-choice-labels=\"[[&quot;4&quot;,&quot;Tag 004&quot;],[&quot;9&quot;,&quot;Tag 009&quot;]]\""
    ));
    let new = root.get(&router, "/admin/book/new").await;
    assert!(new.body.contains("data-choice-labels=\"[]\""));

    // What the box sends is the id, as before.
    let saved = root
        .post(
            &router,
            "/admin/book/1",
            "title=Dune&author_id=150&publisher_id=1&tags=9,%20200",
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let book = book::Entity::find_by_id(1).one(&db).await.unwrap().unwrap();
    assert_eq!(book.author_id, 150);
    let page = root.get(&router, "/admin/book/1").await;
    assert!(
        page.body.contains(
            "[[&quot;9&quot;,&quot;Tag 009&quot;],[&quot;200&quot;,&quot;Tag 200&quot;]]"
        )
    );
}

#[tokio::test]
async fn list_filters_and_inline_tables_offer_search_boxes_too() {
    let (router, _db, root) = setup().await;
    let list = root.get(&router, "/admin/book").await;
    assert!(
        list.body
            .contains("id=\"filter-author_id\" name=\"author_id\" value=\"\"")
    );
    assert!(
        list.body
            .contains("id=\"filter-tags\" name=\"tags\" value=\"\"")
    );
    let list = root.get(&router, "/admin/book?author_id=7").await;
    assert!(list.body.contains("Dune"));
    assert!(list.body.contains(
        "value=\"7\" type=\"text\" autocomplete=\"off\" placeholder=\"All\" class=\"on\""
    ));
    assert!(
        list.body
            .contains("data-choice-labels=\"[[&quot;7&quot;,&quot;Author 007&quot;]]\"")
    );
    let list = root.get(&router, "/admin/book?author_id=8").await;
    assert!(!list.body.contains("Dune"));

    // Each row of an inline table names the row its own cell points to.
    let page = root.get(&router, "/admin/publisher/1").await;
    assert!(
        page.body
            .contains("name=\"inline.0.0.author_id\" value=\"7\"")
    );
    assert!(
        page.body
            .contains("data-choice-labels=\"[[&quot;7&quot;,&quot;Author 007&quot;]]\"")
    );
    assert!(
        page.body
            .contains("name=\"inline.0.1.author_id\" value=\"\"")
    );
}

#[tokio::test]
async fn a_record_cannot_be_pointed_at_one_the_account_may_not_see() {
    let (router, db, root) = setup().await;
    let reply = root
        .post(
            &router,
            "/admin/auth/users/new",
            &format!(
                "username=sam&password={}&is_active=true&is_staff=true&perm=book:view&perm=book:add\
                 &perm=book:change&perm=author:view",
                PASSWORD.replace(' ', "+")
            ),
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let sam = Browser::login(&router, "sam").await;

    // Author 7 is root's, which sam cannot see; author 2 is sam's own.
    let refused = sam
        .post(
            &router,
            "/admin/book/new",
            "title=Emma&author_id=7&publisher_id=1",
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.body
    );
    assert_eq!(book::Entity::find().all(&db).await.unwrap().len(), 1);
    let added = sam
        .post(
            &router,
            "/admin/book/new",
            "title=Emma&author_id=2&publisher_id=1",
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);

    // A book already pointing to root's author keeps doing so when sam edits it, but sam
    // cannot point it at another of root's.
    let kept = sam
        .post(
            &router,
            "/admin/book/1",
            "title=Dune+II&author_id=7&publisher_id=1",
        )
        .await;
    assert_eq!(kept.status, StatusCode::SEE_OTHER, "{}", kept.body);
    let moved = sam
        .post(
            &router,
            "/admin/book/1",
            "title=Dune+II&author_id=8&publisher_id=1",
        )
        .await;
    assert_eq!(
        moved.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        moved.body
    );
    let book = book::Entity::find_by_id(1).one(&db).await.unwrap().unwrap();
    assert_eq!((book.title.as_str(), book.author_id), ("Dune II", 7));
}
