//! Taking over an existing database: `inspectdb` writes models for its tables, and a first
//! migration recorded with `--fake` describes them without changing anything.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use cadmus::migrations::{Column, ForeignKey, Migration, Table, Type};
use cadmus::{App, AuthConfig, ModelOptions};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
static NEXT: AtomicU32 = AtomicU32::new(0);

/// A models directory as `cadmus new` makes it.
fn models_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cadmus-inspectdb-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("mod.rs"),
        "use cadmus::App;\n\n// cadmus:modules (generated modules are added above this line)\n\n\
         pub fn register(app: App) -> App {\n    app\n    // cadmus:models (generated models are registered above this line)\n}\n",
    )
    .unwrap();
    dir
}

/// The tables as another system made them, with a row of data.
async fn existing(db: &DatabaseConnection) {
    let id = match db.get_database_backend() {
        sea_orm::DbBackend::Postgres => "id SERIAL PRIMARY KEY",
        sea_orm::DbBackend::MySql => "id INTEGER PRIMARY KEY AUTO_INCREMENT",
        _ => "id INTEGER PRIMARY KEY AUTOINCREMENT",
    };
    for sql in [
        format!("CREATE TABLE customer ({id}, name VARCHAR(80) NOT NULL, notes TEXT)"),
        format!(
            "CREATE TABLE invoice ({id}, customer_id INTEGER NOT NULL, paid BOOLEAN NOT NULL, \
             FOREIGN KEY (customer_id) REFERENCES customer (id))"
        ),
        "INSERT INTO customer (name, notes) VALUES ('Ada', NULL)".to_owned(),
        "INSERT INTO invoice (customer_id, paid) VALUES (1, TRUE)".to_owned(),
    ] {
        db.execute_unprepared(&sql).await.unwrap();
    }
}

// What `inspectdb` writes for `customer`, used as a model below.
mod customer {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "customer")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        #[sea_orm(column_type = "Text")]
        pub notes: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

// What `inspectdb` writes for `invoice`.
mod invoice {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "invoice")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub customer_id: i32,
        pub paid: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::customer::Entity",
            from = "Column::CustomerId",
            to = "super::customer::Column::Id"
        )]
        Customer,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

#[tokio::test]
async fn inspectdb_writes_and_registers_models_for_existing_tables() {
    let db = common::database().await;
    existing(&db).await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    app.migrate().await.unwrap();
    let dir = models_dir();

    let written = app.inspect_tables(&dir, &[]).await.unwrap();
    assert_eq!(
        written,
        ["customer", "invoice"],
        "Cadmus's own tables are left out"
    );

    let customer = std::fs::read_to_string(dir.join("customer.rs")).unwrap();
    for line in [
        "#[sea_orm(table_name = \"customer\")]",
        "    #[sea_orm(primary_key)]\n    pub id: i32,",
        "    pub name: String,",
        "    pub notes: Option<String>,",
        "pub enum Relation {}",
    ] {
        assert!(customer.contains(line), "missing {line:?} in\n{customer}");
    }
    let invoice = std::fs::read_to_string(dir.join("invoice.rs")).unwrap();
    for line in [
        "    pub customer_id: i32,",
        "    pub paid: bool,",
        "belongs_to = \"super::customer::Entity\"",
        "    Customer,",
    ] {
        assert!(invoice.contains(line), "missing {line:?} in\n{invoice}");
    }
    let registry = std::fs::read_to_string(dir.join("mod.rs")).unwrap();
    assert!(
        registry.contains("pub mod customer;\npub mod invoice;\n// cadmus:modules"),
        "{registry}"
    );
    assert!(
        registry
            .contains(".model::<invoice::Entity>(cadmus::ModelOptions::new().label(\"Invoice\"))"),
        "{registry}"
    );

    // A second run finds nothing left to do, and a named table that exists is not rewritten.
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<customer::Entity>(ModelOptions::new())
        .model::<invoice::Entity>(ModelOptions::new());
    assert!(app.inspect_tables(&dir, &[]).await.unwrap().is_empty());
    let again = app
        .inspect_tables(&dir, &["customer".to_owned()])
        .await
        .unwrap();
    assert!(again.is_empty(), "customer.rs exists already");
    let error = app
        .inspect_tables(&dir, &["nope".to_owned()])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("nope"), "{error}");
}

/// The first migration as `makemigrations` writes it for the models above.
fn initial() -> Migration {
    Migration::new("0001_initial")
        .create_table(
            Table::new("customer")
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("name", Type::String(None)))
                .column(Column::new("notes", Type::Text).null()),
        )
        .create_table(
            Table::new("invoice")
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("customer_id", Type::Integer))
                .column(Column::new("paid", Type::Boolean))
                .foreign_key(ForeignKey::new(
                    "fk-invoice-customer_id",
                    ["customer_id"],
                    "customer",
                    ["id"],
                )),
        )
}

#[tokio::test]
async fn a_faked_first_migration_takes_over_the_tables_as_they_are() {
    let db = common::database().await;
    existing(&db).await;
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<customer::Entity>(ModelOptions::new())
        .model::<invoice::Entity>(ModelOptions::new());

    // Without migrations, makemigrations would create both tables...
    let dir = models_dir().join("migrations");
    let made = app.make_migration(&dir, Some("initial")).unwrap().unwrap();
    assert_eq!(made.changes, ["+ table customer", "+ table invoice"]);

    // ...so the first migration is recorded without running it.
    let app = app.migrations(vec![initial()]);
    assert!(
        app.pending_changes().unwrap().is_empty(),
        "the migration matches the models"
    );
    app.migrate_to(Some("0001"), true).await.unwrap();
    assert!(
        app.migrate_to(None, false).await.unwrap().is_empty(),
        "nothing left to run"
    );

    let backend = db.get_database_backend();
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT name FROM customer WHERE id = 1",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<String>("", "name").unwrap(),
        "Ada",
        "the data is untouched"
    );
}

#[tokio::test]
async fn existing_checks_are_carried_over_to_the_models() {
    let db = common::database().await;
    let id = match db.get_database_backend() {
        sea_orm::DbBackend::Postgres => "id SERIAL PRIMARY KEY",
        sea_orm::DbBackend::MySql => "id INTEGER PRIMARY KEY AUTO_INCREMENT",
        _ => "id INTEGER PRIMARY KEY AUTOINCREMENT",
    };
    db.execute_unprepared(&format!(
        "CREATE TABLE seat_plan ({id}, \
         seats INTEGER NOT NULL CONSTRAINT seats_positive CHECK (seats > 0), \
         user_id INTEGER, org_id INTEGER, \
         CONSTRAINT one_owner CHECK ((user_id IS NULL) <> (org_id IS NULL)))"
    ))
    .await
    .unwrap();
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    app.migrate().await.unwrap();
    let dir = models_dir();
    let written = app
        .inspect_tables(&dir, &["seat_plan".to_owned()])
        .await
        .unwrap();
    assert_eq!(written, ["seat_plan"]);
    let registry = std::fs::read_to_string(dir.join("mod.rs")).unwrap();
    assert!(
        registry.contains(
            ".model::<seat_plan::Entity>(cadmus::ModelOptions::new().label(\"Seat plan\")\n            .check("
        ),
        "{registry}"
    );
    // Each database prints the condition its own way (MySQL quotes the names).
    let line = |name: &str| {
        registry
            .lines()
            .find(|l| l.contains(&format!(".check(\"{name}\", ")))
            .unwrap_or_else(|| panic!("no check {name} in\n{registry}"))
            .replace('`', "")
            .to_lowercase()
    };
    assert!(line("seats_positive").contains("seats > 0"), "{registry}");
    let owner = line("one_owner");
    assert!(
        owner.contains("user_id is null")
            && owner.contains("<>")
            && owner.contains("org_id is null"),
        "{registry}"
    );
}
