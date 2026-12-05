//! Inlines: an author's books edited in a table on the author's page.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{App, AuthConfig, Inline, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, QueryOrder, Set};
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
        pub age: Option<i32>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(has_many = "super::book::Entity")]
        Book,
    }

    impl Related<super::book::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Book.def()
        }
    }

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
        pub year: Option<i32>,
        pub in_print: bool,
        pub author_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::author::Entity",
            from = "Column::AuthorId",
            to = "super::author::Column::Id"
        )]
        Author,
    }

    impl Related<super::author::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Author.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

fn new_app(db: &DatabaseConnection, books: ModelOptions) -> App {
    App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<author::Entity>(
            ModelOptions::new()
                .label("Authors")
                .inline(Inline::new("book").fields(["title", "year", "in_print"])),
        )
        .model::<book::Entity>(books.label("Books"))
}

/// Authors Ada (1) and Bob (2); Ada wrote "First" (1) and "Second" (2), Bob "Other" (3).
async fn setup(books: ModelOptions) -> (Router, DatabaseConnection, Browser) {
    let db = common::database().await;
    let app = new_app(&db, books);
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    for name in ["Ada", "Bob"] {
        author::ActiveModel {
            name: Set(name.into()),
            age: Set(None),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    for (title, author_id) in [("First", 1), ("Second", 1), ("Other", 2)] {
        book::ActiveModel {
            title: Set(title.into()),
            year: Set(Some(2000)),
            in_print: Set(true),
            author_id: Set(author_id),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    let router = app.router().unwrap();
    let root = Browser::login(&router, "root").await;
    (router, db, root)
}

async fn books(db: &DatabaseConnection) -> Vec<(i32, String, Option<i32>, bool, i32)> {
    book::Entity::find()
        .order_by_asc(book::Column::Id)
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|b| (b.id, b.title, b.year, b.in_print, b.author_id))
        .collect()
}

struct Reply {
    status: StatusCode,
    location: String,
    body: String,
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        location,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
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
        let request = Request::get(path)
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
            .unwrap();
        send(router, request).await
    }

    /// Posts `fields` (`name=value` pairs; names are encoded here) with the page's token.
    async fn post(&self, router: &Router, path: &str, fields: &[(&str, &str)]) -> Reply {
        let mut body = url::form_urlencoded::Serializer::new(String::new());
        body.append_pair("_csrf", &self.csrf);
        for (name, value) in fields {
            body.append_pair(name, value);
        }
        let request = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.finish()))
            .unwrap();
        send(router, request).await
    }
}

/// The inputs of an existing book row `n` of the first inline, as the page sends them.
fn row(n: usize, id: &str, title: &str, year: &str, in_print: bool) -> Vec<(String, String)> {
    let p = format!("inline.0.{n}.");
    let mut fields = vec![
        (format!("{p}#id"), id.to_owned()),
        (format!("{p}#edit"), "1".to_owned()),
        (format!("{p}title"), title.to_owned()),
        (format!("{p}year"), year.to_owned()),
    ];
    if in_print {
        fields.push((format!("{p}in_print"), "true".to_owned()));
    }
    fields
}

fn new_row(n: usize, title: &str, year: &str) -> Vec<(String, String)> {
    let p = format!("inline.0.{n}.");
    vec![
        (format!("{p}#edit"), "1".to_owned()),
        (format!("{p}title"), title.to_owned()),
        (format!("{p}year"), year.to_owned()),
    ]
}

fn pairs(fields: &[(String, String)]) -> Vec<(&str, &str)> {
    fields
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect()
}

#[tokio::test]
async fn an_authors_books_are_changed_added_and_deleted_on_the_authors_page() {
    let (router, db, root) = setup(ModelOptions::new()).await;
    let page = root.get(&router, "/admin/author/1").await;
    assert_eq!(page.status, StatusCode::OK);
    // A table of Ada's books, with an empty row to add one; not Bob's book.
    assert!(
        page.body
            .contains("name=\"inline.0.0.title\" value=\"First\"")
    );
    assert!(
        page.body
            .contains("name=\"inline.0.1.title\" value=\"Second\"")
    );
    assert!(page.body.contains("name=\"inline.0.2.title\" value=\"\""));
    assert!(!page.body.contains("Other"));
    // Not also listed below the form.
    assert!(!page.body.contains("class=\"panel related\""));

    let mut fields = vec![
        ("name".to_owned(), "Ada L.".to_owned()),
        ("age".to_owned(), "36".to_owned()),
    ];
    fields.extend(row(0, "1", "First, revised", "2001", false));
    fields.extend(row(1, "2", "Second", "2000", true));
    fields.push(("inline.0.1.#delete".into(), "true".into()));
    fields.extend(new_row(2, "Third", ""));
    let saved = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(saved.location, "/admin/author?notice=saved");

    let author = author::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(author.name, "Ada L.");
    assert_eq!(
        books(&db).await,
        [
            (1, "First, revised".into(), Some(2001), false, 1),
            (3, "Other".into(), Some(2000), true, 2),
            (4, "Third".into(), None, false, 1),
        ]
    );

    // Saving the page as it is changes nothing, and adds no empty row.
    let page = root.get(&router, "/admin/author/1").await;
    let mut fields = vec![("name".to_owned(), "Ada L.".to_owned())];
    fields.extend(row(0, "1", "First, revised", "2001", false));
    fields.extend(row(1, "4", "Third", "", false));
    fields.extend(new_row(2, "", ""));
    assert!(page.body.contains("value=\"Third\""));
    let saved = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(books(&db).await.len(), 3);
}

#[tokio::test]
async fn a_new_author_is_saved_with_the_books_typed_under_it() {
    let (router, db, root) = setup(ModelOptions::new()).await;
    let page = root.get(&router, "/admin/author/new").await;
    assert!(page.body.contains("name=\"inline.0.0.title\""));
    let mut fields = vec![("name".to_owned(), "Cy".to_owned())];
    fields.extend(new_row(0, "Debut", "2026"));
    let saved = root
        .post(&router, "/admin/author/new", &pairs(&fields))
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(saved.location, "/admin/author?notice=created");
    assert_eq!(
        books(&db).await.last().unwrap(),
        &(4, "Debut".into(), Some(2026), false, 3)
    );
}

#[tokio::test]
async fn a_row_the_book_model_refuses_is_shown_again_and_the_rest_is_saved() {
    let (router, db, root) = setup(ModelOptions::new()).await;
    let mut fields = vec![("name".to_owned(), "Ada".to_owned())];
    fields.extend(row(0, "1", "First", "not a year", true));
    fields.extend(row(1, "2", "Second, revised", "2000", true));
    fields.extend(new_row(2, "Third", "soon"));
    let reply = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains("Saved, except for 2 rows"),
        "{}",
        reply.body
    );
    // Shown as typed, to fix.
    assert!(reply.body.contains("value=\"not a year\""));
    assert!(reply.body.contains("value=\"soon\""));
    assert_eq!(reply.body.matches("class=\"row-message\"").count(), 2);
    assert_eq!(
        books(&db).await,
        [
            (1, "First".into(), Some(2000), true, 1),
            (2, "Second, revised".into(), Some(2000), true, 1),
            (3, "Other".into(), Some(2000), true, 2),
        ]
    );
}

#[tokio::test]
async fn an_author_refused_keeps_the_rows_as_typed_and_saves_none() {
    let (router, db, root) = setup(ModelOptions::new()).await;
    let mut fields = vec![
        ("name".to_owned(), "Ada".to_owned()),
        ("age".to_owned(), "old".to_owned()),
    ];
    fields.extend(row(0, "1", "First, revised", "2001", true));
    fields.extend(new_row(2, "Third", "2002"));
    let reply = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("value=\"First, revised\""));
    assert!(reply.body.contains("value=\"Third\""));
    assert_eq!(books(&db).await.len(), 3);
    assert_eq!(books(&db).await[0].1, "First");
}

#[tokio::test]
async fn rows_of_another_author_cannot_be_reached_through_the_form() {
    let (router, db, root) = setup(ModelOptions::new()).await;
    // Book 3 is Bob's.
    for forged in [
        row(0, "3", "Taken", "1999", true),
        vec![
            ("inline.0.0.#id".to_owned(), "3".to_owned()),
            ("inline.0.0.#delete".to_owned(), "true".to_owned()),
        ],
    ] {
        let mut fields = vec![("name".to_owned(), "Ada, changed".to_owned())];
        fields.extend(forged);
        let reply = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    }
    // Checked before anything was saved.
    let author = author::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(author.name, "Ada");
    assert_eq!(
        books(&db).await[2],
        (3, "Other".into(), Some(2000), true, 2)
    );
}

#[tokio::test]
async fn the_book_models_permissions_and_locks_apply() {
    let (router, db, root) = setup(
        ModelOptions::new()
            .locked_when(|row| row.get("title").and_then(|t| t.as_str()) == Some("First")),
    )
    .await;
    // A locked row is shown, but not as inputs.
    let page = root.get(&router, "/admin/author/1").await;
    assert!(!page.body.contains("name=\"inline.0.0.title\""));
    assert!(
        page.body
            .contains("name=\"inline.0.1.title\" value=\"Second\"")
    );
    let locked = row(0, "1", "First, changed", "2000", true);
    let mut fields = vec![("name".to_owned(), "Ada".to_owned())];
    fields.extend(locked);
    let reply = root.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // An editor of authors who may only view books.
    let user = root
        .post(
            &router,
            "/admin/auth/users/new",
            &[
                ("username", "sam"),
                ("password", PASSWORD),
                ("is_active", "true"),
                ("is_staff", "true"),
                ("perm", "author:view"),
                ("perm", "author:change"),
                ("perm", "book:view"),
            ],
        )
        .await;
    assert_eq!(user.status, StatusCode::SEE_OTHER, "{}", user.body);
    let sam = Browser::login(&router, "sam").await;
    let page = sam.get(&router, "/admin/author/1").await;
    assert!(page.body.contains("Second"));
    assert!(!page.body.contains("name=\"inline.0."), "no inputs");
    let mut fields = vec![("name".to_owned(), "Ada".to_owned())];
    fields.extend(row(1, "2", "Second, changed", "2000", true));
    let reply = sam.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let mut fields = vec![("name".to_owned(), "Ada".to_owned())];
    fields.extend(new_row(2, "Mine", "2026"));
    let reply = sam.post(&router, "/admin/author/1", &pairs(&fields)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // The author alone still saves.
    let reply = sam
        .post(&router, "/admin/author/1", &[("name", "Ada K.")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(books(&db).await.len(), 3);
}

#[test]
fn inlines_are_checked_when_the_app_starts() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let db = runtime.block_on(common::database());
    let app = |inline: Inline| {
        App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
            .model::<author::Entity>(ModelOptions::new().inline(inline))
            .model::<book::Entity>(ModelOptions::new())
    };
    let refused = |inline: Inline| app(inline).router().unwrap_err().to_string();
    assert!(refused(Inline::new("nope")).contains("no model"));
    assert!(refused(Inline::new("book").via("year")).contains("not a column pointing"));
    assert!(refused(Inline::new("book").fields(["author_id"])).contains("cannot be edited here"));
    assert!(refused(Inline::new("book").fields(["missing"])).contains("no column"));
    assert!(app(Inline::new("book").via("author_id")).router().is_ok());
}

#[tokio::test]
async fn a_record_page_is_named_after_the_record_not_the_plural_label() {
    let (router, db, root) = setup(ModelOptions::new().singular("Volume")).await;
    let ada = root.get(&router, "/admin/author/1").await;
    assert_eq!(ada.status, StatusCode::OK);
    assert!(
        ada.body
            .contains("<h1>Ada <span class=\"num\">#1</span></h1>"),
        "{}",
        ada.body
    );
    assert!(ada.body.contains("<title>Ada · Authors ·"));
    assert!(ada.body.contains("<span class=\"here\">Ada</span>"));
    assert!(ada.body.contains("Author “Ada” will be removed"));
    assert!(!ada.body.contains("Authors #1") && !ada.body.contains("Authors <span"));

    // Without a name, one record takes the name made from the table, or `singular`.
    let mut bob: author::ActiveModel = author::Entity::find_by_id(2)
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .into();
    bob.name = Set(String::new());
    bob.update(&db).await.unwrap();
    let bob = root.get(&router, "/admin/author/2").await;
    assert!(
        bob.body
            .contains("<h1>Author <span class=\"num\">#2</span></h1>"),
        "{}",
        bob.body
    );
    assert!(bob.body.contains("Author #2 will be removed"));
    let mut other: book::ActiveModel = book::Entity::find_by_id(3)
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .into();
    other.title = Set(String::new());
    other.update(&db).await.unwrap();
    let other = root.get(&router, "/admin/book/3").await;
    assert!(
        other
            .body
            .contains("<h1>Volume <span class=\"num\">#3</span></h1>"),
        "{}",
        other.body
    );
    // The list keeps the plural.
    assert!(
        root.get(&router, "/admin/book")
            .await
            .body
            .contains("<h1>Books</h1>")
    );
}
