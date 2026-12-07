---
title: Signing in as another account
section: Guides
order: 85
summary: Let support staff see and do what an account would, with its permissions, for a limited time, recorded in the audit log under both names and stoppable at once.
---

Support staff often need to see what a customer sees. With impersonation on, a member of
staff can sign in as another account: the requests they then make have that account's
permissions, and the audit log records each change under both names. It is off unless you
turn it on, and needs the built-in accounts. In `src/main.rs`:

```rust
use cadmus::Impersonation;

let app = App::from_settings(settings::settings()?)
    .await?
    .audit_log()
    .impersonation(Impersonation::new());
```

## Who may sign in as whom

- Staff with the permission **Sign in as other accounts** (under **Accounts** in the
  permission forms of accounts and groups; `auth_user:impersonate_user` in code).
  Superusers have it.
- Nobody can sign in as a superuser, and only superusers can sign in as other staff.
- Nobody can sign in as themselves, or as someone else while signed in as another
  account, and an API key cannot start one.

These rules hold for as long as the sign-in lasts: they are checked again on every request.

## How long it lasts, and how it ends

Each sign-in is a **grant**, stored in the table `auth_impersonation`, whose id the token
carries. Every request made with the token reads the grant, so a sign-in stops working at
once, on every server, when any of these happens:

- it is ended: by the member of staff (**Back to my account** in the admin, or
  `POST /api/auth/impersonate/end`), by another member of staff who may sign in as others
  (**End** on the account's page, or the same endpoint with its `id`), or by logging out;
- its time is up: an hour by default, `Impersonation::new().lasts(Duration::from_secs(1800))`
  for less (a request can also ask for fewer `minutes`). It is never refreshed or extended;
- the member of staff loses the permission or can no longer log in, or the account becomes
  staff or a superuser so that the rules above refuse it;
- the account's password changes.

While signed in as an account, nobody can change its password, two-factor login or API keys,
or start another sign-in.

## In the admin

On an account's page, superusers see **Sign in as this account**, with a field for the
reason (a support ticket, say), and every sign-in as it that still stands, with **End**.

- **Staff accounts** open in the admin itself, with a banner on every page naming both
  accounts. **Back to my account** ends the sign-in and returns to the superuser's own login.
- **Accounts that are not staff** use your app, not the admin. Give the page of your app
  that takes over:

  ```rust
  .impersonation(Impersonation::new().handoff_url("https://console.example.com/impersonate"))
  ```

  The admin sends the browser there with `#impersonation_code=<code>` in the address. The
  page trades the code, once and within two minutes, for a token:

  ```text
  POST /api/auth/impersonate/code    {"code": "..."}
  ```

  The answer is like the one below. The code is in the part of the address after `#`, which
  browsers never send to servers. Without `handoff_url`, the admin only signs in as staff.

## Through the API

For a support console of your own, a member of staff logged in with a token
(`Authorization: Bearer`) asks for a token of the account:

```text
POST /api/auth/impersonate   {"username": "ann", "reason": "ticket 4711", "minutes": 15}
```

(or `"user_id"` instead of `"username"`). The answer, `201`:

```json
{
  "access_token": "eyJ…",
  "token_type": "Bearer",
  "expires_in": 900,
  "impersonation": {
    "id": "9f2c…",
    "username": "ann",
    "by": "sam",
    "reason": "ticket 4711",
    "started_at": "2026-12-07T10:00:00+00:00",
    "expires_at": "2026-12-07T10:15:00+00:00"
  }
}
```

There is no refresh token. Requests made with `access_token` are ann's;
`GET /api/auth/me` says `"impersonated_by": "sam"`.

| Endpoint | What it does |
|---|---|
| `POST /api/auth/impersonate` | starts a sign-in, as above |
| `POST /api/auth/impersonate/end` | with the sign-in's token: ends it. With a staff token and `{"id"}`: ends that one |
| `GET /api/auth/impersonations` | the sign-ins that still stand, for staff who may sign in as others |
| `POST /api/auth/impersonate/code` | trades a code from the admin for a token (see above) |

The tokens of sign-ins are signed differently from ordinary logins, so a server of an older
version refuses them rather than taking them for ordinary logins.

## In the audit log

With the [audit log](audit-log.md) on:

- each start and end is an entry on the account's logins (`impersonation_started`, with
  the reason and the end time, and `impersonation_ended`), made by the member of staff;
- each change made while signed in names the account and the member of staff: **sam,
  signed in as ann** in the admin's pages, and `"impersonator": "sam"` in
  `GET /api/<model>/{id}/history`. Filtering the log by sam's name includes these changes.

Your own code sees the member of staff too: `CurrentUser::impersonator()` in your routes and
`acting_user()` (`Actor::impersonator`) in model hooks, for a `changed_by` column of your
own, say.

## Related

- [Accounts and permissions](accounts.md).
- [Logins for apps](app-logins.md).
- [Audit log](audit-log.md).
