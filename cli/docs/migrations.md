---
title: Migrations
section: Guides
order: 70
summary: Keep the database's tables in step with the models - makemigrations, migrate, renames, data changes and rolling back.
---

The database's tables must match your models. *Migrations* are the steps that get them
there, saved as files, so every copy of the project (your laptop, a colleague's, the server)
goes through the same steps.

```sh
cargo run -- makemigrations   # compares the models with the migrations so far, writes the difference
cargo run -- migrate          # applies the migrations this database has not had yet
```

## What a migration looks like

`makemigrations` writes a short Rust file into `src/migrations/` and adds it to the list in
`src/migrations/mod.rs`:

```rust
use cadmus::migrations::*;

pub fn migration() -> Migration {
    Migration::new("0002_post_changes")
        .rename_column("post", "body", "content")
        .add_column("post", Column::new("status", Type::String(None)).default("draft"))
        .drop_column("post", Column::new("views", Type::Integer))
}
```

The same file runs on SQLite, PostgreSQL and MySQL: `migrate` turns each step into the right
SQL for the database it runs on. `cargo run -- sqlmigrate 0002` prints that SQL.

## How it applies them

- Each migration runs as one transaction, so a failure leaves the database as it was.
  MySQL is the exception: it saves table changes as it goes. If a migration fails halfway
  on MySQL, look at what it changed (`sqlmigrate` shows its SQL), undo or finish that by
  hand, then run `migrate` again (or `migrate --fake` to record it as applied).
- Two `migrate` runs take turns: the first holds a lock in the database (the table
  `cadmus_migration_lock`) and the second waits for it, up to ten minutes
  (`App::migration_lock_wait`), then finds nothing left to do. If the first stops without
  letting go, its lock expires after a minute. Running it once per deployment is still the
  clearer setup (see [Deploying](deploying.md#migrations)).
- Applied migrations are recorded in the `cadmus_migration` table;
  `cargo run -- showmigrations` lists which ones this database has had.
- The built-in tables (accounts, uploads) have migrations of their own, applied before yours.
- `migrate` warns when the models have changes that no migration makes yet.

## Renames

A dropped field and a new one look the same as a rename, but a rename keeps the data. So:

- mark the field `#[sea_orm(renamed_from = "body")]`, and `makemigrations` renames it; or
- run `makemigrations` in a terminal, and it asks whether a dropped and a new field (or
  table) of the same shape are a rename.

With `--no-input`, or without a terminal, nothing counts as a rename.

## New required fields

Rows already in the table need a value for a new required field. Either give the field a
default (`#[sea_orm(default_value = "draft")]`), make it optional (`Option<...>`), or type a
value when `makemigrations` asks; it is saved in the migration as `add_column_filled`.

## Changing data

A migration can be edited until it has been applied somewhere. Add data changes with SQL:

```rust
Migration::new("0003_slugs")
    .sql_reversible(
        "UPDATE post SET slug = lower(title)",
        "UPDATE post SET slug = ''",
    )
```

or with Rust code, which runs inside the migration's transaction:

```rust
use sea_orm::ConnectionTrait;

Migration::new("0003_trim").run(|db| {
    Box::pin(async move {
        db.execute_unprepared("UPDATE post SET title = trim(title)").await?;
        Ok(())
    })
})
```

`cargo run -- makemigrations --empty --name slugs` writes an empty migration to start from.

## Rolling back

```sh
cargo run -- migrate 0001     # undo every migration after 0001
cargo run -- migrate zero     # undo all of them
```

A dropped column comes back empty (`0`, `''`, ...). SQL or code without a reverse cannot be
rolled back; `--fake` records or forgets a migration without running anything, for tables
you changed by hand.

## SQLite

SQLite cannot change or drop most columns in place, so for those steps the table is rebuilt:
created anew, rows copied, the old one dropped. Links between tables are checked afterwards.

## In CI

`cargo run -- makemigrations --check` fails if a model changed without a migration, so a
forgotten migration is caught before it is merged.

## Taking over an existing database

A project can start from a database whose tables already exist, made by another program:

1. Point `DATABASE_URL` at it. If it already has tables named like Cadmus's own
   (`auth_user`, `auth_group`, ...), set a
   [table prefix](databases.md#a-database-with-tables-of-its-own) first.
2. `cargo run -- migrate` makes Cadmus's own tables and nothing else.
3. `cargo run -- inspectdb` writes a model into `src/models` for every table without one,
   and registers it in `src/models/mod.rs`. Name tables to take only those
   (`inspectdb customer invoice`), or add `--dry-run` to print the models instead. Columns
   it cannot carry over (a type models do not hold, a name that is not a valid field) are
   listed at the top of the file and with `check:` in the output; so are tables without
   exactly one primary key column, which the admin and the API need. Column defaults become
   `default_value` or `default_expr` on the field, and a unique constraint on one column
   `#[sea_orm(unique)]`. Check constraints, indexes and the other unique constraints go on
   the registration line, under the names the database has for them: `.check(name,
   condition)`, `.index(name, columns)`, `.unique(name, columns)`, and `.unique_where` or
   `.index_where` for a partial index, with conditions as the database prints them. Indexes
   the models cannot describe (on an expression, of another kind than a B-tree, ordered
   descending, with `INCLUDE` columns) are left out, and listed with the rest.
4. Read the models, then `cargo run -- makemigrations --name initial`. The migration it writes
   describes the tables as they are.
5. `cargo run -- migrate 0001 --fake` records that migration as applied without running it,
   since the tables are already there.

From then on, change the models and run `makemigrations` and `migrate` as usual. Migrations
only ever touch the tables of registered models: tables without a model are left alone,
whatever they hold. Defaults, checks and indexes are in the models (from `inspectdb`), so
the first migration lists them, `--fake` leaves the ones already there as they are, and later
migrations change or drop them by the names they have. What `inspectdb` listed as left out
stays in the database as it was, unknown to the migrations.

## Not handled

Renaming a column used in a check or a condition (rewrite the rule too), database enums and array columns, changing a primary key, and changing a column's type on
PostgreSQL when the values cannot be converted. Write those steps with `.sql(...)`.

## Projects without migrations

A project that does not call `.migrations(...)` keeps the older behaviour: `migrate` adds
missing tables and columns to match the models, and never drops or renames anything. To
start keeping migrations, run `makemigrations`, then add `mod migrations;` to `main.rs` and
`.migrations(migrations::all())` to the `App`, as the command explains. The tables already
exist, so `migrate` just records the first migration as applied.
