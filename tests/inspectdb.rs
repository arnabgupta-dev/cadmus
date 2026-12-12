//! Taking over an existing database: `inspectdb` writes models for its tables, and a first
//! migration recorded with `--fake` describes them without changing anything.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use cadmus::migrations::{Column, ForeignKey, Index, Migration, MigrationEvent, Table, Type};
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

// What `inspectdb` writes for the `wallet` table below.
mod wallet {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "wallet")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        #[sea_orm(unique)]
        pub public_id: String,
        pub owner_user_id: Option<i32>,
        pub owner_org_id: Option<i32>,
        #[sea_orm(default_value = "USD")]
        pub currency: String,
        #[sea_orm(default_value = 0)]
        pub balance: i32,
        #[sea_orm(default_expr = "Expr::val(-1)")]
        pub priority: i32,
        #[sea_orm(default_value = 10000000000i64)]
        pub cap: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[tokio::test]
async fn indexes_unique_constraints_and_defaults_are_carried_over() {
    let db = common::database().await;
    let backend = db.get_database_backend();
    let (id, partial) = match backend {
        sea_orm::DbBackend::Postgres => ("id SERIAL PRIMARY KEY", true),
        sea_orm::DbBackend::MySql => ("id INTEGER PRIMARY KEY AUTO_INCREMENT", false),
        _ => ("id INTEGER PRIMARY KEY AUTOINCREMENT", true),
    };
    let mut statements = vec![
        format!(
            "CREATE TABLE wallet ({id}, public_id VARCHAR(36) NOT NULL UNIQUE, \
             owner_user_id INTEGER, owner_org_id INTEGER, \
             currency VARCHAR(3) NOT NULL DEFAULT 'USD', balance INTEGER NOT NULL DEFAULT 0, \
             priority INTEGER NOT NULL DEFAULT -1, cap BIGINT NOT NULL DEFAULT 10000000000, \
             CONSTRAINT wallet_org_currency UNIQUE (owner_org_id, currency))"
        ),
        "CREATE INDEX wallet_currency_idx ON wallet (currency)".to_owned(),
    ];
    if partial {
        statements.push(
            "CREATE UNIQUE INDEX wallet_live_user ON wallet (owner_user_id) \
             WHERE owner_user_id IS NOT NULL"
                .to_owned(),
        );
    }
    for sql in &statements {
        db.execute_unprepared(sql).await.unwrap();
    }
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    app.migrate().await.unwrap();
    let dir = models_dir();
    app.inspect_tables(&dir, &["wallet".to_owned()])
        .await
        .unwrap();

    let model = std::fs::read_to_string(dir.join("wallet.rs")).unwrap();
    for line in [
        "    #[sea_orm(unique)]\n    pub public_id: String,",
        "    #[sea_orm(default_value = \"USD\")]\n    pub currency: String,",
        "    #[sea_orm(default_value = 0)]\n    pub balance: i32,",
        "    #[sea_orm(default_expr = \"Expr::val(-1)\")]\n    pub priority: i32,",
        "    #[sea_orm(default_value = 10000000000i64)]\n    pub cap: i64,",
        "    #[sea_orm(primary_key)]\n    pub id: i32,",
    ] {
        assert!(model.contains(line), "missing {line:?} in\n{model}");
    }
    assert!(
        !model.contains("To check"),
        "nothing was left out:\n{model}"
    );
    // SQLite keeps a unique constraint of the table's statement under a name of its own.
    let org_currency = if backend == sea_orm::DbBackend::Sqlite {
        "wallet_owner_org_id_currency_key"
    } else {
        "wallet_org_currency"
    };
    let registry = std::fs::read_to_string(dir.join("mod.rs")).unwrap();
    let mut options = vec![
        ".index(\"wallet_currency_idx\", [\"currency\"])".to_owned(),
        format!(".unique(\"{org_currency}\", [\"owner_org_id\", \"currency\"])"),
    ];
    if partial {
        options.push(
            ".unique_where(\"wallet_live_user\", [\"owner_user_id\"], \"owner_user_id IS NOT NULL\")"
                .to_owned(),
        );
    }
    for option in &options {
        assert!(registry.contains(option), "missing {option} in\n{registry}");
    }

    // The models as registered, and the first migration recorded as already done.
    let mut registered = ModelOptions::new()
        .index("wallet_currency_idx", ["currency"])
        .unique(org_currency, ["owner_org_id", "currency"]);
    let live = Index::new("wallet_live_user", ["owner_user_id"])
        .unique()
        .condition("owner_user_id IS NOT NULL");
    if partial {
        registered = registered.unique_where(
            "wallet_live_user",
            ["owner_user_id"],
            "owner_user_id IS NOT NULL",
        );
    }
    let public_id = Column::new("public_id", Type::String(None));
    let mut table = Table::new("wallet")
        .column(
            Column::new("id", Type::Integer)
                .primary_key()
                .auto_increment(),
        )
        .column(public_id.clone().unique())
        .column(Column::new("owner_user_id", Type::Integer).null())
        .column(Column::new("owner_org_id", Type::Integer).null())
        .column(Column::new("currency", Type::String(None)).default("USD"))
        .column(Column::new("balance", Type::Integer).default(0))
        .column(Column::new("priority", Type::Integer).default(-1))
        .column(Column::new("cap", Type::BigInteger).default(10_000_000_000_i64))
        .index(Index::new("wallet_currency_idx", ["currency"]))
        .index(Index::new(org_currency, ["owner_org_id", "currency"]).unique());
    if partial {
        table = table.index(live.clone());
    }
    let initial = Migration::new("0001_initial").create_table(table);
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<wallet::Entity>(registered.clone())
        .migrations(vec![initial.clone()]);
    assert!(
        app.pending_changes().unwrap().is_empty(),
        "{:?}",
        app.pending_changes()
    );
    app.migrate_to(Some("0001"), true).await.unwrap();

    // Later migrations drop and add back what was carried over: each step finds what it
    // expects in the database.
    let mut dropped = Migration::new("0002_drop")
        .drop_index("wallet", Index::new("wallet_currency_idx", ["currency"]))
        .drop_index(
            "wallet",
            Index::new(org_currency, ["owner_org_id", "currency"]).unique(),
        )
        .alter_column("wallet", public_id.clone().unique(), public_id.clone());
    let mut added = Migration::new("0003_add")
        .add_index("wallet", Index::new("wallet_currency_idx", ["currency"]))
        .add_index(
            "wallet",
            Index::new(org_currency, ["owner_org_id", "currency"]).unique(),
        )
        .alter_column("wallet", public_id.clone(), public_id.unique());
    if partial {
        dropped = dropped.drop_index("wallet", live.clone());
        added = added.add_index("wallet", live);
    }
    let app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap())
        .model::<wallet::Entity>(registered)
        .migrations(vec![initial, dropped, added]);
    let applied: Vec<String> = app
        .migrate_to(None, false)
        .await
        .unwrap()
        .into_iter()
        .map(|event| match event {
            MigrationEvent::Applied { name, .. } => name,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(applied, ["0002_drop", "0003_add"]);
    assert!(app.pending_changes().unwrap().is_empty());

    // The defaults are the database's: a row inserted with none of them gets them.
    db.execute_unprepared("INSERT INTO wallet (public_id) VALUES ('a')")
        .await
        .unwrap();
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT currency, priority FROM wallet",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<String>("", "currency").unwrap(), "USD");
    assert_eq!(row.try_get::<i32>("", "priority").unwrap(), -1);
    // The unique constraints are back.
    assert!(
        db.execute_unprepared("INSERT INTO wallet (public_id) VALUES ('a')")
            .await
            .is_err()
    );
}
