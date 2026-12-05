---
title: Caching
section: Guides
order: 157
summary: Keeping values and whole answers for a while, in memory or in Redis shared by every copy of the server, without the site depending on it.
---

Some answers are slow to work out and change rarely: a report over a large table, prices
fetched from another service. `cadmus::Cache` keeps them for a while, in this process's
memory or in Redis.

## In a handler

Take `Cache` as an argument, in routes given to `App::routes` or `App::api_routes`:

```rust
use std::time::Duration;
use cadmus::{ApiResult, Cache};

async fn sales(cache: Cache, State(db): State<DatabaseConnection>) -> ApiResult<Json<Sales>> {
    let sales = cache
        .get_or_set("sales:month", Duration::from_secs(300), || reports::sales(&db))
        .await?;
    Ok(Json(sales))
}
```

`get_or_set` returns the value kept under the key; when there is none, it runs the closure,
keeps what it returns for the time given and returns it. If the closure fails, its error is
returned and nothing is kept. Values are any type that serde can write and read; they are
kept as JSON.

To keep and read values yourself: `cache.set(key, &value, ttl)`, `cache.get::<T>(key)`
(`None` when there is nothing, it expired, or it does not read as a `T`) and
`cache.delete(key)`, after a change that makes a value wrong. Jobs, tasks and commands
reach the same cache through `app.cache()`.

## Whole answers of a route

A `GET` route whose answer is the same for a while can be kept as a whole:

```rust
use cadmus::routing::{ApiRoutes, get};

let routes = ApiRoutes::new()
    .route("/api/prices", get(prices).cached(Duration::from_secs(60)));
```

For routes added with `App::routes`, use the layer:
`get(prices).layer(cadmus::cache::CacheLayer::new(Duration::from_secs(60)))`.

- Answers are kept per address (host, path and query) and per caller. Who sent the request
  is checked before the cache is looked at: each account has entries of its own, which
  change when its permissions do, and a token that was logged out, a revoked API key or an
  account that may no longer log in is answered as nobody. Credentials (`Authorization`,
  `X-API-Key`, cookies) count too, so each login has its own entries. A request without
  any checks no login and is answered from the entry of everyone without them.
- `Accept` and `Accept-Language` count, and so do the headers an answer names in `Vary`
  (`Vary: X-Tenant` keeps the answers for each tenant apart). An answer with `Vary: *` is not
  kept.
- Only `200` answers are kept, of at most 1 MiB and of known length, without a
  `Set-Cookie` and not marked `Cache-Control: no-store`. Anything else is answered as usual.
- Routes whose answer depends on more than the caller, the address and those headers (the
  time of day, a cookie of your own) are better served by `get_or_set` in the handler.

### Public routes

A route whose answer is the same for everyone, logged in or not, need not check anyone:

```rust
let routes = ApiRoutes::new()
    .route("/api/prices", get(prices).cached_public(Duration::from_secs(60)));
```

(`CacheLayer::public(ttl)` for routes added with `App::routes`.) Credentials are not looked
at, no login is checked, and everyone is answered from the same entry. Answers marked
`Cache-Control: private` are not kept. If the handler takes `CurrentUser` after all, its
answers are not kept either, and a warning says the route should be cached per caller.

## Where values are kept

By default, in this process's memory: quick, but each copy of the server keeps its own and
a restart clears them. At most 10,000 values are kept, taking at most 64 MiB together;
beyond that, those closest to expiring go first. To change either:
`app.cache_store(MemoryCache::new(50_000).max_bytes(256 * 1024 * 1024), "cadmus:")`.

To share them between copies, keep them in Redis (or Valkey). Add the `redis` feature
(`cadmus add redis`) and set the address:

```rust
cache: CacheSettings {
    url: env_opt("CACHE_URL"),       // redis://localhost:6379/0, rediss://user:password@host:6380
    prefix: "shop:".into(),          // before every key (default "cadmus:")
},
```

`rediss://` connects over TLS. The prefix lets several apps share one server. A
`CacheStore` of your own (Memcached, a database table) goes in with
`App::cache_store(store, prefix)`.

## When the store fails

The cache never takes the site down. When Redis cannot be reached, each command gives up
after a second, the failure is logged as a warning and treated as a miss: values are worked
out as if nothing had been kept, and answers are sent without being kept. The connection is
made again in the background, waiting longer between tries, up to 30 seconds.
