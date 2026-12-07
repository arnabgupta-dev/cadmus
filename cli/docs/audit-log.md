---
title: Audit log
section: Guides
order: 167
summary: A record of who changed what and when, written with each change, with a History page per record.
---

Turn on the **audit log** and every change gets an entry: who made it, from where, when,
and each changed field's value before and after.

```rust
let app = models::register(app).audit_log();
```

Then run `cargo run -- migrate`: it adds the table the log needs, `audit_entry`.

## What is recorded

- Every row a model adds, changes or deletes through the admin (forms, inline tables, bulk
  actions) or the REST API. An entry names the account, where the change came from (the
  admin, the API with a login token, or the API with an API key), the time, the record and
  its name then, and each field that changed, with its value before and after. Many-to-many
  fields are recorded as the list of ids.
- The superusers' changes to accounts and groups: details, staff and superuser flags, groups
  and permissions. A new password is recorded as changed, never its value.
- **Logins**, under the model `auth_login` (**Logins** in the log's filter), with the
  account's username as the record: each login (`login`), wrong password or code
  (`login_failed`, with the reason), refusal for having used up the attempts
  (`locked_out`) and logout (`logout`), from the admin (`admin`) or an app (`api`), with the
  client's address. A name that matches no account is recorded as typed. An entry that
  cannot be written is logged as a warning and never stops a login.
- **Staff signed in as other accounts** ([impersonation](impersonation.md)): each start and
  end on the account's logins (`impersonation_started`, `impersonation_ended`), and every
  change made meanwhile names the member of staff with the account (**sam, signed in as
  ann**; `impersonator` in the history endpoint).
- Other changes to an account's powers and keys, on the account's History page: API keys
  made and revoked (`api_key_created`, `api_key_revoked`), and the commands
  `createsuperuser`, `promote`, `changepassword` and `totp` (shown as made by the app,
  `system`).
- An entry is written **in the same transaction as the change**: if one is not saved,
  neither is the other. A save that changes nothing, or that a model's own checks refuse,
  leaves no entry.
- Hidden, write-only and encrypted fields are recorded as changed, with `(hidden)` for
  their values.
  Texts longer than 2,000 characters are cut.

Leave a model out with `ModelOptions::new().not_audited()`, for rows that change too often to
be worth recording, such as counters.

## Where to read it

- **History**, on a record's page in the admin: every change to that record, newest first.
  Anyone who may view the record may read it; an account limited to its own rows sees only
  theirs. Superusers can still open the history of a deleted record.
- **Audit log**, in the admin's menu under System, for superusers: every change, filtered by
  model or account (accounts are `Users`, groups `Groups`).
- `GET /api/<model>/<id>/history` in the REST API, with the same permissions, 50 entries a
  page (`?page=2`):

```json
{
  "entries": [
    {
      "id": 41,
      "at": "2026-12-02T10:15:00+00:00",
      "username": "ada",
      "via": "api",
      "action": "update",
      "label": "Invoice 1042",
      "changes": { "status": ["open", "paid"] }
    }
  ],
  "page": 1,
  "pages": 1
}
```

## Changes your own code makes

Changes made with SeaORM directly, or through a `Resource` of your own, are not recorded by
themselves. Record them with `cadmus::audit::record`, in your transaction so the entry is
kept only if the change is:

```rust
use cadmus::AuditEntry;

let txn = db.begin().await?;
invoice.status = Set("settled".into());
let invoice = invoice.update(&txn).await?;
cadmus::audit::record(
    &txn,
    AuditEntry::new("invoice", invoice.id.to_string(), "settle")
        .label(&invoice.number)
        .change("status", "open", "settled"),
)
.await?;
txn.commit().await?;
```

Use the model's slug (its table name, as in the admin's addresses) so the record's History
page shows the entry. The account is the one acting (see `cadmus::act_as`); without one, the
entry reads as made by the app (`system`). Your action names (`settle` above) show as they
are.

The table is `cadmus::audit::entry`, a SeaORM entity, for reports of your own.

## Keeping it

Entries are kept until you delete them. To keep a year, for example:

```rust
let app = models::register(app).audit_log_keep(Duration::from_secs(365 * 24 * 3600));
```

This turns the audit log on and adds a [job](jobs.md), `audit_log_trim`, that deletes older
entries every hour, a few thousand per statement so that it never holds the table for long.
It runs where your jobs run (in `serve` by default), and shows on the admin's Jobs page.

For rules of your own, such as keeping logins longer than other changes, delete entries in a
job of your own instead:

```rust
use cadmus::audit::entry;

app.job(Job::every("trim_audit_log", Duration::from_secs(24 * 3600), |ctx| async move {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(365);
    entry::Entity::delete_many()
        .filter(entry::Column::Model.ne("auth_login"))
        .filter(entry::Column::At.lt(cutoff))
        .exec(&ctx.db)
        .await?;
    Ok(())
}))
```
