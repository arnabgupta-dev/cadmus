//! Routes of your own, documented automatically from what their handlers take and return.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{Request, StatusCode, header};
use cadmus::routing::{ApiRoutes, Created, NoContent, delete, get, post};
use cadmus::{ApiResult, App, AuthConfig, CurrentUser, ModelOptions};
use http_body_util::BodyExt;
use schemars::JsonSchema;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

mod quote {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "quote")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub total: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// A priced quote.
#[derive(Serialize, JsonSchema)]
struct Estimate {
    id: u64,
    /// Total in cents.
    total: i64,
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct NewEstimate {
    /// What to price.
    items: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Search {
    /// Words to look for.
    q: String,
    page: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct LinePath {
    id: u64,
    line: u32,
}

async fn show_estimate(Path(id): Path<u64>) -> ApiResult<Json<Estimate>> {
    Ok(Json(Estimate {
        id,
        total: 1250,
        note: None,
    }))
}

async fn create_estimate(
    _user: CurrentUser,
    Json(new): Json<NewEstimate>,
) -> Created<Json<Estimate>> {
    Created(Json(Estimate {
        id: 7,
        total: 100 * new.items.len() as i64,
        note: None,
    }))
}

async fn cancel_estimate(_user: CurrentUser, Path(_id): Path<u64>) -> NoContent {
    NoContent
}

async fn search_estimates(
    user: Option<CurrentUser>,
    Query(search): Query<Search>,
) -> Json<Vec<Estimate>> {
    let note = user.map(|u| u.username().to_owned());
    Json(vec![Estimate {
        id: 1,
        total: search.q.len() as i64,
        note,
    }])
}

async fn show_line(Path(path): Path<LinePath>) -> String {
    format!("{} {}", path.id, path.line)
}

async fn in_pair(Path((id, line)): Path<(u64, u32)>) -> String {
    format!("{id}/{line}")
}

#[derive(Clone)]
struct Pricing {
    rate: i64,
}

async fn rate(State(pricing): State<Pricing>) -> Json<i64> {
    Json(pricing.rate)
}

fn routes() -> ApiRoutes {
    ApiRoutes::new()
        .tag("Estimates")
        .route(
            "/estimates",
            post(create_estimate)
                .description("Prices the items.")
                .get(search_estimates)
                .summary("Find estimates"),
        )
        .route(
            "/estimates/{id}",
            get(show_estimate).delete(cancel_estimate).deprecated(),
        )
        .route("/estimates/{id}/lines/{line}", get(show_line))
        .route("/pairs/{id}/{line}", get(in_pair).tag("Pairs"))
        .route("/files/{*rest}", get(|| async { "file" }))
        .merge(
            ApiRoutes::new()
                .route("/rate", get(rate))
                .with_state(Pricing { rate: 3 }),
        )
}

fn new_app(db: &DatabaseConnection) -> App {
    App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<quote::Entity>(ModelOptions::new())
        .api_routes(routes())
}

async fn document() -> Value {
    let db = common::database().await;
    new_app(&db).openapi().unwrap()
}

#[tokio::test]
async fn handlers_are_documented_from_their_arguments_and_answers() {
    let doc = document().await;
    let paths = &doc["paths"];

    let show = &paths["/estimates/{id}"]["get"];
    assert_eq!(show["summary"], "Show estimate", "{show}");
    assert_eq!(show["operationId"], "show_estimate");
    assert_eq!(show["tags"], json!(["Estimates"]));
    assert_eq!(show["security"], json!([]), "public");
    assert_eq!(show["parameters"][0]["name"], "id");
    assert_eq!(show["parameters"][0]["in"], "path");
    assert_eq!(show["parameters"][0]["schema"]["type"], "integer");
    assert_eq!(
        show["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Estimate"
    );
    assert_eq!(
        show["responses"]["4XX"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Error"
    );

    let estimate = &doc["components"]["schemas"]["Estimate"];
    assert_eq!(estimate["description"], "A priced quote.");
    assert_eq!(
        estimate["properties"]["total"]["description"],
        "Total in cents."
    );
    assert_eq!(
        estimate["properties"]["note"]["nullable"], true,
        "{estimate}"
    );
    // The models' schemas are still there.
    assert!(doc["components"]["schemas"]["Quote"].is_object());

    let create = &paths["/estimates"]["post"];
    assert_eq!(create["summary"], "Create estimate");
    assert_eq!(create["description"], "Prices the items.");
    assert!(
        create.get("security").is_none(),
        "the document's own: {create}"
    );
    assert!(create["responses"]["401"].is_object());
    assert!(create["responses"]["201"]["content"]["application/json"].is_object());
    assert_eq!(
        create["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/NewEstimate"
    );

    let search = &paths["/estimates"]["get"];
    assert_eq!(search["summary"], "Find estimates");
    assert_eq!(search["security"][0], json!({}), "a login is optional");
    assert!(search["security"].as_array().unwrap().len() > 1);
    let q = search["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "q")
        .unwrap();
    assert_eq!(q["in"], "query");
    assert_eq!(q["required"], true);
    assert_eq!(q["description"], "Words to look for.");
    let page = search["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "page")
        .unwrap();
    assert_eq!(page["required"], false);

    let cancel = &paths["/estimates/{id}"]["delete"];
    assert!(cancel["responses"]["204"].is_object());
    assert_eq!(cancel["deprecated"], true);
    assert!(show.get("deprecated").is_none());

    let line = &paths["/estimates/{id}/lines/{line}"]["get"];
    let names: Vec<&str> = line["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["id", "line"]);
    assert_eq!(
        line["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );

    let pair = &paths["/pairs/{id}/{line}"]["get"];
    assert_eq!(pair["parameters"][1]["name"], "line");
    assert_eq!(pair["parameters"][1]["schema"]["type"], "integer");
    assert_eq!(pair["tags"], json!(["Pairs", "Estimates"]));

    // A closure has no name to make a summary from; the path's names are still parameters.
    let file = &paths["/files/{rest}"]["get"];
    assert!(file.get("summary").is_none());
    assert_eq!(file["parameters"][0]["name"], "rest");

    let tags: Vec<&str> = doc["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        tags.contains(&"Estimates") && tags.contains(&"Pairs"),
        "{tags:?}"
    );
}

#[tokio::test]
async fn the_routes_answer_as_their_handlers_say() {
    let db = common::database().await;
    let app = new_app(&db);
    app.migrate().await.unwrap();
    let router = app.router().unwrap();
    let call = |method: &str, path: &str, body: Option<Value>| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let router = router.clone();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }
    };
    let (status, body) = call("GET", "/estimates/5", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["id"], 5);
    assert_eq!(call("GET", "/pairs/3/4", None).await.1, "3/4");
    assert_eq!(call("GET", "/rate", None).await.1, "3");
    let (status, _) = call("POST", "/estimates", Some(json!({ "items": ["a"] }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "needs a login");
    assert_eq!(
        call("GET", "/estimates?q=abc", None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn state_handed_over_with_with_state_still_documents_the_route() {
    let db = common::database().await;
    let doc = new_app(&db).openapi().unwrap();
    assert!(doc["paths"]["/rate"]["get"].is_object());
}

#[tokio::test]
async fn a_type_named_like_a_model_schema_is_refused() {
    /// Not the model's schema.
    #[derive(Serialize, JsonSchema)]
    struct Quote {
        words: String,
    }
    async fn quote_words() -> Json<Quote> {
        Json(Quote {
            words: String::new(),
        })
    }
    let db = common::database().await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<quote::Entity>(ModelOptions::new())
        .api_routes(ApiRoutes::new().route("/words", get(quote_words)));
    let error = app.router().unwrap_err().to_string();
    assert!(error.contains("schema named `Quote`"), "{error}");
}

#[tokio::test]
async fn without_documented_routes_the_document_is_as_before() {
    let db = common::database().await;
    let plain = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<quote::Entity>(ModelOptions::new())
        .openapi()
        .unwrap();
    let with_empty = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<quote::Entity>(ModelOptions::new())
        .api_routes(ApiRoutes::new())
        .openapi()
        .unwrap();
    assert_eq!(plain, with_empty);
}

#[test]
fn deleting_is_documented_too() {
    // Compiles: `delete` is a free function as well as a method.
    let _: ApiRoutes = ApiRoutes::new().route("/estimates/{id}/cancel", delete(cancel_estimate));
}
