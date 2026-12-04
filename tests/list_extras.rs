//! List columns of the project's own, worked out from the rows, and filters of its own.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use cadmus::{App, AuthConfig, ListColumn, ListFilter, ModelOptions, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter,
    QuerySelect, Set,
};
use tower::ServiceExt;

mod common;

mod customer {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "customer")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub first_name: String,
        pub last_name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod order {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "shop_order")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub customer_id: i32,
        pub total: i32,
        pub paid: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

fn customer_options(db: &DatabaseConnection) -> ModelOptions {
    let db = db.clone();
    ModelOptions::new()
        .label("Customers")
        .list_display(["id", "full_name", "orders"])
        .list_column(
            ListColumn::new("full_name", "Name", |row| {
                format!(
                    "{} {}",
                    row["first_name"].as_str().unwrap_or_default(),
                    row["last_name"].as_str().unwrap_or_default()
                )
            })
            .sort_by("last_name"),
        )
        .list_column(ListColumn::batch("orders", "Orders", move |rows| {
            let db = db.clone();
            async move {
                // One query for the page.
                let ids: Vec<i64> = rows.iter().filter_map(|r| r["id"].as_i64()).collect();
                let counts: Vec<(i32, i64)> = order::Entity::find()
                    .select_only()
                    .column(order::Column::CustomerId)
                    .column_as(order::Column::Id.count(), "n")
                    .filter(order::Column::CustomerId.is_in(ids.clone()))
                    .group_by(order::Column::CustomerId)
                    .into_tuple()
                    .all(&db)
                    .await?;
                Ok(ids
                    .iter()
                    .map(|id| {
                        let n = counts
                            .iter()
                            .find(|(c, _)| i64::from(*c) == *id)
                            .map_or(0, |(_, n)| *n);
                        format!("{n} orders")
                    })
                    .collect())
            }
        }))
}

fn order_options() -> ModelOptions {
    ModelOptions::new().label("Orders").custom_filter(
        ListFilter::new("size", "Order size")
            .choice("big", "Over 100", || order::Column::Total.gte(100))
            .choice("odd", "Tiny or huge", || {
                Condition::any()
                    .add(order::Column::Total.lt(10))
                    .add(order::Column::Total.gt(500))
            })
            .choice("unpaid_big", "Big and unpaid", || {
                Condition::all()
                    .add(order::Column::Total.gte(100))
                    .add(order::Column::Paid.eq(false))
            }),
    )
}

async fn setup() -> (Router, DatabaseConnection) {
    let db = common::database().await;
    let app = App::new(
        db.clone(),
        AuthConfig::new(SECRET).unwrap().cookie_secure(false),
    )
    .model::<customer::Entity>(customer_options(&db))
    .model::<order::Entity>(order_options());
    app.migrate().await.unwrap();
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    for (first, last) in [("Zoe", "Adams"), ("Ann", "Young"), ("Max", "Moss")] {
        customer::ActiveModel {
            first_name: Set(first.into()),
            last_name: Set(last.into()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    for (customer_id, total, paid) in [
        (1, 5, true),
        (1, 150, false),
        (2, 700, true),
        (2, 50, true),
        (2, 120, true),
    ] {
        order::ActiveModel {
            customer_id: Set(customer_id),
            total: Set(total),
            paid: Set(paid),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    (app.router().unwrap(), db)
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
}

/// The order ids an API list returns.
async fn api_ids(app: &Router, token: &str, query: &str) -> (StatusCode, Vec<i64>) {
    let reply = send(
        app,
        Request::get(format!("/api/shop_order?{query}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    let ids = json["data"]
        .as_array()
        .map(|rows| rows.iter().filter_map(|r| r["id"].as_i64()).collect())
        .unwrap_or_default();
    (reply.status, ids)
}

async fn bearer(app: &Router) -> String {
    let reply = send(
        app,
        Request::post("/api/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"username":"root","password":"{PASSWORD}"}}"#
            )))
            .unwrap(),
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    json["token"].as_str().unwrap().to_owned()
}

/// The ids of the rows a list page shows, in order.
fn row_ids(body: &str, model: &str) -> Vec<String> {
    let marker = format!("/{model}/");
    let mut ids: Vec<String> = Vec::new();
    for part in body.split("href=\"").skip(1) {
        let href = part.split('"').next().unwrap().replace("&#x2f;", "/");
        if let Some(rest) = href.strip_prefix(&format!("/admin{marker}"))
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && !ids.iter().any(|i| i == rest)
        {
            ids.push(rest.to_owned());
        }
    }
    ids
}

#[tokio::test]
async fn computed_columns_show_on_the_list() {
    let (app, _db) = setup().await;
    let root = Browser::login(&app, "root", PASSWORD).await;
    let list = root.get(&app, "/admin/customer").await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    for expected in [
        "Zoe Adams",
        "Ann Young",
        "Max Moss",
        "2 orders",
        "3 orders",
        "0 orders",
    ] {
        assert!(list.body.contains(expected), "{expected} in {}", list.body);
    }
    // The name orders by the last name; the count cannot be ordered by.
    assert!(list.body.contains("sort=last_name"), "{}", list.body);
    assert!(!list.body.contains("sort=orders") && !list.body.contains("sort=full_name"));
    let sorted = root.get(&app, "/admin/customer?sort=-last_name").await;
    assert_eq!(
        row_ids(&sorted.body, "customer"),
        ["2", "3", "1"],
        "Young, Moss, Adams"
    );
    assert!(
        sorted.body.contains(r#"aria-sort="descending""#),
        "{}",
        sorted.body
    );
}

#[tokio::test]
async fn custom_filters_narrow_the_list_and_the_api() {
    let (app, _db) = setup().await;
    let root = Browser::login(&app, "root", PASSWORD).await;
    let list = root.get(&app, "/admin/shop_order").await;
    assert!(
        list.body.contains("Order size") && list.body.contains(">Tiny or huge</option>"),
        "{}",
        list.body
    );
    let big = root.get(&app, "/admin/shop_order?size=big").await;
    assert_eq!(row_ids(&big.body, "shop_order"), ["2", "3", "5"]);
    assert!(
        big.body.contains(r#"<option value="big" selected>"#),
        "{}",
        big.body
    );
    let odd = root.get(&app, "/admin/shop_order?size=odd").await;
    assert_eq!(row_ids(&odd.body, "shop_order"), ["1", "3"]);
    let both = root.get(&app, "/admin/shop_order?size=unpaid_big").await;
    assert_eq!(row_ids(&both.body, "shop_order"), ["2"]);
    // A stale link shows everything rather than an error.
    let stale = root.get(&app, "/admin/shop_order?size=huge").await;
    assert_eq!(row_ids(&stale.body, "shop_order").len(), 5);
    // Combined with a column filter.
    let paid_big = root.get(&app, "/admin/shop_order?size=big&paid=true").await;
    assert_eq!(row_ids(&paid_big.body, "shop_order"), ["3", "5"]);

    let token = bearer(&app).await;
    assert_eq!(
        api_ids(&app, &token, "size=odd").await,
        (StatusCode::OK, vec![1, 3])
    );
    let (status, _) = api_ids(&app, &token, "size=huge").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let doc = send(
        &app,
        Request::get("/api/openapi.json")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let doc: serde_json::Value = serde_json::from_str(&doc.body).unwrap();
    let parameters = doc["paths"]["/api/shop_order"]["get"]["parameters"]
        .as_array()
        .unwrap();
    let size = parameters
        .iter()
        .find(|p| p["name"] == "size")
        .expect("documented");
    assert_eq!(
        size["schema"]["enum"],
        serde_json::json!(["big", "odd", "unpaid_big"])
    );
}

#[tokio::test]
async fn misnamed_columns_and_filters_are_refused_at_start() {
    let db = common::database().await;
    let refused = |options: ModelOptions| {
        App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
            .model::<customer::Entity>(options)
            .router()
            .expect_err("refused")
            .to_string()
    };
    let column = || ListColumn::new("first_name", "F", |_row| String::new());
    assert!(refused(ModelOptions::new().list_column(column())).contains("already has a column"));
    let bad_sort = ListColumn::new("full", "F", |_row| String::new()).sort_by("nope");
    assert!(refused(ModelOptions::new().list_column(bad_sort)).contains("sorts by `nope`"));
    let page = ListFilter::new("page", "P").choice("a", "A", || customer::Column::Id.eq(1));
    assert!(refused(ModelOptions::new().custom_filter(page)).contains("taken"));
    let empty = ListFilter::new("kind", "K");
    assert!(refused(ModelOptions::new().custom_filter(empty)).contains("no choices"));
    let twice = ListFilter::new("kind", "K")
        .choice("a", "A", || customer::Column::Id.eq(1))
        .choice("a", "B", || customer::Column::Id.eq(2));
    assert!(refused(ModelOptions::new().custom_filter(twice)).contains("listed twice"));
}
