//! The app the benchmarks run against: one model with seeded rows, a route of its own, and
//! the same app as plain axum for comparison.
//!
//! Settings that would otherwise decide the results are fixed here and named in every
//! report: rate limits and login limits are off (they would answer `429`), and the request
//! log is off unless asked for (writing it costs more than most requests).

use axum::Router;
use axum::routing::get;
use cadmus::settings::RateLimitSettings;
use cadmus::{App, AuthConfig, ModelOptions, create_superuser};
use sea_orm::{ActiveValue::Set, ConnectOptions, Database, DatabaseConnection, EntityTrait};

/// The account the benchmarks log in as.
pub const USERNAME: &str = "bench";
/// Its password.
pub const PASSWORD: &str = "a benchmark password, long enough";
const SECRET: &str = "benchmark-secret-benchmark-secret-0123456789";

/// The model every database scenario reads and writes.
pub mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "item")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        pub category: i32,
        pub price: i32,
        pub in_stock: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The route both servers have: as little work as a handler can do.
fn own_routes() -> Router {
    Router::new().route("/bench/hello", get(|| async { "hello" }))
}

/// The same route on plain axum, without anything Cadmus puts around routes: the baseline
/// the framework's own cost is measured against.
pub fn bare() -> Router {
    own_routes()
}

/// Connects to `url`, with a pool of `pool` connections.
///
/// # Errors
/// If the database cannot be reached.
pub async fn connect(url: &str, pool: u32) -> Result<DatabaseConnection, sea_orm::DbErr> {
    let mut options = ConnectOptions::new(url);
    // As Cadmus's own pools: only connections that sat unused are checked before use.
    options
        .max_connections(pool)
        .sqlx_logging(false)
        .test_before_acquire_if_idle_for(std::time::Duration::from_secs(30));
    Database::connect(options).await
}

/// The benchmark app over `db`: tables made, the account created, `rows` items seeded.
///
/// # Errors
/// If the database refuses the tables or the rows.
pub async fn app(db: &DatabaseConnection, rows: u32) -> Result<App, cadmus::AdminError> {
    let auth = AuthConfig::new(SECRET)?
        // Login attempts are what the `login` scenario sends; limiting them would measure the
        // limiter instead of the password check.
        .login_limit(0, 1)
        .cookie_secure(false);
    let app = App::new(db.clone(), auth)
        .model::<item::Entity>(
            ModelOptions::new()
                .label("Items")
                .search_fields(["name"])
                .list_display(["name", "category", "price", "in_stock"]),
        )
        .routes(own_routes())
        .rate_limit(RateLimitSettings {
            enabled: false,
            ..Default::default()
        });
    app.migrate().await?;
    create_superuser(db, USERNAME, PASSWORD).await?;
    seed(db, rows).await?;
    Ok(app)
}

/// `rows` items, the same every time: 20 categories, prices from 0 to 999.
async fn seed(db: &DatabaseConnection, rows: u32) -> Result<(), sea_orm::DbErr> {
    let all: Vec<i32> = (1..=i32::try_from(rows).unwrap_or(i32::MAX)).collect();
    for batch in all.chunks(500) {
        let models = batch.iter().map(|&i| item::ActiveModel {
            name: Set(format!("item {i}")),
            category: Set(i % 20),
            price: Set((i * 37) % 1000),
            in_stock: Set(i % 3 != 0),
            ..Default::default()
        });
        item::Entity::insert_many(models).exec(db).await?;
    }
    Ok(())
}
