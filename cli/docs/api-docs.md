---
title: API documentation
section: Guides
order: 170
summary: The interactive documentation every project serves at /api/docs, protecting it, adding your own routes, Scalar, several documents and documents made from data.
---

Every project documents its own API:

| Address | What it is |
|---|---|
| `/api/docs` | Swagger UI: browse the endpoints and try them out |
| `/api/redoc` | ReDoc: the same, as a reference page |
| `/api/openapi.json` | the OpenAPI 3.0 description, for generating client code |

It is generated from the models: every endpoint, the fields returned, the fields that may be
sent and which are required, the permission each needs, and file uploads when they are on.
Hidden fields never appear, and read-only fields appear only in what is returned.

## Trying requests

In Swagger UI, press **Authorize** and log in with a username and password, or paste an API
key under `apiKey`. Accounts with two-factor login can paste a token from
`POST /api/auth/token` under `bearer`.

## Protecting it

The documentation is public by default; it shows model and field names, never data. To ask
for a username and password first (the browser's own prompt), set both, with the password in
`.env`:

```rust
docs: DocsSettings {
    username: Some("docs".into()),
    password: Some(env("DOCS_PASSWORD")?),
    ..Default::default()
},
```

These only open the documentation; they are not an account. Guesses are limited like
logins. `enabled: false` removes the documentation entirely.

## Generating clients

```sh
cargo run -- openapi > openapi.json
```

writes the description without starting the server, for client generators such as
`openapi-generator` or `openapi-typescript`.

## Your own routes

Routes added with `App::api_routes` are documented from their handlers' arguments and return
types; see [In the API documentation](custom-code.md#in-the-api-documentation). Those added
with `App::routes` are not; add them to the description by hand:

```rust
App::from_settings(settings::settings()?)
    .await?
    .docs(DocsConfig::new().extend(|doc| {
        doc["paths"]["/health"] = serde_json::json!({
            "get": { "summary": "Health check", "security": [], "responses": { "200": { "description": "ok" } } }
        });
    }))
```

## Scalar

`/api/docs` can show Scalar's API reference instead of Swagger UI:

```rust
app.docs_with(|docs| docs.viewer(DocsViewer::Scalar))
```

(or `DOCS_VIEWER=scalar` with `DocsConfig::from_env`). ReDoc stays at `/api/redoc`. None of
Scalar's hosted services are used: requests tried from the page go straight to your API,
never through Scalar's proxy, and there is no toolbar, link to its online client or AI chat.
The script is a pinned version on jsDelivr, checked against its digest;
`.scalar_js(url)` (`DOCS_SCALAR_JS_URL`) loads it from elsewhere.

## More than one document

An app with two audiences, such as a public API and the API of its own console, can document
them apart, each with its own pages, title and password. Name the paths each covers:

```rust
app.docs_with(|docs| docs.paths(["/api/v1"]))
    .docs_at(
        "/console/v1",
        DocsConfig::new()
            .title("Console API")
            .paths(["/console/v1"])
            .protect("console", env("CONSOLE_DOCS_PASSWORD")?),
    )
```

The console's document is then at `/console/v1/docs`, `/console/v1/redoc` and
`/console/v1/openapi.json`. A prefix covers whole segments: `/api/v1` covers `/api/v1/orders`,
not `/api/v10`.

## A document made from data

When part of the API is described by data, such as a catalogue kept in the database, build
that part when the document is asked for, rather than once at start-up:

```rust
let docs = DocsConfig::new()
    .rebuild(move |mut document| {
        let db = db.clone();
        async move {
            for product in catalogue::all(&db).await? {
                document["paths"][format!("/api/v1/{}", product.slug)] = product.operations();
            }
            Ok(document)
        }
    })
    .rebuild_every(Duration::from_secs(300));
let refresh = docs.refresher();
let app = app.docs(docs);
// Later, after the catalogue changed:
refresh.refresh();
```

The function is given the document as generated, and runs at the first request for it. What
it returns is kept until `rebuild_every` has passed, if set, or until `refresh()` is called
(on that server; the others follow when their time is up). Requests that arrive while it runs
wait for it rather than running it again. If it fails, the error is logged and the last
document is served.

## Other settings

- `docs.title`, `docs.version` and `docs.description` (Markdown) set the heading.
- The viewers load from a CDN (jsDelivr, pinned versions), so the two pages need internet
  access in the browser. To host them yourself, set `docs.swagger_js_url`,
  `docs.swagger_css_url` and `docs.redoc_js_url`. `openapi.json` needs nothing external.
