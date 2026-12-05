---
title: Limitations
section: Reference
order: 220
summary: What Cadmus does not do yet, so you know before you build.
---

Cadmus is young. These are the gaps known today, in the version these pages describe.

## Accounts and logins

- No passkeys yet.
- API keys cannot be limited to some models (only read-only).
- An account is linked to another site by e-mail address only (there is no "connect"
  button), and its e-mail address cannot be changed through the API.
- Per-record rules beyond one owner per row are code of your own, in a policy
  ([Rules of your own](accounts.md#rules-of-your-own-a-policy)); there is no screen for
  sharing rules.
- Login attempt limits and request rate limits are per server process unless you give them
  a shared store ([Two-factor](two-factor.md#several-copies-of-the-server),
  [Rate limits](rate-limits.md#several-instances)).
- Superusers manage accounts and groups in the admin only; through the API, people manage
  only their own account (`/api/auth/me`).
- Logging out of the admin ends its token in the server process that handled it only, until
  it restarts; elsewhere a copied token works until it expires (an hour by default). Logging
  out of an app (`/api/auth/logout`) does not end its access token before it expires.
  Changing the password ends them all.
- With a `UserStore` of your own, each two-factor code works once per server process, unless
  the store overrides `accept_totp_step` to remember used codes for all of them.
- Refresh tokens and e-mailed links for apps need the built-in accounts, not a custom
  `UserStore`.
- Facebook logins from apps need the `code`: Facebook's mobile SDK access tokens are not
  accepted.
- Google, GitHub and Keycloak (OpenID Connect) logins have been tested against the real
  services; Microsoft and Facebook against local stand-ins that follow their documented
  behaviour, not the live services.

## Admin

- No page listing all uploaded files, and a replaced file is not deleted.
- Search boxes for long lists of related records need JavaScript; without it, forms take
  ids. A search box shows the first 20 matches.
- Inlines show the first 50 rows; rich text and file fields are left out of them, and they
  are saved row by row rather than all or nothing (see
  [Relations](relations.md#editing-them-on-the-records-page-inlines)).
- Images in rich text are linked by address; they cannot be uploaded from the editor.
- Pages of your own are made of the blocks Cadmus offers (and HTML of your own); there is no
  template of your own for them. Charts are bars and lines only.

## Models and migrations

- Single-column primary keys only.
- Binary fields are read-only in the admin and the API.
- On SQLite, decimals are stored as floating-point numbers, exact to about 15 digits; use
  PostgreSQL or MySQL for larger exact amounts.
- Migrations do not handle database enums, or changing a primary key.
- `dump` and `load` copy the project's models, not the built-in accounts and groups;
  binary columns cannot be copied. A model pointing to itself loads in any order, but two
  models pointing to each other may be refused by a database that checks foreign keys.

## Jobs

- Jobs run every so often (`Job::every`); there are no calendar schedules such as "at 03:00
  on weekdays" yet. A daily job runs a day after its last run started.
- Tasks are stored in the app's database and looked for every second: fine for thousands
  an hour, not a replacement for a message broker at very high volume.
- A failed run is not retried before the job's next time.

## Audit log

- Changes made with SeaORM directly, or through a `Resource` of your own, are recorded only if
  your code calls `cadmus::audit::record`.
- Entries are kept until you delete them; there is no setting to keep them for so long.
- Logging out of the admin is recorded only when the logout page is used, not when a login
  simply expires.

## Uploads

- Completing a resumable upload copies the pieces once inside the storage (no direct-to-S3
  multipart yet). Abandoned uploads are removed once they expire (a day by default).
- S3, Azure and Google Cloud Storage have been tested against local stand-ins (SeaweedFS,
  Azurite, fake-gcs-server), not the real services.

## Server and documentation

- Admin pages are not compressed (on purpose; see [Deploying](deploying.md#compression)).
- Routes added with `App::routes` (rather than `App::api_routes`) are not added to the API
  documentation automatically.
- The API documentation viewers load from a CDN rather than being bundled (checked against
  the digests of their pinned versions), unless you host them yourself.
- The cache does not forget kept answers when records change: they last until they expire,
  or until your code calls `cache.delete`. When many requests miss the same key at once,
  each works the value out.
- Routes retried with `.retry(..)` are tried again only on database failures of the
  moment, not on errors of your own; use `cadmus::Retry` inside the handler for those.

Found something else, or need one of these? Open an issue on
[GitHub](https://github.com/arnabgupta-dev/cadmus/issues).
