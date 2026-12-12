---
title: Upgrading
section: Reference
order: 230
summary: What changes when a project moves to a new version of Cadmus, and what to check.
---

## 0.7.2

Fixes, most of them found trying 0.7.1 on a database another program made. There is
nothing to migrate. Two answers change; check them if a client of yours reads them.

### What may change for you

- **Cadmus's own endpoints answer a request they cannot read in JSON.** A broken JSON
  body, a body of the wrong shape, a body without a JSON content type, a number in the path
  or the query that is not one: axum's extractors refuse these in plain text, and the account,
  login, impersonation, model and file endpoints passed that text on. They are now JSON
  errors, in your `App::error_format` if you have one: `400 bad_request`, `413 too_large`,
  `415 unsupported_media_type` and `422 invalid_body`, with axum's text as the message. Routes
  of your own are left as they are; [Errors](custom-code.md#errors) shows how to answer those
  in JSON too.
- **`429`s from the rate limits take your `App::error_format`** (`rate_limited`,
  `too_many_concurrent_requests`). They were sent in Cadmus's own shape even with one set.

### New

- **`ModelOptions::unique(name, columns)`**, for a combination of columns no two rows may
  share, and **`index(name, columns)`** and **`index_where(name, columns, condition)`** for
  indexes under a name of your choosing. See
  [Rules the database keeps](models.md#rules-the-database-keeps).

### Fixes

- **`inspectdb` carries over indexes, unique constraints and column defaults.** It wrote
  columns, foreign keys and checks only, said nothing of the rest, and a later migration
  adding an index back failed on the index already there. Defaults now go on the fields
  (`default_value`, `default_expr`), a unique column gets `#[sea_orm(unique)]`, and the
  other indexes and unique constraints go on the registration line under their own names.
  What models cannot describe, such as an index on an expression or a GIN index, is listed
  at the top of the file and in the output. See
  [Taking over an existing database](migrations.md#taking-over-an-existing-database).

  If you took tables over with an earlier version, run
  `cargo run -- inspectdb <table> --dry-run` to see what it writes now, copy the attributes
  and options into your model, run `makemigrations` with no other change to the models, and
  record that migration with `migrate <its number> --fake`, since the database has them
  already.
- **Unique constraints taken over can be dropped by a migration.** On PostgreSQL, dropping a
  unique index drops the table's unique constraint of that name, if it has one; on SQLite, it
  rebuilds the table, as a constraint in the table's own statement has a name SQLite chose.
- **The API documentation describes signing in as other accounts**, with
  `App::impersonation`: the four endpoints were missing, so the `routes` command and clients
  made from the document did not know them. `GET /auth/me` has a schema now, `Me`, with
  `impersonated_by`.
- **lettre 0.11.26 at least**, with the `smtp` feature, which fixes
  [RUSTSEC-2026-0669](https://rustsec.org/advisories/RUSTSEC-2026-0669) (line breaks in SMTP
  command arguments let a caller inject commands),
  [RUSTSEC-2026-0668](https://rustsec.org/advisories/RUSTSEC-2026-0668) (header injection
  through custom header names) and three lesser advisories
  ([0665](https://rustsec.org/advisories/RUSTSEC-2026-0665),
  [0666](https://rustsec.org/advisories/RUSTSEC-2026-0666),
  [0667](https://rustsec.org/advisories/RUSTSEC-2026-0667)). Updating Cadmus updates it.
- For work on Cadmus itself: `cargo test` builds in the package from crates.io (two tests that
  need the repository's test keys stay out of it), the unit tests pass without the `google`
  feature, and test schemas left behind are dropped on macOS too, so the PostgreSQL tests no
  longer slow down there run after run.

## 0.7.1

New features, and fixes, several of them for security. Nothing that worked in 0.7.0 needs
changing for the new features: each is off until you turn it on. Run `migrate`: it adds an
index to `job_task` (migration `jobs.0003_task_lookup`), the table `auth_impersonation`
(`auth.0007_impersonation`) and, with the audit log on, a column to `audit_entry`
(`audit.0002_impersonator`), and `job_task_key` (`jobs.0004_task_keys`). Until it has, the
audit log's pages and history endpoint fail, and so does `tasks::queue_unique`; changes are
still recorded and other tasks still run.

### New

- **Counters in Redis**, with the `redis` feature: `RedisRateLimitStore` for request limits
  and `RedisLoginStore` for login attempts, shared by every copy of the server. See
  [Rate limits](rate-limits.md#several-instances).
- **Requests in flight**: `RateKey::concurrent(n)` limits how many requests a caller of
  `rate_limit_by` has in flight at once; one more is answered `429`
  (`too_many_concurrent_requests`). `RateLimitStore` has three new methods for it, `enter`,
  `renew` and `leave`, with defaults, so stores of your own still build. See
  [Requests in flight](rate-limits.md#requests-in-flight).
- **More than one limit per request**: `App::rate_limit_per_address(rate)` counts every
  request against its address first, before any credential is looked at, and
  `RateKey::also(key, rate)` adds more allowances. See
  [More than one limit](rate-limits.md#more-than-one-limit).
- **A request body limit per path**: `App::path_body_limit(prefix, Some(bytes))`, like
  `path_timeout`. See [Limits per path](deploying.md#limits-per-path).
- **Providers without a client secret**: `OAuthClient::without_secret(client_id)` for an
  OpenID Connect provider that apps log in with by sending its ID tokens, such as a
  single-tenant Microsoft directory or Firebase. Such a provider has no button on the admin's
  login page. See [Without a client secret](app-logins.md#google-microsoft-github-facebook-and-openid-connect).
- **Spans for SQL queries, Redis commands and HTTPS calls** to providers and e-mail services,
  with the `otel` feature, nested under each request's span. See
  [Traces](deploying.md#traces).
- **E-mails from templates**: `App::email_templates(EmailTemplates::from_dir(..)?)`, and
  `Mail`, taken by handlers (or `App::mail()`), to send them through the app's mailer. See
  [Messages of your own](email.md#messages-of-your-own).
- **A health endpoint**: `App::health("/health")` answers `200` or `503` after checking the
  database and the app's own `App::health_check`s, outside the rate limits, and `503` once
  the server is stopping; `App::shutdown_delay` keeps taking requests meanwhile, so that a
  load balancer moves away first. See [Deploying](deploying.md#health-checks).
- **Tasks once per key**: `tasks::queue_unique(db, name, key, payload)` queues a task only
  if none of that kind with the same key is waiting or running, race-free and without
  spoiling the caller's transaction. A new table, `job_task_key`, is made by `migrate`
  (`jobs.0004_task_keys`). See [Jobs](jobs.md#once-per-key).
- **Audit log retention**: `App::audit_log_keep(duration)` deletes older entries every hour,
  with the job `audit_log_trim`. See [Audit log](audit-log.md#keeping-it).
- **Signing in as another account** (impersonation), for support staff: with
  `App::impersonation`, staff with the permission `impersonate_user` on accounts sign in as
  an account, in the admin or through `POST /api/auth/impersonate`. Each sign-in is a grant
  the token carries, checked on every request and ended at once from the admin or the API;
  the audit log names the member of staff with each change. See
  [Signing in as another account](impersonation.md).
- **API documentation**: Scalar as the viewer at `docs` (`DocsConfig::viewer`); more than one
  document, each of the paths it names and with pages and a password of its own
  (`App::docs_at`, `DocsConfig::paths`); and a document rebuilt from data on request and kept
  (`DocsConfig::rebuild`, `rebuild_every`, `refresher`). `App::docs_with` changes the settings
  configured so far. See [API documentation](api-docs.md).

### Fixes

- **serde_json 1.0.157 at least**, which fixes two security advisories:
  [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650) (JSON nested past
  the parser's depth limit could overflow the stack) and
  [RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649). Updating Cadmus
  updates it.
- **An error reading a login provider's answer no longer logs the URL's query string**,
  which for Facebook carried the access token.
- **Providers whose discovery document has no sign-in page or token endpoint**, such as
  Firebase, which only issues ID tokens, could not be used at all: reading the document
  failed. Their ID tokens are now accepted at `POST /api/auth/<name>`.
- **Routes kept with `.cached(..)` check who is asking** before answering from the cache.
  Answers are kept per account (and its permissions) rather than only per credentials, so an
  API key sent in `X-API-Key`, a logged-out token, a revoked key or an account that may no
  longer log in is never answered with what was kept for someone else. A request without
  credentials checks no login and is answered from the entry of everyone without them. The
  host counts, and so do headers an answer names in `Vary`. Answers kept by 0.7.0 are not
  read again.
- **`.cached_public(..)`** (or `CacheLayer::public`) is new, for routes whose answer is the
  same for everyone: no login is checked and everyone shares one entry. If the handler takes
  `CurrentUser` after all, its answers are not kept.
- **The memory cache holds at most 64 MiB** besides at most 10,000 values;
  `MemoryCache::max_bytes` changes it.
- **Policies are asked about new records and about changes as saved.** `Policy::allows_record`
  is now asked with `Action::Add` of a new record as it would be saved, and a change is
  asked of the new `Policy::allows_change(user, model, before, after)`, which by default asks
  `allows_record` with `Action::Change` of the record as it would be saved: before, a record
  could be moved where the account could not have changed it. A policy that refuses
  changing a record because of a value (such as "published") now refuses setting that value
  too; implement `allows_change` to allow it. See
  [Rules of your own](accounts.md#rules-of-your-own-a-policy).
- **A foreign key cannot be set to a record the account may not see**: another account's,
  for a model with `owned_by`, or one the policy hides. Such a value is refused like any
  invalid one (`422`). Values a record already had are kept.
- **The admin's login page has a request limit by default**: callers who have not logged in
  count against `rate_limit.anonymous` (120 a minute) on admin pages, unless
  `rate_limit.admin` is set. Staff who logged in are not limited, as before.
- **Logins**: names longer than 254 characters are cut before they are looked up, counted or
  recorded; a lock-out is recorded in the audit log once, not at every attempt while it
  lasts; names typed are written to the log with line breaks escaped.
- **Metrics**: requests with a method that is not a standard one are counted under `other`,
  so made-up methods cannot add series without end; `http_requests_in_flight` no longer
  counts requests whose client went away.
- **Tasks and jobs cut off at the shutdown deadline stop**: before, their work went on in
  the background while they were handed to the next server, and could run twice.
- **Dead tasks are deleted after 30 days.**
- **Refresh tokens**: spent and expired ones are deleted (those of a login when it
  refreshes, everyone's at most once an hour when someone logs in). A refresh token sent
  again within 15 seconds of its use is taken for a client trying again and gets a new
  token, rather than ending the login.
- **`migrate` stops if it loses its lock** (it could not renew it in time, or another
  `migrate` took it over), before its next migration. The lock's times, and the leases of
  tasks and jobs, follow the database's clock, so servers whose clocks disagree still agree.
- **The Data page** sends a download while it reads it, one model at a time, so a large
  database is neither held in memory whole nor cut off by the request time limit; an upload
  is read only once its sender is known to be a superuser.
- **Retried routes**: a request body cut off on the way is answered `400`, not `413`.
- **Swagger UI and ReDoc** are checked against the digests of their pinned versions when
  loaded from the CDN.

## 0.7

- **`migrate` takes a lock** in the database (a new table, `cadmus_migration_lock`, made by
  the first `migrate`), so copies that run it at the same time take turns.
  `App::migration_lock_wait` sets how long one waits (ten minutes by default).
- **Login attempts can be counted together** by every copy of the server:
  `App::login_attempt_store(DatabaseLoginStore::new(app.db().clone()))`, or a `LoginAttemptStore`
  of your own; `App::login_attempt_store_down` chooses what happens while it fails (count
  in memory by default). A new built-in table, `auth_login_attempt`, is made by `migrate`.
- **Logins are in the audit log** (when it is on): logins, failed attempts, lock-outs and
  logouts, under the model `auth_login`, and API keys made and revoked and the account
  commands (`createsuperuser`, `promote`, `changepassword`, `totp`) on the account. Expect
  more entries than before; nothing needs changing.
- **One-off background tasks**: `App::task(Task::new(..))` and `cadmus::tasks::queue`,
  with retries, a record of tasks that kept failing, and the admin's Tasks page. See
  [Jobs](jobs.md#one-off-tasks). A new table, `job_task`, is made by `migrate` once the app
  has a task.
- **A permission policy of your own**: `App::policy(..)` with a `Policy` that decides per
  model, per record and per list who may do what. Without one nothing changes. See
  [Rules of your own](accounts.md#rules-of-your-own-a-policy).
- **Retries**: `cadmus::Retry` for calls to other services (attempts, a time limit,
  growing waits, `Retry-After`), and `.retry(..)` on a route (or `RetryLayer`) to try it
  again when the database fails it for a moment. `AdminError::is_transient` tells such
  failures apart. See [Retries](retries.md).
- **A cache**: `Cache` in handlers (`get_or_set`, `get`, `set`, `delete`), `.cached(..)` on
  a `GET` route (or `CacheLayer`) to keep whole answers, in memory by default or in Redis
  with the new `redis` feature and `cache.url`. See [Caching](caching.md). `Settings` has a
  new section, `cache`; settings written with `..Default::default()` need no change.

## 0.6

- **Copying records between databases**: the `dump` and `load` commands, the admin's
  **Data** page for superusers (`App::data_page(false)` turns it off) and
  `App::dump_data`/`App::load_data`. See
  [Copying records between databases](commands.md#copying-records-between-databases).
  `Resource` has new methods with defaults: `dump`, `load` and `load_links`.
- **Your own routes in the API documentation**: `App::api_routes` with `cadmus::routing`
  documents them from their handlers' arguments and return types. `App::routes` works as
  before. See [In the API documentation](custom-code.md#in-the-api-documentation). Cadmus
  now depends on `schemars` 1, re-exported as `cadmus::schemars`.
- **E-mail through a service's HTTP API:** Azure Communication Services, Amazon SES,
  SendGrid, Mailgun, Postmark and Resend, each its own feature (`acs`, `ses`, `sendgrid`,
  `mailgun`, `postmark`, `resend`), chosen by `mail.url`. A `Mailer` of your own for one of
  them can go. A `mail.url` that is not `smtp://` or `smtps://` now names a service; before,
  it stopped the server.
- **A record's page is titled with its name**, its display field ("Jane Austen", with `#1`
  beside it) rather than the model's label and number ("Authors #1"); the breadcrumb, the
  browser tab and the delete confirmation say it too. A record without a name is called by
  the name made from the table (`Author #1`), or by `ModelOptions::singular`, which is new.
  `Resource` implementations of your own get a `singular()` that defaults to `label()`.
- **`inspectdb` carries check constraints over**, as `.check(name, condition)` on each
  model's registration line.
- **Run `migrate`** before starting 0.6: it adds the `auth_signup_rule` table (migration
  `auth.0005_signup_rules`). Until it has run, sign-up follows the settings alone.
- **Sign-up rules in the admin**: superusers let a domain or one invited address sign up on
  the new **Sign-up** page, with groups and a last day, on top of `auth.signup`. See
  [Sign-up rules in the admin](login-methods.md#sign-up-rules-in-the-admin).
- An address whose account is inactive no longer gets a sign-up link when it asks for a
  login link; it gets no message, as an address without an account that may not sign up.

## 0.5

- **Run `migrate`** before starting 0.5: it adds a column to `auth_refresh_token`
  (migration `auth.0004_login_started`). Until it has run, apps can't refresh their logins.
- **Changing `SECRET_KEY` no longer has to log everyone out.** Put the old key in
  `previous_secret_keys` (for example `env_list("PREVIOUS_SECRET_KEYS")`): what it signed
  keeps working until it expires, and everything new is signed with the new key. See
  [Changing the secret key](authentication.md#changing-the-secret-key). `AuthConfig` has
  `previous_secrets`, and `ADMIN_JWT_PREVIOUS_SECRETS` for `AuthConfig::from_env`.
- **Logins can have a longest lifetime.** `auth.login_max_lifetime` (no limit by default)
  ends an app's login that long after it began, however often it refreshes. Logins from
  before the upgrade count from their first refresh after it. `AuthConfig` has
  `login_max_lifetime_secs`, and `ADMIN_LOGIN_MAX_LIFETIME_SECS` for `from_env`.
- **Write-only and encrypted fields**: `ModelOptions::write_only_fields` and
  `encrypted_fields`, with `encryption_keys` in the settings, `FieldCipher` for your own code
  and a `reencrypt` command. See [Secrets](models.md#secrets). `Resource` has a new method,
  `reencrypt`, with a default.
- **Permissions of your own**: `ModelOptions::permission(name, label)` adds one to a model,
  given on the account and group forms, checked with `CurrentUser::has_permission` and
  `require_permission`. `Access` has `grant_permission` and `has_permission`. See
  [Permissions of your own](accounts.md#permissions-of-your-own).
- **Actions with a page of their own**: `ModelOptions::add_action(ModelAction::new(...))`,
  with fields, a confirmation, a permission, buttons on records and above the list, and a
  message or a page of results. `action` and `set_action` work as before. See
  [Actions with a page of their own](admin.md#actions-with-a-page-of-their-own).
- **Pages of your own in the admin** (`App::admin_page`) and a **dashboard** above the
  models (`App::dashboard`). See [Pages of your own](admin.md#pages-of-your-own). With a
  page added, no model may have the URL name `pages`.
- **List columns of your own** (`ModelOptions::list_column`) and **filters of your own**
  (`ModelOptions::custom_filter`). See [Columns of your own](admin.md#columns-of-your-own)
  and [Filters of your own](admin.md#filters-of-your-own).
- **CORS rules per path** (`App::path_cors` with `Cors`). See
  [Other rules for some paths](rest-api.md#other-rules-for-some-paths).
- **Metrics** for Prometheus (`server.metrics_path`, `server.metrics_token`, and
  `cadmus::metrics` for your own) and **traces** for OpenTelemetry (the `otel` feature). See
  [Metrics](deploying.md#metrics) and [Traces](deploying.md#traces).
- `Settings` and `AuthSettings` have new fields, so build them with `..Default::default()`.

## 0.4

- Faster under load:
  - **Database pools** made by `App::from_env` and `App::from_settings` no longer check
    (ping) a connection every time a query takes one; only connections that sat unused for
    30 seconds are checked. That was a round trip to the database before every query.
    Building `App::new` with a `DatabaseConnection` of your own? Do the same with
    `ConnectOptions::test_before_acquire_if_idle_for(Duration::from_secs(30))`.
  - **Logged-in requests**, with a login token, the admin's cookie or an API key, read the
    account once rather than twice. `UserStore` has two new methods, `find_with_access` and
    `api_key_with_access`, which the built-in store answers with one lookup. Their defaults
    ask `find` (or `api_key`), then `access`, as before, so stores of your own need no
    change; override them to answer both with one lookup.
  - **Adding a record** to a model with no many-to-many fields, with the audit log off, is
    one `INSERT` without a transaction around it, which was two more round trips. When the
    model's fields are all text, whole numbers or true/false, the answer is the row as
    saved, which the database returns, rather than read again.
  - **A page of a list** (the REST API's and the admin's) is one query: the total is
    counted inside the query that fetches the page, rather than by a query of its own.
  - **At the connection limit** (`server.max_connections`), only connections with no
    request in progress for half a second are closed to make room, and new connections wait
    until there is room. Before, every open connection was asked to close, busy ones after
    their current request, so a burst of traffic past the limit made clients' next requests
    fail; now it slows down instead.
  - **Up to 10,000 connections** are open at once by default, rather than 1000
    (`server.max_connections`, `MAX_CONNECTIONS`). A client that opens many connections
    at once, as load balancers and HTTP clients do under load, no longer waits for older
    ones to be closed. Each connection is an open file, so on Unix `serve` now raises the
    process's open-file limit to fit them, up to the system's ceiling, and serves fewer
    connections, with a warning in the log, where the ceiling is lower. To keep the old
    limit, set `max_connections: 1000` in `ServerSettings` (or `MAX_CONNECTIONS=1000`).
  - **New connections wait in a longer queue.** The server now asks the kernel to hold up to
    4096 connections it has not accepted yet, rather than the 128 it got before. Past the
    queue, the kernel drops new connections and their clients wait a second or more before
    trying again: under a burst, or at the connection limit, that cost a third of the
    throughput and seconds of waiting. Linux lowers the queue to `net.core.somaxconn`, 4096
    by default since Linux 5.4; raise that setting on older kernels.
- New: the audit log, `App::audit_log()`: who changed what and when, with a History page per
  record, an Audit log page for superusers and `GET /api/<model>/<id>/history`; see
  [Audit log](audit-log.md). `migrate` adds its table once it is on. `ModelOptions` has a
  new field (`not_audited`). The admin's address `/admin/<model>/<id>/history` is taken, as
  is `/admin/system/audit`, so a model with the slug `system` no longer reaches its row
  `audit` there.
- New: jobs, chores of your own that the servers run on a schedule, each run on one server,
  with their runs on the admin's Jobs page; see [Jobs](jobs.md). `App::job`, the `runjob`
  and `jobs` commands, and two built-in tables, added by `migrate` once a project has jobs.
  A model with the slug `system` no longer has the address `/admin/system/jobs` for its
  row `jobs`.
- New: inlines, rows of another model edited in a table on a record's page, such as an
  author's books; see
  [Relations](relations.md#editing-them-on-the-records-page-inlines).
  `ModelOptions::inline` and `cadmus::Inline`; `ModelOptions` has a new field.
- New: above 200 related records, forms, filters, inline tables and many-to-many fields
  offer a box that searches them as you type, where they took a bare id; see
  [Relations](relations.md#in-the-admin). The admin answers the searches at
  `/admin/<model>/_choices`, so a row whose id is `_choices` can no longer be opened there.

## 0.3

- Cadmus needs Rust 1.94 or later (`rust-version`), as SeaORM and SQLx already did.
- **`AdminError::Custom` can no longer be built or matched field by field** outside Cadmus;
  it has a new `details` field. Make it with `AdminError::custom(...)` (and
  `.with_details(...)` for more fields), and match it with `AdminError::Custom { code, .. }`.
- New: `App::error_format` sends JSON errors in your own shape; see
  [Your own error shape](custom-code.md#your-own-error-shape).
- New: `cadmus::acting_user()` tells save hooks and actions who made the change, and
  `cadmus::act_as` sets it in your own routes; see
  [Who made the change](models.md#who-made-the-change).
- New: `ModelOptions::read_only()` and `ModelOptions::locked_when(...)` keep models and rows
  from being changed by anyone, superusers included; see
  [Read-only models and locked rows](models.md#read-only-models-and-locked-rows).
- New: imported PBKDF2 password hashes are accepted and replaced by Argon2 at the next
  login; see [Imported passwords](accounts.md#imported-passwords). `UserStore` has a new method
  with a default, `set_password_hash`.
- New: `database.table_prefix` (or `App::table_prefix`) renames the built-in tables for a
  database that already has an `auth_user` or `auth_group`; see
  [A database with tables of its own](databases.md#a-database-with-tables-of-its-own).
- New: `ModelOptions::check` and `ModelOptions::unique_where` keep rules in the database as
  check constraints and partial unique indexes, written by `makemigrations`; see
  [Rules the database keeps](models.md#rules-the-database-keeps). Migrations have
  `add_check`, `drop_check`, `Table::check` and `Index::condition`.
- New: `ModelOptions::api(false)` keeps a model out of the REST API, and
  `api.browser_redirect: false` (or `App::browser_redirect(false)`) stops sending browsers
  that open an API address to the home page. `ApiSettings` has a new field.
- New: `App::path_timeout` and `App::path_compression` set the time limit and compression
  per path prefix; see [Limits per path](deploying.md#limits-per-path).
- New: `App::rate_limit_by` counts requests against keys of your own, with allowances of
  their own; `App::rate_limit_headers` renames the `RateLimit-*` headers; and
  `App::rate_limit_store_down` says what happens while the store fails; see
  [Rate limits](rate-limits.md#callers-of-your-own).
- New: `App::authenticate_with` checks credentials of your own before the built-in ones,
  with `CurrentUser::data` for what it looked up; see
  [Credentials of your own](custom-code.md#credentials-of-your-own).
- New: `App::command` adds management commands of your own; see
  [Commands of your own](commands.md#commands-of-your-own). `App::run_from` runs a command
  from given arguments.
- New: request ids (`X-Request-Id`, on every log line, `cadmus::RequestId` for handlers)
  and `LOG_FORMAT=json`; see [Logging](custom-code.md#logging).
- New: `inspectdb` writes models for the tables of an existing database; see
  [Taking over an existing database](migrations.md#taking-over-an-existing-database).
- **Connections have limits:** a new connection has 30 seconds to send its first request's
  headers (`server.header_timeout`), one kept open between requests is closed after 620
  idle seconds (`server.idle_timeout`), and at most 1000 are open at once
  (`server.max_connections`); see [Deploying](deploying.md). Behind a load balancer, keep
  `idle_timeout` longer than the balancer's own. `ServerSettings` has new fields.
- **Shutting down waits at most 25 seconds** for requests in progress
  (`server.shutdown_timeout`; `None` waits for as long as they take, as before).
- **Behind more than one proxy** (a CDN, then a load balancer), set
  `server.client_ip_proxies` (or `AuthConfig::client_ip_proxies`) to how many there are, or
  every client is counted as your CDN; see
  [Login attempt limits](two-factor.md#login-attempt-limits).
- **IPv6 clients are counted by their /64 network** by the login and rate limits. A
  `RateLimitStore` of your own sees keys such as `ip:2001:db8::/64` for them.
- **A login link for an account with two-factor login is used up when its button is
  pressed**, before the code; see [E-mail](email.md).
- **A password check that waits more than 10 seconds for its turn answers `503`** (`busy`):
  at most as many run at once as the machine has processors.
- Fixed: login links, sign-up links, password reset links and invitations each work once,
  even when sent many times at once; a sign-up link could be used again for 15 minutes.
- Fixed: tokens in paths, such as those of password reset links, are no longer written to
  the log.
- Fixed: another site's page could send a login form here and log the visitor in to an
  account of its own. The login forms now refuse forms from other sites (`Sec-Fetch-Site`,
  or `Origin` in older browsers): a login form of your own on another subdomain, posting to
  the admin, stops working.
- Fixed: with a `UserStore` of your own that does not override `accept_totp_step`, a
  two-factor code could be used again until it expired. Cadmus now remembers used codes
  itself, in memory, for each server process.
- Fixed: logging out of the admin left a copy of the cookie working until it expired. Its
  token is now refused by the server process that handled the logout.
- Fixed: completing a resumable upload a second time (a client asking again, or two at once)
  could delete the file's bytes; cut-off uploads to S3, Azure and Google Cloud no longer
  leave their parts behind; and files of admin forms cut off before saving are removed.
- **Resumable uploads expire** a day after they last change (`uploads.expire_after`), and a
  finished one is kept until then, answering `GET /api/uploads/{id}` with
  `"complete": true` and its file rather than `404`. Run `migrate`: it adds two columns to
  `storage_upload` (migration `uploads.0002_upload_expiry`). `UploadSettings` and
  `cadmus::session::Model` have new fields.

## 0.2.2

Security fixes. Nothing to change in the code, but three behaviours change:

- **Superusers are no longer linked by e-mail address** when they log in through Google,
  GitHub or another site for the first time; the login is refused with `403`
  (`no_account` in the API). Sites already linked keep working. To let a superuser log in
  through a site, remove superuser status, log in through the site once, then give it back
  (see [Who gets in](login-methods.md#who-gets-in)).
- **A new password deletes the account's API keys**, whoever sets it: its owner, a superuser
  on the account's page, `changepassword` or a reset link. Programs using those keys need
  new ones. Refresh tokens already ended with a password change.
- **The login limiter keeps lockouts when its memory fills up.** With more than 100,000
  usernames and addresses tracked, it forgets the oldest ones that are not locked out; if
  only lockouts are left, people not tracked yet are refused until the first lock runs out.
  0.2.1 forgot every lockout instead.

Errors from login providers are no longer logged with the provider's whole answer, which can
hold tokens or personal data.

## 0.2.1

Nothing to change in a project. `POST /api/auth/<name>` and `/api/auth/link` now answer
`404` when the login method's feature is not built in (0.2.0 answered `405`), the same as
for a method that is not listed. The documentation is corrected: a GitHub OAuth app takes
several callback URLs, so one app serves the admin and your own app.

## From 0.1 to 0.2

0.2 lets the users of your own apps log in through the REST API with every login method
(see [Logins for apps](app-logins.md)), limits request rates, and builds in only the parts of
Cadmus a project uses.

To upgrade:

1. In `Cargo.toml`, change the version to `0.2` and name the features the project uses.
   Only `sqlite` is on by default now; database drivers, login methods other than passwords,
   SMTP and cloud storage are features:

   ```toml
   cadmus = { version = "0.2", default-features = false, features = ["postgres", "google", "magic-link", "smtp", "s3"] }
   ```

   | You use | Feature |
   |---|---|
   | a PostgreSQL, MySQL/MariaDB or SQLite `DATABASE_URL` | `postgres`, `mysql`, `sqlite` |
   | `AuthMethod::Google`, `Microsoft`, `GitHub`, `Facebook`, `Oidc` | `google`, `microsoft`, `github`, `facebook`, `oidc` |
   | `AuthMethod::MagicLink` | `magic-link` |
   | `mail.url` (or `SmtpMailer` in your code) | `smtp` |
   | an `s3://`, `az://` or `gs://` storage URL | `s3`, `azure`, `gcs` (as before) |

   A feature left out stops the server at startup with the line to add, so `cargo run --
   check` tells you what is missing. `cadmus add <feature>` edits the line for you.
2. Run `cargo run -- migrate`: it adds the `auth_refresh_token` table
   (`auth.0003_refresh_tokens`).

Check these:

- **Accounts that are not staff can now log in through the API.** Staff now only decides
  who may use the admin. If you unticked **Staff** to lock someone out, untick **Active**
  instead before upgrading.
- **Password logins return a refresh token** next to `access_token`. Clients that ignore it
  keep working.
- **Two-factor accounts that log in without a code** get `401` with code `totp_required` and
  a `challenge` (it was a plain `unauthorized`). With `totp_required` on, an account without
  a key gets `403` `totp_setup_required` once its password is right.
- **`OAuthClient` has a new field, `audiences`.** Code that builds it with
  `OAuthClient { client_id, client_secret }` must use `OAuthClient::new(...)` (or add
  `audiences: Vec::new()`).
- **OIDC provider names** cannot be `token`, `totp`, `refresh`, `logout`, `me`, `link` or
  `register`, which the API now uses under `/api/auth/`.
- **Requests are now rate limited**: 120 a minute per address for visitors, 600 a minute per
  account or API key, answered with `429` beyond that. Programs that call the API harder,
  or a site behind a proxy without `server.client_ip_header`, need higher limits or
  `rate_limit: RateLimitSettings { enabled: false, ..Default::default() }` (see
  [Rate limits](rate-limits.md)). Code that builds `Settings { ... }` without
  `..Default::default()` must add `rate_limit`.
- **Deactivating an account deletes its API keys and refresh tokens**, so reactivating it
  does not bring them back; make new keys after reactivating.
- **A file that a record still names cannot be deleted** (`DELETE /api/files/{id}` answers
  `409`): clear the field first.
- **A resumable upload can only be continued, inspected or cancelled by the account that
  started it.**
- **An S3 endpoint given as `http://`** (MinIO, SeaweedFS, LocalStack) now works without
  `AWS_ALLOW_HTTP=true`.
- **`check` and `serve` warn when `auth.signup_groups` names a group that does not exist.**
- The API documentation lists the new login endpoints. A front end on another origin needs
  it in `server.cors_origins`, as before; `X-API-Key` is now allowed across origins.
- `POST /api/auth/token` still returns `token` next to `access_token`, but it is deprecated:
  read `access_token`.
