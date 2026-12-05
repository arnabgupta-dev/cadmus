---
title: Accounts and permissions
section: Guides
order: 80
summary: Users, groups, superusers and staff, and the view/add/change/delete permissions that apply to the admin and the API.
---

Accounts are built in: they live in the `auth_user` table, and superusers manage them in the
admin under **Users** and **Groups**.

## The three switches

| Switch | Meaning |
|---|---|
| Active | Can log in. Untick to lock someone out without deleting the account. |
| Staff | Can use the admin. Without it, the account logs in through the REST API only. |
| Superuser | Can do everything, including managing accounts. |

An account that is not staff gets `403` on every admin page, whatever it logs in with, but
logs in through the API (password, providers, login links, API keys) with its permissions as
usual. That is how the users of an app built on the API get accounts: see
[Logins for apps](app-logins.md). To lock someone out completely, untick **Active**.

## Permissions

Staff who are not superusers can only do what they were given: for each model, any of
**view**, **add**, **change** and **delete**. Permissions are given to an account directly,
or to a **group** of accounts (such as "Editors"); an account has both. Whoever may change a
model may also view it, and file uploads count as a model named `files`.

The same rules apply in the admin and the API (`403` with code `forbidden`), and the admin
hides links and buttons an account cannot use.

### Permissions of your own

Some things people may do are not adding, changing or deleting: settling an invoice,
re-running a failed job, impersonating an account. Declare them on the model:

```rust
app.model::<invoice::Entity>(
    ModelOptions::new()
        .permission("settle", "Settle invoices")
        .permission("refund", "Refund invoices"),
)
```

They appear on the account and group forms, in an **Other** column next to the four actions,
and are given the same way; superusers have them all. Check one in your own routes:

```rust
async fn settle(user: CurrentUser, Path(id): Path<i32>) -> ApiResult<StatusCode> {
    user.require_permission("invoice", "settle")?; // 403 if not
    ...
}
```

`has_permission(model, name)` answers the same without refusing, and takes `view`, `add`,
`change` and `delete` too. Having one of a model's own permissions gives nothing else: an
account that may settle invoices cannot change them unless it may also **change**. A
read-only API key has none of them.

### Rows owned by accounts

Permissions are per model. To let accounts see and change only **their own** rows, give the
model an `owner` field:

```sh
cadmus generate model Note text:text owner:owner
```

This adds a text field holding a username and `ModelOptions::new().owned_by("owner")`. Then,
for every account that is not a superuser, in the admin and the API:

- new rows belong to the account that adds them, whatever it sends;
- lists, counts, filters and dropdowns show only its own rows;
- other accounts' rows answer "not found", and cannot be changed, deleted or taken over.

Superusers see every row and can give a row to another account by changing its owner. The
account still needs the model's permissions (view, add, change, delete) as usual.

### Rules of your own (a policy)

When permissions per model and ownership are not enough (editors change only the posts of
their own desk, nobody deletes a published invoice, a team sees only its projects), give the
app a **policy**: code that decides who may do what to which record.

```rust
use cadmus::{Action, AdminError, CurrentUser, Filter, FilterOp, Policy, Row};

struct Desks;

#[async_trait::async_trait]
impl Policy for Desks {
    // May they do this to this record? Asked after the model-level permission said yes.
    async fn allows_record(
        &self,
        user: &CurrentUser,
        model: &str,
        action: Action,
        record: &Row,
    ) -> Result<bool, AdminError> {
        if model != "post" || user.is_superuser() {
            return Ok(true);
        }
        let desk = record.get("desk").and_then(|v| v.as_str()).unwrap_or_default();
        let published = record.get("published").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(match action {
            // A new post as it would be saved; a changed one as it is and as it would be.
            Action::Add | Action::Change => desk == desk_of(user.username()),
            Action::Delete => !published,
            Action::View => true,
        })
    }

    // Conditions on every list of the model, so lists match what may be viewed.
    async fn scope(&self, user: &CurrentUser, model: &str) -> Result<Vec<Filter>, AdminError> {
        Ok(Vec::new())
    }
}

let app = models::register(app).policy(Desks);
```

Every method has a default that keeps the usual permissions, so implement only what you
need:

- `allows(user, model, action, allowed)`: whether the account may do `action` to the model
  at all (its list, its Add button, its pages). `allowed` is what its permissions say
  (`true` for superusers); return it unchanged to keep them, or narrow or widen it. It runs
  for every model on each admin page, so it must be quick and cannot reach the database.
- `allows_record(user, model, action, record)`: per record, in the admin (forms, inline
  tables, bulk actions and actions of your own, which count as changes) and the REST API.
  For viewing and deleting it is asked of the record as it is; for adding, of the new record
  as it would be saved; for changing, of the record as it is, and then (see below) of the
  record as it would be saved, so that nobody moves a post to a desk they could not have put
  it on. A record that may not be viewed answers "not found". The record's page hides
  **Save** and **Delete** when they would be refused.
- `allows_change(user, model, before, after)`: whether this change may be made, once
  `allows_record` let the account change `before`. By default it asks `allows_record` with
  `Action::Change` of `after`. Override it for rules about the change itself: with "a
  published post may not be changed" in `allows_record`, publishing a draft would be refused,
  since the post as saved is published; `allows_change` can allow it by looking at `before`.
- `scope(user, model)`: conditions added to every list of the model the account sees
  (lists, counts, search boxes, the API), so that lists show only what `allows_record` lets
  it view.

A read-only API key can still only view, whatever the policy says. In routes of your own,
`CurrentUser::can` asks the policy too, `CurrentUser::can_record` asks about a record, and
`CurrentUser::can_change` about a change.

### Changes and lock-outs

- Changes apply at once: permissions are checked on every request, so deactivating an
  account locks it out immediately, even if it is logged in.
- Nobody can remove their own access or delete their own account, so a superuser always
  remains. If you are locked out anyway, `cargo run -- promote --username U` makes an
  account superuser again.

## Account details

Accounts have a username, an e-mail address (unique, stored in lower case; it can be used to
log in), first and last name and phone, and record when they joined and last logged in.
Passwords are stored as Argon2id hashes, never as text.

For fields of your own, add a model linked to `cadmus::user::Entity`, with one profile row
per account:

```rust
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "profile")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    #[sea_orm(unique)]
    pub user_id: i32,
    pub bio: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(belongs_to = "cadmus::user::Entity", from = "Column::UserId", to = "cadmus::user::Column::Id")]
    User,
}
```

## Creating accounts

- **From the terminal:** `cargo run -- createsuperuser --username U [--email E]`.
- **In the admin:** Users → Add. "Send an invitation instead" e-mails a link where the person
  chooses their own password (see [E-mail](email.md)).
- **By logging in through another site,** when sign-up is allowed (see
  [Login methods](login-methods.md)), by the settings or by a rule on the admin's
  [Sign-up page](login-methods.md#sign-up-rules-in-the-admin): a domain, or one invited
  address.

## Commands

| Command | What it does |
|---|---|
| `createsuperuser --username U [--email E] [--password-stdin]` | create a superuser |
| `changepassword --username U [--password-stdin]` | change a password |
| `promote --username U` | make an existing account an active superuser |
| `totp --username U [--disable]` | turn two-factor login on (prints a QR code) or off |
| `apikey --username U --name N [--days D] [--read-only]` | make an API key |

## Your own account store

To use accounts kept elsewhere, implement the `UserStore` trait and pass it to `App::users`.
The Users and Groups pages are then not shown.

Say what each account may do in `UserStore::access`, which is asked on every request.
Without it, accounts can log in but do nothing (and a warning is logged once):

```rust
async fn access(&self, username: &str) -> Result<Option<Access>, AdminError> {
    Ok(match my_lookup(username).await? {
        Some(account) if account.is_admin => Some(Access::superuser()),
        Some(_) => Some(Access::none().grant("post", Action::View)),
        None => None, // may no longer log in
    })
}
```

API keys work only if you implement `UserStore::api_key`. Logins end when the
`password_hash` that `UserStore::find` returns changes, as with the built-in accounts.

## Imported passwords

Accounts imported from another system can keep their passwords. Besides its own Argon2
hashes, Cadmus accepts `pbkdf2_sha256$<rounds>$<salt>$<hash>`, `pbkdf2_sha1$...` and
`argon2$argon2id$...` hashes in `password_hash`, so copy the column as it is. At an
account's first password login, the hash is replaced by an Argon2 one; that also ends the
account's other logins, as a password change does. Accounts with hashes in other formats
cannot log in with a password until it is reset.

A store of your own gets the new hash through `UserStore::set_password_hash`; without it,
the imported hash stays and keeps working.
