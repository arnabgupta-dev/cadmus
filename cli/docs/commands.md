---
title: Commands
section: Reference
order: 210
summary: Every command - the cadmus tool, and the management commands each project has.
---

## The cadmus command

Installed with `cargo install cadmus-cli`.

| Command | What it does |
|---|---|
| `cadmus new NAME [--database sqlite\|postgres\|mysql] [--features F,...] [--framework-path PATH]` | create a project in a new folder, with only the features named built in |
| `cadmus add FEATURE ...` | build in more in the project in the current folder: edits `Cargo.toml`, adds login methods to `methods()` in `src/settings.rs` and their keys to `.env` |
| `cadmus generate model NAME field:type ...` | add a model to the project in the current folder (`cadmus g model` for short) |
| `cadmus delete model NAME [--yes]` | remove a model: its file and its lines in `src/models/mod.rs` (see [Deleting a model](models.md#deleting-a-model)) |
| `cadmus secret` | print a new secret key |
| `cadmus mcp` | serve the MCP protocol for AI agents (see [Building with AI agents](ai-agents.md)) |

`--framework-path` uses a local copy of Cadmus instead of the version on crates.io.

The features are: `sqlite`, `postgres`, `mysql` (databases); `s3`, `azure`, `gcs` (file
storage); `google`, `microsoft`, `github`, `facebook`, `oidc`, `magic-link` (login methods);
`smtp` (sending e-mail). Passwords, two-factor login, API keys, refresh tokens and rate
limits are always built in.

## Project commands

Every project is also its own command line. Run them as `cargo run -- <command>`, or
`./target/release/<project> <command>` for a built program.

| Command | What it does |
|---|---|
| `serve [--bind addr]` | start the server |
| `makemigrations [--name N] [--empty] [--check] [--no-input]` | write a migration for the model changes into `src/migrations` |
| `migrate [target] [--fake]` | apply new migrations, or roll back to `target` (a name, a number such as `0002`, or `zero`) |
| `showmigrations` | list migrations and whether this database has had each |
| `inspectdb [TABLE...] [--dry-run]` | write models for tables the database already has into `src/models` (see [Taking over an existing database](migrations.md#taking-over-an-existing-database)) |
| `sqlmigrate NAME [--backwards]` | print the SQL a migration runs on this database |
| `createsuperuser --username U [--email E] [--password-stdin]` | create a superuser |
| `changepassword --username U [--password-stdin]` | change a password |
| `promote --username U` | make an existing account an active superuser |
| `totp --username U [--disable]` | turn two-factor login on (prints a QR code) or off |
| `apikey --username U --name N [--days D] [--read-only]` | make an API key (90 days by default; `--days 0` for never) |
| `openapi` | print the API description as JSON |
| `routes` | list the generated addresses |
| `check` | check the configuration without starting the server |
| `runjob NAME` | run one of the project's [jobs](jobs.md) now |
| `reencrypt` | encrypt every [encrypted field](models.md#secrets)'s value again with the first encryption key |
| `jobs` | run the project's [jobs](jobs.md) as they fall due, without serving requests |
| `dump [MODEL...] [--output FILE]` | write the records of some models (default: all) as JSON; see [Copying records](#copying-records-between-databases) |
| `load FILE [--check]` | write the records of a file made by `dump` (`-` reads standard input) |

Add `--help` to any command for its options.

## makemigrations

| Option | Effect |
|---|---|
| `--name N` | name the migration (default: made up from the changes) |
| `--empty` | write a migration with no changes, to fill in by hand |
| `--check` | write nothing; fail if the models have changes without a migration |
| `--no-input` | ask nothing: nothing is taken as a rename, and new required fields need a default |

## migrate

| Example | Effect |
|---|---|
| `migrate` | apply every migration this database has not had |
| `migrate 0002` | roll back the migrations after `0002` (or apply up to it) |
| `migrate zero` | roll back every migration of the project |
| `migrate 0002 --fake` | record or forget migrations without running them |

## Copying records between databases

`dump` writes the records of some models as one JSON file, and `load` writes them into
another database: catalogues, plans and prices made on staging and copied to production, or
records to start a new environment with.

```sh
cargo run -- dump plan price --output catalogue.json      # on staging
cargo run -- load catalogue.json --check                  # on production: does it fit?
cargo run -- load catalogue.json
```

- **Models** are named by their URL name; with none, every model is in the file. The
  built-in accounts and groups are never in it.
- **Records keep their ids.** A record whose id is already in the database replaces it; the
  others are added; records the file does not have stay as they are. PostgreSQL's id
  sequences are moved past the ids loaded, so the next new record gets a new one.
- **All or nothing.** The whole file loads in one transaction; if a record is refused (a
  foreign key to a record that is not there, a value that does not fit its column), nothing
  is kept, and the error names the model and field. `--check` loads it and then undoes it.
- **Order.** Models come after the models their foreign keys point to, whatever the order
  in the file, and many-to-many fields are set once every record is in. A record pointing to
  another of the same model may come before it.
- **What is copied is what is stored.** Save hooks do not run, the audit log does not record
  the load, and every column is copied, hidden ones included. Encrypted values stay
  encrypted: they open only where the same key is among the `encryption_keys`.
- A file with a column the model no longer has (renamed since the dump, say) is refused
  before anything is written; a column the file leaves out takes its default on new records
  and is kept on replaced ones.

Superusers can do the same from the admin's [Data page](admin.md#the-data-page). In code,
`App::dump_data` and `App::load_data` do it too, for tests that start from a known set of
records:

```rust
let records: serde_json::Value = serde_json::from_str(include_str!("fixtures/catalogue.json"))?;
app.load_data(&records, false).await?;
```

A model with a `Resource` of your own is written through its `create` and `update` (or its
own `dump` and `load`, if it has them).

## Commands of your own

Chores, reports, imports and anything else you run by hand or from a scheduler (cron, a
Kubernetes CronJob) can be commands of the same program. (Chores that should simply run
every so often can be [jobs](jobs.md) instead, run by the servers themselves.) Register
commands in `main.rs`:

```rust
let app = models::register(app)
    .command("close_expired", "Close subscriptions whose period ended", |ctx| async move {
        let dry_run = ctx.args.iter().any(|a| a == "--dry-run");
        let closed = billing::close_expired(&ctx.db, dry_run).await?;
        println!("closed {closed}");
        Ok(())
    });
```

`cargo run -- close_expired --dry-run` runs it, and `cargo run -- --help` lists it with the
built-in commands. The handler gets the database connection (`ctx.db`) and the words typed
after the name (`ctx.args`), to parse as you like. A name already taken by a built-in command
stops the program at startup. An error returned by the handler is printed and the program
exits with a failure, so schedulers notice.

