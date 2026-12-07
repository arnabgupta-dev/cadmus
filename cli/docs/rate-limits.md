---
title: Rate limits
section: Guides
order: 155
summary: How many requests each caller may make, per route, per model and for your own routes, and sharing the counters between instances.
---

Every request to the REST API and to your own routes counts against the caller's
allowance. Over it, the answer is `429 Too Many Requests` with a `Retry-After` header (JSON
under the API: `{"error": {"code": "rate_limited", ...}}`). This is on by default.

## Who counts as one caller

| Caller | Default allowance |
|---|---|
| An account that is logged in (a token, or the admin's cookie) | 600 requests a minute |
| An API key | 600 requests a minute, separate from its account's logins |
| Anyone else, by client address | 120 requests a minute |

A token or key that is not valid counts as no credential, so made-up tokens cannot get
around the address limit. IPv6 addresses count by their /64 network: one home, phone or
server is usually given a whole one, and could otherwise take a new address, and a new
allowance, for every request. `request.address` in the function below is still the exact
address. The allowance can be used all at once and refills evenly: with
120 a minute, a caller that used it up gets one more request every half second.

Every counted response says where the caller stands:

```text
RateLimit-Limit: 120
RateLimit-Remaining: 117
RateLimit-Reset: 2
```

`RateLimit-Reset` is the seconds until the whole allowance is back. Browsers on other origins
can read these headers (see `server.cors_origins`). For clients that expect other names, such
as `X-RateLimit-Limit`, rename them in `main.rs`:
`app.rate_limit_headers("X-RateLimit-Limit", "X-RateLimit-Remaining", "X-RateLimit-Reset")?`.

### Callers of your own

If your app has callers Cadmus does not know, such as API keys of its own, tell it whom each
request counts against with `rate_limit_by`. Return a `RateKey` to count the request under
that key, with an allowance of its own if you like, or `None` to count it as usual:

```rust
use cadmus::{Rate, RateKey};

app.rate_limit_by(move |request| {
    let plans = plans.clone(); // your own lookup, with a cache
    async move {
        let key = request.headers.get("x-api-key")?.to_str().ok()?.to_owned();
        let customer = plans.customer_of(&key).await?;
        // Every key of a customer shares the allowance of its plan.
        Some(RateKey::new(format!("customer:{}", customer.id)).rate(customer.plan.rate))
    }
})
```

The function sees the method, path, headers and client address (`request.address`), and runs
for every counted request, so keep it quick. Path rules and model limits still come first.

**Behind a reverse proxy**, every request seems to come from the proxy, so all visitors
share one allowance. Set `server.client_ip_header` (e.g. `X-Forwarded-For`), and behind
more than one proxy of yours `server.client_ip_proxies`, as for
[login attempt limits](two-factor.md#login-attempt-limits).

## Changing the limits

In `src/settings.rs`:

```rust
rate_limit: RateLimitSettings {
    anonymous: env_or("RATE_LIMIT_ANONYMOUS", Rate::per_minute(120))?,
    logged_in: env_or("RATE_LIMIT_LOGGED_IN", Rate::per_minute(600))?,
    // Admin pages are not limited for staff who logged in unless you set this:
    admin: Some(Rate::per_minute(300)),
    rules: vec![
        // Stricter for placing orders, more generous for search.
        RateRule::new("/api/orders", Rate::per_minute(10)).methods(["POST"]),
        RateRule::new("/api/search", Rate::per_minute(1200)),
    ],
    ..Default::default()
},
```

- Rates are `Rate::per_second(n)`, `per_minute`, `per_hour`, `per_day`, or
  `Rate::new(n, Duration::from_secs(...))`. From the environment they are written `120/min`,
  `10/s`, `5000/hour`, `20000/day` or `10/5min`.
- A rule covers the paths starting with its path (`/api/orders` and `/api/orders/12`, not
  `/api/orders-archive`), for all methods unless `.methods(...)` says. The first rule that
  matches is used, instead of the defaults, with its own counter, for every caller alike.
- `enabled: false` turns request limits off. Login attempts keep their own, stricter limit
  (`auth.login_max_attempts`).

### For one model

A model's REST API endpoints can have their own limit, in `src/models/mod.rs`:

```rust
.model::<report::Entity>(ModelOptions::new().rate_limit(Rate::per_minute(20)))
```

### For your own routes

Your routes count against the app-wide allowance like everything else. To give one a limit
of its own on top of that, add the `RateLimit` layer in `src/routes.rs`:

```rust
use cadmus::{Rate, RateLimit};

Router::new()
    .route("/sms/send", post(send_code))
    .layer(RateLimit::new("sms", Rate::per_minute(5)))
```

Each name has its own counters, per caller. The response's headers then describe this
limit.

## Not counted

- Browsers' cross-origin preflight requests (`OPTIONS`).
- The admin's pages for staff who logged in, unless `admin` is set. Callers who have not
  logged in, on the login page for instance, have the allowance of anyone else (120 a
  minute by default).
- Requests whose address is unknown: a router you serve yourself without connection
  information, with no `client_ip_header`.

## More than one limit

**An allowance per address, before anything else.** `rate_limit_per_address` makes every
request count against its client address's allowance first, before any token or API key is
looked at, so a flood from one address is refused before it costs a key lookup, your
`rate_limit_by` function or a database query. The caller's own allowance still applies
after it:

```rust
app.rate_limit_per_address(Rate::per_minute(300))
```

It does not apply to the admin's pages, which have limits of their own, nor to requests
whose address is unknown.

**More keys from your function.** A `RateKey` can name more allowances the request counts
against with `also`, such as each API key's own on top of its customer's plan:

```rust
Some(
    RateKey::new(format!("customer:{}", customer.id))
        .rate(customer.plan.rate)
        .also(format!("key:{}", key.id), Rate::per_minute(60)),
)
```

The request is refused if any of them is used up. They are counted in order (the address,
then the caller's allowance, then each `also`), and a request refused by one still counts
against those before it.

## Requests in flight

Besides how many requests a caller makes in a period, `rate_limit_by` can limit how many it
has in flight at once, such as the concurrent calls a customer's plan allows:

```rust
Some(
    RateKey::new(format!("customer:{}", customer.id))
        .rate(customer.plan.rate)
        .concurrent(customer.plan.max_concurrent_calls),
)
```

One more than that is answered `429` with `Retry-After: 1` and the code
`too_many_concurrent_requests`. A request holds its place until its answer has been sent in
full (a streamed answer, such as server-sent events, until it ends) or its client went
away. With several instances, keep the counts in Redis (below) so that they count together.

## Several instances

Counters live in each server process's memory: with several instances behind a load
balancer, each counts on its own (a caller gets the allowance once per instance), and a
restart clears them. To count together, keep them in Redis (or Valkey) with the `redis`
feature (`cadmus add redis`), in `src/main.rs`:

```rust
use std::time::Duration;
use cadmus::{RedisLoginStore, RedisRateLimitStore, StoreDown};

let app = App::from_settings(settings::settings()?)
    .await?
    .rate_limit_store(RedisRateLimitStore::new(&env("REDIS_URL")?, Duration::from_secs(1))?)
    // Login attempts too (see Login attempt limits).
    .login_attempt_store(RedisLoginStore::new(&env("REDIS_URL")?, Duration::from_secs(1))?);
```

Allowances behave exactly as in memory, and requests in flight are counted there too. Time
is the Redis server's, so instances whose clocks differ still agree. Keys start with
`cadmus:rate:` (`.prefix(..)` changes it, to share one Redis between apps). A place held by
a request in flight is renewed while it is answered, and an instance that stops without
giving its places back has them freed within 30 seconds.

If the store fails or does not answer within the timeout, the request is let through and
the error logged, so an unreachable Redis does not take the site down.
`app.rate_limit_store_down(StoreDown::Memory)` counts in each instance's memory meanwhile
instead, and `StoreDown::Refuse` refuses requests with `429` until the store answers again.

Another shared store can hold the counters by implementing `RateLimitStore`: `hit` counts a
request against a rate, and `enter`, `renew` and `leave` (optional) count requests in
flight. A store without them is treated as down for callers with a `concurrent` limit.

## Related

- [Login attempt limits](two-factor.md#login-attempt-limits).
- [Settings](settings.md).
- [Deploying](deploying.md).
