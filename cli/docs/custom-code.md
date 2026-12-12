---
title: Your own code
section: Guides
order: 160
summary: Adding your own routes next to the generated ones, using the database in them, and returning errors the Cadmus way.
---

The admin and the API cover a lot, but most apps need some pages or endpoints of their own.
They go in `src/routes.rs`, as ordinary [axum](https://docs.rs/axum) routes, served next to
the generated ones. For a page inside the admin, in its layout and menu, see
[Pages of your own](admin.md#pages-of-your-own).

## A route

```rust
use axum::Router;
use axum::routing::get;

pub fn router() -> Router {
    Router::new().route("/health", get(|| async { "ok" }))
}
```

## Using the database

Pass the connection to your router. In `src/main.rs`:

```rust
let app = App::from_settings(settings::settings()?).await?.migrations(migrations::all());
let db = app.db().clone();
models::register(app).routes(routes::router(db)).run().await
```

and in `src/routes.rs`:

```rust
use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use cadmus::{AdminError, ApiResult};
use sea_orm::{DatabaseConnection, EntityTrait};

use crate::models::post;

pub fn router(db: DatabaseConnection) -> Router {
    Router::new()
        .route("/posts/{id}/title", get(title))
        .with_state(db)
}

async fn title(State(db): State<DatabaseConnection>, Path(id): Path<i32>) -> ApiResult<Json<String>> {
    let post = post::Entity::find_by_id(id)
        .one(&db)
        .await?
        .ok_or_else(|| AdminError::NotFound("post".into()))?;
    Ok(Json(post.title))
}
```

## Who is calling

Your routes are **public**: nothing checks a login unless you ask for one. Take
`CurrentUser` in a handler and it answers `401` to anyone who is not logged in, and tells
you who sent the rest. Take `Option<CurrentUser>` for a route everyone may use but accounts
see more of.

```rust
use axum::routing::{get, post};
use axum::{Json, Router};
use cadmus::{Action, ApiResult, CurrentUser};

pub fn router() -> Router {
    Router::new()
        .route("/hello", get(|| async { "anyone can see this" }))
        .route("/me", get(me))
        .route("/posts/{id}/publish", post(publish))
}

// Logged in: any account.
async fn me(user: CurrentUser) -> String {
    format!("logged in as {}", user.username())
}

// Logged in, and allowed to change posts.
async fn publish(user: CurrentUser) -> ApiResult<&'static str> {
    user.require("post", Action::Change)?; // 403 if not
    Ok("published")
}
```

| Logged in with | How | Notes |
|---|---|---|
| A login token | `Authorization: Bearer <token>`, from `POST /api/auth/token` | |
| An API key | `Authorization: Bearer cadmus_...` or `X-API-Key` | A read-only key may only make `GET` requests and only view. |
| The admin's session cookie | sent by the browser | Only to paths under the admin (such as `/admin/reports`). Requests that change something must send `user.csrf_token()` back in an `X-CSRF-Token` header. |

`CurrentUser` has `username()`, `is_superuser()`, `access()`, `can(model, action)`,
`require(model, action)`, `has_permission(model, name)` and `require_permission(model, name)`
(for [permissions of your own](accounts.md#permissions-of-your-own)), `require_superuser()`
and `csrf_token()`. Permissions are read again on every request, so a deactivated account
is refused at once.

Being logged in is not the same as being allowed: check permissions with `require` or `can`.
Ownership (`owned_by`) is not applied for you here either: filter on `user.username()` in
your queries.

### Credentials of your own

If your app hands out credentials of its own, such as API keys with a prefix, scopes or
address allowlists, check them with `App::authenticate_with`. It runs before the built-in
login tokens and keys, for the REST API and every route taking `CurrentUser`. Read them from
a header, not a cookie: requests it accepts are treated like API key requests and not asked
for a CSRF token, and a browser sends cookies along with requests that other sites make it
send.

```rust
use cadmus::{Access, Action, AdminError, Authenticated};

app.authenticate_with(move |request| {
    let keys = keys.clone(); // your own lookup
    async move {
        let Some(key) = request.headers.get("x-api-key").and_then(|v| v.to_str().ok()) else {
            return Ok(None); // not ours: the built-in checks decide
        };
        let Some(found) = keys.find(key).await? else {
            return Ok(None);
        };
        if !found.allows(request.address) {
            return Err(AdminError::Forbidden("this key may not be used from here".into()));
        }
        Ok(Some(
            Authenticated::account(found.owner.clone())
                .access(Access::none().grant("note", Action::View)) // optional: scoped
                .data(found), // optional: for the handler
        ))
    }
})
```

The request is then treated like one with an API key of that account: with the account's
permissions, or those given with `access` (the name need not be an account then), and
read-only with `.read_only()`. A handler reads what was attached with
`user.data::<YourKey>()`. To count these keys for rate limits, see
[Callers of your own](rate-limits.md#callers-of-your-own).

## Errors

Every failure in Cadmus is an `AdminError`, shown in the right form for where the request
went:

| Request to | An error looks like |
|---|---|
| `/api/...` | JSON: `{"error": {"code", "message", "field"}}` |
| `/admin/...` | a page in the admin's style (`error.html`, which you can replace) |
| anything else | plain text, or whatever your handler returns |

Unknown addresses, wrong methods (`405`) and crashes in a handler become proper error
responses too. Internal details (SQL, file paths, crash messages) are logged, never sent to
the visitor.

In your own handlers, return `ApiResult<T>` to get JSON errors. Database, storage and I/O
errors convert with `?`, and `AdminError::custom` makes an error with your own status and
code:

```rust
if item.left == 0 {
    return Err(AdminError::custom(StatusCode::CONFLICT, "out_of_stock", "sold out").into());
}
```

axum's extractors (`Json`, `Path`, `Query`) refuse a request they cannot read before your
handler runs, in plain text. Cadmus's own endpoints answer those in JSON; to do the same in
yours, take the extractor's result and convert the refusal:

```rust
use axum::extract::rejection::JsonRejection;

async fn create_order(body: Result<Json<NewOrder>, JsonRejection>) -> ApiResult<Json<Order>> {
    let Json(new) =
        body.map_err(|e| AdminError::custom(e.status(), "invalid_body", e.body_text()))?;
    // ...
}
```

`with_details` adds fields the caller can act on. They are sent next to `error`:

```rust
AdminError::custom(StatusCode::PAYMENT_REQUIRED, "insufficient_credits", "not enough credits")
    .with_details(json!({ "needed": 12, "available": 3 }))
// {"error": {"code": "insufficient_credits", ...}, "needed": 12, "available": 3}
```

### Your own error shape

If your clients expect another shape, such as `{"detail", "code"}`, give `App::error_format`
a function that builds the body. It gets every error about to be sent as JSON: Cadmus's own,
`404` and `405` under the API path, and those of your handlers returning `ApiResult`, inside
the API path or not. Status and headers (`Retry-After`, `Allow`, `WWW-Authenticate`) stay as
they are.

```rust
let app = App::from_settings(settings::settings()?).await?
    .error_format(|error| {
        let mut body = error.details.clone(); // from `with_details`
        body.insert("detail".into(), error.message.into());
        body.insert("code".into(), error.code.into());
        if let Some(field) = error.field {
            body.insert("errors".into(), json!([{ "field": field }]));
        }
        Value::Object(body)
    });
```

The function also sees `error.status` and `error.retry_after`. The two-factor answer of the
login API passes its `challenge` in `error.details`, so keep the details in the body. The API
documentation still describes the built-in shape: change its `Error` schema with
`DocsConfig::extend`.

## Logging

Messages go to the terminal (standard error). `log_level` in the settings, or the
`LOG_LEVEL` variable, sets how much: `error`, `warn`, `info` (default), `debug` (also every
SQL statement) or `trace`. Each request is logged on one line with method, address, status
and duration. If your `main` installs its own `tracing` subscriber before `run()`, that one
is used instead.

`LOG_FORMAT=json` writes each message as one JSON object per line, for log collectors. Every
request gets an id, sent back in `X-Request-Id` and carried by every line logged while the
request is handled (`request_id`), yours included. A caller's own `X-Request-Id` is kept when
it is plain (letters, digits and `-_.:`, up to 128 characters), so one id can follow a request
through several services. Take `cadmus::RequestId` in a handler to pass it on:

```rust
async fn forward(id: RequestId) -> ApiResult<String> {
    let reply = http.get(url).header("x-request-id", id.as_str()).send().await?;
    // ...
}
```

## In the API documentation

Routes added with `App::api_routes` instead of `App::routes` are documented automatically,
next to the generated endpoints: the path and query parameters, the body and the answers are
read from each handler's arguments and return type. Build them with `cadmus::routing`, whose
`get`, `post`, `put`, `patch` and `delete` take the same handlers as axum's:

```rust
use axum::extract::{Path, Query, State};
use axum::Json;
use cadmus::routing::{ApiRoutes, Created, get, post};
use cadmus::{AdminError, ApiResult, CurrentUser};
use schemars::JsonSchema;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};

/// A post, as the app shows it.
#[derive(Serialize, JsonSchema)]
pub struct Summary {
    id: i32,
    /// The first 200 characters.
    excerpt: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct Search {
    /// Words to look for.
    q: String,
    page: Option<u64>,
}

pub fn routes(db: DatabaseConnection) -> ApiRoutes {
    ApiRoutes::new()
        .tag("Posts")
        .route("/posts/search", get(search_posts))
        .route("/posts/{id}/summary", get(post_summary).description("Cached for a minute."))
        .with_state(db)
}

async fn search_posts(State(db): State<DatabaseConnection>, Query(search): Query<Search>) -> ApiResult<Json<Vec<Summary>>> {
    // ...
}

async fn post_summary(user: CurrentUser, State(db): State<DatabaseConnection>, Path(id): Path<i32>) -> ApiResult<Json<Summary>> {
    // ...
}
```

and in `src/main.rs`, `.api_routes(routes::routes(db))`. Add `serde` (with `derive`) and
`schemars = "1"` to `Cargo.toml`.

- **Types** derive `schemars::JsonSchema` next to `Serialize` or `Deserialize`; their doc
  comments, and their fields', become descriptions, and `serde`'s attributes (`rename`,
  `default`, `skip`...) are followed. Each named type is a schema of its own in the
  document; one with the name of a model's schema stops the app at startup, so rename yours
  with `#[schemars(rename = "...")]`.
- **Arguments:** `Path<T>` (a value, a tuple or a struct, matched to the names in the
  path), `Query<T>` (a struct: one parameter per field, required unless it is an `Option`),
  `Json<T>`, `Form<T>`, `Multipart`, `String` and `Bytes` say what the request carries.
  `CurrentUser` makes the route need a login (its `401` is listed), `Option<CurrentUser>`
  takes one if sent, and without either the route is public. `State`, `Extension`,
  `HeaderMap` and the other extractors say nothing.
- **Answers:** `Json<T>` (`200` with `T`), `Created<T>` (`201`), `NoContent` (`204`),
  `String`, `Html`, `Redirect`, and `Result<T, E>` for both sides; `ApiError` (in
  `ApiResult`) adds the `4XX` error answer. A handler returning `impl IntoResponse` cannot be
  read: name the type, or keep that route in `App::routes`.
- **Names:** the summary comes from the function's name (`post_summary` reads "Post
  summary"), and so does the `operationId`; `.summary()`, `.description()`, `.tag()` and
  `.deprecated()` after a method describe it, and `ApiRoutes::tag` lists every route under a
  heading.
- An extractor or a response of your own implements `cadmus::routing::ApiInput` or
  `ApiOutput`; an empty `impl` is enough, and says nothing about it. Its `describe` can add
  parameters, a body or answers.

Routes added with `App::routes` stay out of the documentation; add them by hand with
`DocsConfig::extend` (see [API documentation](api-docs.md#your-own-routes)).
