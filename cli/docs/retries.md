---
title: Retries
section: Guides
order: 166
summary: Trying again when another service or the database fails for a moment, with waits that grow, a time limit, and Retry-After honoured.
---

Calls to other services fail now and then: a payment provider answers `503`, a connection
drops, a rate limit says to come back in ten seconds. `cadmus::Retry` runs the call again,
waiting longer each time, until it works or the attempts or time run out.

```rust
use std::time::Duration;
use cadmus::Retry;

let retry = Retry::new()
    .attempts(5)                                                  // in all, the first included
    .wait(Duration::from_millis(200), Duration::from_secs(5))     // 200 ms, 400 ms, ... at most 5 s
    .within(Duration::from_secs(20));                             // and never past 20 s

let rates = retry.run(|| fetch_rates(&client)).await?;
```

Build one per service and reuse it: it is cheap to clone. Its defaults are 3 attempts,
200 ms before the second, twice as long before each next one up to 10 seconds.

- **Waits** double up to the longest (`wait(first, max)`), or stay the same (`fixed`). Each
  is shortened at random by up to half, so that callers that failed together do not all
  come back at the same instant; `no_jitter()` turns that off.
- **The time limit** (`within`) counts from the first attempt: no attempt starts after it,
  and a wait that would reach past it ends the trying instead.
- **Each failed attempt** that will be tried again is logged as a warning, with its number,
  the wait and the error. `on_retry(|event| ...)` replaces that with your own: log it your
  way, or count it in a metric.
- The operation is a closure returning a future, called once per attempt; its error type
  only needs to implement `Display`.

## Deciding per error

`run` tries again after any error. Some errors will not go away (a declined card, a `404`),
and some services say when to come back. `run_if` asks a function after each error:

```rust
use cadmus::{Retry, Verdict};

let charge = retry
    .run_if(
        || provider.charge(&order),
        |error: &ProviderError| match error {
            ProviderError::Http { status, retry_after } => {
                Verdict::http(*status, retry_after.as_deref())
            }
            ProviderError::Timeout => Verdict::Retry,
            ProviderError::Declined => Verdict::Stop,
        },
    )
    .await?;
```

`Verdict::Retry` waits as usual, `Verdict::RetryAfter(duration)` waits as long as the service
asked (kept within the longest wait), and `Verdict::Stop` gives up at once with that error.
`Verdict::http(status, retry_after)` is the usual answer for an HTTP reply: try again on
`408`, `425`, `429`, `500`, `502`, `503` and `504`, after the `Retry-After` header if there
is one (in seconds or as a date), and give up on anything else.

Make the call safe to repeat: an attempt that timed out may still have gone through.
Services that take an idempotency key (Stripe's `Idempotency-Key`, for one) should get the
same key on every attempt.

## Routes that fail for a moment

A route can fail because the database did: PostgreSQL and MySQL stop one of two
transactions caught in a deadlock, PostgreSQL stops a transaction that ran into a
concurrent update at the serializable level, SQLite says the database is busy, a
connection drops. Trying the request again usually works. Ask for it per route:

```rust
use cadmus::Retry;
use cadmus::routing::{ApiRoutes, get, put};

let routes = ApiRoutes::new()
    .route("/accounts/{id}/balance", get(balance).retry(Retry::new()))
    .route("/transfers/{id}", put(save_transfer).retry(Retry::new().attempts(5)));
```

For routes added with `App::routes`, use the layer:

```rust
use cadmus::retry::{Retry, RetryLayer};

let routes = Router::new().route(
    "/transfers",
    post(create_transfer).layer(RetryLayer::new(Retry::new()).any_method()),
);
```

- A route is tried again when it answers with such an error: one that
  `AdminError::is_transient` says yes to, as `?` on a failed database call does in a handler
  returning `ApiResult`. Other errors are answered at once.
- Only `GET`, `HEAD`, `OPTIONS`, `PUT` and `DELETE` are retried, as repeating them does no
  harm. `RetryLayer::any_method()` adds `POST` and `PATCH`: only for handlers that make
  their changes in one transaction, so that a failed attempt left nothing behind.
- The request body is kept to send again, up to 1 MiB (`RetryLayer::max_body`); larger
  requests are not retried.
- When the attempts or the time run out, the last failure is the answer.

`AdminError::is_transient` is there for your own code too, such as a job that tries a
transaction again.
