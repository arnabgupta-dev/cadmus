//! Copying records between databases: `dump` writes them as JSON, `load` writes them back,
//! all or nothing, in an order foreign keys accept.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{AdminError, App, AuthConfig, Loaded, ModelOptions};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Set};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod plan {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "plan")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        #[sea_orm(column_type = "Decimal(Some((10, 2)))")]
        pub price: Decimal,
        pub features: Json,
        pub active: bool,
        pub starts: DateTime,
        /// The plan this one replaces: the same model.
        pub replaces_id: Option<i32>,
        /// Encrypted.
        pub secret: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(belongs_to = "Entity", from = "Column::ReplacesId", to = "Column::Id")]
        Replaces,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod price {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "price")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub plan_id: i32,
        pub amount: i32,
        pub label: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::plan::Entity",
            from = "Column::PlanId",
            to = "super::plan::Column::Id"
        )]
        Plan,
    }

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

mod plan_tag {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "plan_tag")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub plan_id: i32,
        pub tag_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::plan::Entity",
            from = "Column::PlanId",
            to = "super::plan::Column::Id",
            on_delete = "Cascade"
        )]
        Plan,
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
const KEY: &str = "an encryption key, at least 32 bytes long";

/// Prices are added before the plans they point to, so the order of a dump comes from the
/// foreign keys, not from the app.
fn new_app(db: &DatabaseConnection) -> App {
    App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .encryption_keys([KEY])
        .unwrap()
        .model::<price::Entity>(ModelOptions::new())
        .model::<plan::Entity>(
            ModelOptions::new()
                .encrypted_fields(["secret"])
                .many_to_many::<plan_tag::Entity>(
                    "tags",
                    plan_tag::Column::PlanId,
                    plan_tag::Column::TagId,
                ),
        )
        .model::<tag::Entity>(ModelOptions::new())
}

async fn empty_site() -> (App, DatabaseConnection) {
    let db = common::database().await;
    let app = new_app(&db);
    app.migrate().await.unwrap();
    (app, db)
}

/// Two plans (the second replacing the first, with a secret and a tag), two prices.
async fn site_with_records() -> (App, DatabaseConnection) {
    let (app, db) = empty_site().await;
    let document = json!({
        "cadmus_dump": 1,
        "models": [
            { "model": "tag", "rows": [ { "id": 1, "name": "popular" }, { "id": 2, "name": "old" } ] },
            { "model": "plan", "rows": [
                // The plan replacing another comes first.
                { "id": 2, "name": "Pro", "price": "19.90", "features": { "seats": 5, "sso": true },
                  "active": true, "starts": "2026-01-01T00:00:00", "replaces_id": 1,
                  "secret": null, "tags": [1] },
                { "id": 1, "name": "Basic", "price": "9.95", "features": ["one", "two"],
                  "active": false, "starts": "2025-06-30T12:30:00", "replaces_id": null,
                  "secret": null, "tags": [2, 1] },
            ] },
            { "model": "price", "rows": [
                { "id": 1, "plan_id": 1, "amount": 995, "label": null },
                { "id": 7, "plan_id": 2, "amount": 1990, "label": "launch" },
            ] },
        ]
    });
    let report = app.load_data(&document, false).await.unwrap();
    // In the order foreign keys need, not the file's.
    assert_eq!(
        report,
        vec![
            (
                "plan".to_owned(),
                Loaded {
                    added: 2,
                    replaced: 0
                }
            ),
            (
                "price".to_owned(),
                Loaded {
                    added: 2,
                    replaced: 0
                }
            ),
            (
                "tag".to_owned(),
                Loaded {
                    added: 2,
                    replaced: 0
                }
            ),
        ]
    );
    (app, db)
}

fn model<'a>(dump: &'a Value, name: &str) -> &'a Vec<Value> {
    dump["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == name)
        .unwrap_or_else(|| panic!("no {name} in {dump}"))["rows"]
        .as_array()
        .unwrap()
}

fn order(dump: &Value) -> Vec<String> {
    dump["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_dump_loads_into_an_empty_database_as_it_was() {
    let (source, _) = site_with_records().await;
    let dump = source.dump_data(&[]).await.unwrap();

    // Plans before the prices pointing to them; tags before the plans that link to them.
    let names = order(&dump);
    let at = |name: &str| names.iter().position(|n| n == name).unwrap();
    assert!(at("plan") < at("price"), "{names:?}");

    let pro = &model(&dump, "plan")[1];
    assert_eq!(pro["name"], "Pro");
    // Exact text (SQLite keeps decimals as floating point, so without the trailing zero).
    let price: f64 = pro["price"].as_str().unwrap().parse().unwrap();
    assert!((price - 19.9).abs() < 1e-9, "{}", pro["price"]);
    assert_eq!(pro["features"], json!({ "seats": 5, "sso": true }));
    assert_eq!(pro["active"], true);
    assert_eq!(pro["replaces_id"], 1);
    assert_eq!(pro["tags"], json!([1]));
    assert_eq!(model(&dump, "plan")[0]["features"], json!(["one", "two"]));

    let (target, target_db) = empty_site().await;
    let report = target.load_data(&dump, false).await.unwrap();
    for (_, loaded) in &report {
        assert_eq!(loaded.replaced, 0);
    }
    assert_eq!(target.dump_data(&[]).await.unwrap(), dump);

    // A new row gets a key after the loaded ones (PostgreSQL's sequence was moved on).
    let added = price::ActiveModel {
        plan_id: Set(1),
        amount: Set(5),
        label: Set(None),
        ..Default::default()
    }
    .insert(&target_db)
    .await
    .unwrap();
    assert_eq!(added.id, 8);
}

#[tokio::test]
async fn loading_again_replaces_rows_with_the_same_key_and_adds_the_rest() {
    let (app, db) = site_with_records().await;
    let document = json!({
        "cadmus_dump": 1,
        "models": [ { "model": "price", "rows": [
            { "id": 7, "plan_id": 1, "amount": 2500, "label": "changed" },
            { "id": 9, "plan_id": 2, "amount": 100 },
        ] } ]
    });
    let report = app.load_data(&document, false).await.unwrap();
    assert_eq!(
        report,
        vec![(
            "price".to_owned(),
            Loaded {
                added: 1,
                replaced: 1
            }
        )]
    );
    let changed = price::Entity::find_by_id(7)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((changed.plan_id, changed.amount), (1, 2500));
    assert_eq!(changed.label.as_deref(), Some("changed"));
    // A column the row leaves out takes its default (here, none).
    let added = price::Entity::find_by_id(9)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(added.label, None);
    // Rows the file does not mention stay.
    assert_eq!(price::Entity::find().count(&db).await.unwrap(), 3);
}

#[tokio::test]
async fn a_refused_row_leaves_everything_as_it_was() {
    let (app, db) = site_with_records().await;
    let before = app.dump_data(&[]).await.unwrap();
    // The tag is fine; the price points to a plan that does not exist.
    let document = json!({
        "cadmus_dump": 1,
        "models": [
            { "model": "tag", "rows": [ { "id": 3, "name": "new" } ] },
            { "model": "price", "rows": [ { "id": 20, "plan_id": 99, "amount": 1 } ] },
        ]
    });
    assert!(app.load_data(&document, false).await.is_err());
    assert_eq!(app.dump_data(&[]).await.unwrap(), before);
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 2);
}

#[tokio::test]
async fn a_check_writes_nothing() {
    let (app, db) = site_with_records().await;
    let document = json!({
        "cadmus_dump": 1,
        "models": [ { "model": "tag", "rows": [ { "id": 3, "name": "new" } ] } ]
    });
    let report = app.load_data(&document, true).await.unwrap();
    assert_eq!(
        report,
        vec![(
            "tag".to_owned(),
            Loaded {
                added: 1,
                replaced: 0
            }
        )]
    );
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 2);
}

#[tokio::test]
async fn files_that_do_not_fit_the_models_are_refused_before_anything_is_written() {
    let (app, db) = site_with_records().await;
    let renamed = json!({
        "cadmus_dump": 1,
        "models": [
            { "model": "tag", "rows": [ { "id": 3, "name": "new" } ] },
            { "model": "price", "rows": [ { "id": 1, "plan_id": 1, "cents": 1 } ] },
        ]
    });
    let error = app.load_data(&renamed, false).await.unwrap_err();
    assert!(error.to_string().contains("no field `cents`"), "{error}");

    let unknown = json!({ "cadmus_dump": 1, "models": [ { "model": "invoice", "rows": [] } ] });
    let error = app.load_data(&unknown, false).await.unwrap_err();
    assert!(matches!(error, AdminError::Config(_)), "{error}");
    assert!(error.to_string().contains("no model `invoice`"), "{error}");

    let error = app
        .load_data(&json!({ "rows": [] }), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not a dump"), "{error}");
    let error = app
        .load_data(&json!({ "cadmus_dump": 2, "models": [] }), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("format 2"), "{error}");

    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 2);
}

#[tokio::test]
async fn a_dump_can_hold_only_some_models() {
    let (app, _) = site_with_records().await;
    let dump = app
        .dump_data(&["tag".to_owned(), "plan".to_owned()])
        .await
        .unwrap();
    assert_eq!(order(&dump), ["plan", "tag"]);
    let error = app.dump_data(&["invoice".to_owned()]).await.unwrap_err();
    assert!(error.to_string().contains("no model `invoice`"), "{error}");
}

#[tokio::test]
async fn encrypted_values_are_copied_sealed_and_open_with_the_same_key() {
    let (source, _) = site_with_records().await;
    let cipher = source.field_cipher().unwrap();
    let sealed = cipher.encrypt(plan::Column::Secret, 1, "hunter2");
    let document = json!({
        "cadmus_dump": 1,
        "models": [ { "model": "plan", "rows": [ { "id": 1, "secret": sealed } ] } ]
    });
    source.load_data(&document, false).await.unwrap();
    // With the tags the plans link to: a link to a row that is not there is refused.
    let dump = source
        .dump_data(&["plan".to_owned(), "tag".to_owned()])
        .await
        .unwrap();
    let stored = model(&dump, "plan")[0]["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(stored.starts_with("enc:"), "{stored}");
    assert_ne!(stored, "hunter2");

    let (target, _) = empty_site().await;
    target.load_data(&dump, false).await.unwrap();
    let copied = target.dump_data(&["plan".to_owned()]).await.unwrap();
    let stored_there = model(&copied, "plan")[0]["secret"].as_str().unwrap();
    assert_eq!(
        target
            .field_cipher()
            .unwrap()
            .decrypt(plan::Column::Secret, 1, stored_there)
            .unwrap(),
        "hunter2"
    );
}

#[tokio::test]
async fn the_commands_write_and_read_a_file() {
    let (source, _) = site_with_records().await;
    let dir = std::env::temp_dir().join(format!("cadmus-dump-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{}.json", rand_name()));
    let path = file.to_str().unwrap().to_owned();
    source
        .run_from(["app", "dump", "tag", "price", "plan", "--output", &path])
        .await
        .unwrap();
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(model(&written, "price").len(), 2);

    let (target, target_db) = empty_site().await;
    target
        .run_from(["app", "load", &path, "--check"])
        .await
        .unwrap();
    assert_eq!(price::Entity::find().count(&target_db).await.unwrap(), 0);
    let (target, target_db) = (new_app(&target_db), target_db);
    target.run_from(["app", "load", &path]).await.unwrap();
    assert_eq!(price::Entity::find().count(&target_db).await.unwrap(), 2);
    std::fs::remove_file(&file).unwrap();
}

fn rand_name() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        .to_string()
}

// ---- the admin's Data page ---------------------------------------------------------------

const PASSWORD: &str = "correct horse battery staple";
const MENU_ENTRY: &str = "<span class=\"label\">Data</span>";

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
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
        let reply = send(app, request).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let cookie = reply.headers[header::SET_COOKIE]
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
        send(app, request).await
    }

    /// Posts the load form with `file` and the button `mode`.
    async fn upload(&self, app: &Router, file: &str, mode: &str, csrf: &str) -> Reply {
        let boundary = "XyZboundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{csrf}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"mode\"\r\n\r\n{mode}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dump.json\"\r\n\
             Content-Type: application/json\r\n\r\n{file}\r\n--{boundary}--\r\n"
        );
        let request = Request::post("/admin/system/data/load")
            .header(header::COOKIE, &self.cookie)
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        send(app, request).await
    }
}

async fn admin_site() -> (Router, DatabaseConnection) {
    let (app, db) = site_with_records().await;
    cadmus::create_superuser(&db, "root", PASSWORD)
        .await
        .unwrap();
    common::create_staff(&db, "staff", PASSWORD).await;
    (app.router().unwrap(), db)
}

#[tokio::test]
async fn superusers_download_the_models_they_tick() {
    let (app, _) = admin_site().await;
    let root = Browser::login(&app, "root").await;
    let page = root.get(&app, "/admin/system/data").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("value=\"price\""), "{}", page.body);
    let home = root.get(&app, "/admin/").await;
    assert!(home.body.contains(MENU_ENTRY), "the menu links to it");

    let file = root
        .get(&app, "/admin/system/data/dump?model=price&model=plan")
        .await;
    assert_eq!(file.status, StatusCode::OK, "{}", file.body);
    assert!(
        file.headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"dump-")
    );
    let dump: Value = serde_json::from_str(&file.body).unwrap();
    assert_eq!(order(&dump), ["plan", "price"]);
    assert!(
        dump["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["rows"].as_array().unwrap().is_empty()),
        "{dump}"
    );
    // What is downloaded loads back.
    let checked = root.upload(&app, &file.body, "check", &root.csrf).await;
    assert!(checked.body.contains("The file loads"), "{}", checked.body);

    let none = root.get(&app, "/admin/system/data/dump").await;
    assert_eq!(none.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_file_is_checked_then_loaded() {
    let (app, db) = admin_site().await;
    let root = Browser::login(&app, "root").await;
    let file = json!({
        "cadmus_dump": 1,
        "models": [ { "model": "tag", "rows": [ { "id": 2, "name": "renamed" }, { "id": 3, "name": "new" } ] } ]
    })
    .to_string();

    let checked = root.upload(&app, &file, "check", &root.csrf).await;
    assert_eq!(checked.status, StatusCode::OK, "{}", checked.body);
    assert!(checked.body.contains("The file loads"), "{}", checked.body);
    assert!(
        checked.body.contains("tag: 1 added, 1 replaced"),
        "{}",
        checked.body
    );
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 2);

    let loaded = root.upload(&app, &file, "load", &root.csrf).await;
    assert!(loaded.body.contains("Loaded."), "{}", loaded.body);
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 3);
    let renamed = tag::Entity::find_by_id(2).one(&db).await.unwrap().unwrap();
    assert_eq!(renamed.name, "renamed");

    // A file that does not fit is refused, with the reason, and changes nothing.
    let wrong = json!({ "cadmus_dump": 1, "models": [ { "model": "tag", "rows": [ { "id": 9, "colour": "red" } ] } ] });
    let refused = root
        .upload(&app, &wrong.to_string(), "load", &root.csrf)
        .await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused.body.contains("no field `colour`"),
        "{}",
        refused.body
    );
    assert!(
        refused.body.contains("Nothing was changed"),
        "{}",
        refused.body
    );
    let broken = root.upload(&app, "{ not json", "load", &root.csrf).await;
    assert!(broken.body.contains("not JSON"), "{}", broken.body);
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 3);
}

#[tokio::test]
async fn only_superusers_reach_the_page_and_loads_need_the_form_token() {
    let (app, db) = admin_site().await;
    let staff = Browser::login(&app, "staff").await;
    assert_eq!(
        staff.get(&app, "/admin/system/data").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        staff
            .get(&app, "/admin/system/data/dump?model=tag")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let home = staff.get(&app, "/admin/").await;
    assert!(!home.body.contains(MENU_ENTRY));
    let file = json!({ "cadmus_dump": 1, "models": [ { "model": "tag", "rows": [ { "id": 3, "name": "x" } ] } ] }).to_string();
    let refused = staff.upload(&app, &file, "load", &staff.csrf).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let root = Browser::login(&app, "root").await;
    let forged = root.upload(&app, &file, "load", "not-the-token").await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert_eq!(tag::Entity::find().count(&db).await.unwrap(), 2);
}

#[tokio::test]
async fn the_page_can_be_turned_off() {
    let (app, db) = site_with_records().await;
    cadmus::create_superuser(&db, "root", PASSWORD)
        .await
        .unwrap();
    let app = app.data_page(false).router().unwrap();
    let root = Browser::login(&app, "root").await;
    assert_eq!(
        root.get(&app, "/admin/system/data").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(!root.get(&app, "/admin/").await.body.contains(MENU_ENTRY));
}
