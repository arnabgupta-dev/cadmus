---
title: Two-factor login and limits
section: Guides
order: 110
summary: Codes from a phone app, recovery codes, making two-factor compulsory, and limits on login attempts.
---

Two-factor login asks for a code from an app on your phone (Google Authenticator, 1Password,
Aegis, ...) as well as the password, so a stolen password alone is not enough.

## Turning it on

Each person turns it on for themselves: click your name in the admin menu, scan the QR code
with the app, and confirm with a code. From then on, logging in needs the current code: in
the login form, or as `"totp"` in an [API token request](authentication.md).

- Each code works once, so an intercepted code cannot be reused.
- Turning it on needs the password too if the login is more than 15 minutes old; accounts
  without a password log out and in again instead.
- Turning it off asks for a current code from the app, or a recovery code.

## Recovery codes

Turning it on shows ten recovery codes, once. Each logs in a single time in place of a phone
code (anywhere a code is asked for, the API included), for when the phone is lost. The
two-factor page shows how many are left, and makes a new set (replacing the old one) after a
current code from the app. Only a fingerprint of each code is stored.

## Lost phone, no recovery codes

A superuser ticks "Turn it off" on the person's account page, or run:

```sh
cargo run -- totp --username U --disable
```

## Making it compulsory

```rust
auth: AuthSettings {
    totp_required: true,
    ..Default::default()
},
```

Nobody can then log in without it, so set up the first account from the terminal:
`cargo run -- totp --username U` prints the QR code and the recovery codes. People then
cannot turn it off themselves.

## Login attempt limits

To stop password guessing: after 5 failed attempts on one account within 5 minutes, further
attempts on that account are refused (`429 Too Many Requests`, with a `Retry-After` header)
until the 5 minutes are over. A successful login clears the count. One client address gets
four times as many attempts across all accounts; IPv6 addresses count by their /64 network,
which one home or server can take as many addresses from as it likes.

Change the numbers with `auth.login_max_attempts` (`0` turns the limit off) and
`auth.login_lockout`. Other requests have their own limit: see [Rate limits](rate-limits.md).

- **Behind a reverse proxy** (nginx, a load balancer), every request seems to come from the
  proxy. Set `server.client_ip_header` to the header the proxy sets (e.g.
  `X-Forwarded-For`), but only if it always sets it; otherwise clients could pretend to be
  anyone. Each proxy adds the address it was reached from at the end, and the last entry
  is used. Behind more than one proxy of yours, one behind the other (a CDN, then a load
  balancer), set `server.client_ip_proxies` to how many there are: the load balancer adds
  the CDN's address, and the client's is the entry before. The first of them must be the only
  way in: a client reaching a later one directly can write the entries in front itself.
  Entries with a port (`192.0.2.1:4711`), which some proxies write, are understood.
- By default counts are kept in memory, per running copy of the server: several copies each
  count separately, and a restart clears them. With 3 copies behind a load balancer, a
  guesser gets up to 3 times the attempts. To make them count together, see
  [Several copies of the server](#several-copies-of-the-server) below.
- Someone who knows a username can keep that account locked by guessing. That is the usual
  trade-off of per-account limits; shorten `auth.login_lockout` if it becomes a problem.
- Checking a password takes about 19 MiB of memory while it runs, so at most as many are
  checked (or set) at once as the machine has processors; the others wait their turn. A
  flood of logins from many addresses therefore slows logins down rather than running the
  server out of memory. A login that has waited 10 seconds without a turn gets
  `503 Service Unavailable` (`busy`).

### Several copies of the server

Give them a shared place to count, and the limit holds across all of them:

```rust
use cadmus::{DatabaseLoginStore, StoreDown};

let app = App::from_settings(settings::settings()?).await?;
let shared = DatabaseLoginStore::new(app.db().clone());
let app = app
    // Counts in the table `auth_login_attempt` of the app's own database.
    .login_attempt_store(shared)
    // While it cannot be reached: count in memory (the default), or refuse logins.
    .login_attempt_store_down(StoreDown::Memory);
```

With the `redis` feature, `RedisLoginStore::new(&env("REDIS_URL")?, Duration::from_secs(1))?`
keeps them in Redis instead, without a database write for each attempt. Anything else can
hold the counts by implementing `LoginAttemptStore`: three methods, to count an attempt,
forget an account's attempts, and take one back from an address. If the store fails, logins are never let through uncounted unless you choose
`StoreDown::Allow`; with `StoreDown::Refuse`, nobody can log in until it answers again.
