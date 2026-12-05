---
title: The admin site
section: Guides
order: 50
summary: The /admin site - dashboard, lists, search, filters, actions, forms, pages of your own, and changing its look.
---

`/admin` is where people manage the data in a browser. It works on phones as well as
desktops, has light and dark themes, and shows each account only what it may do.

## Dashboard

The first page after logging in lists the models the account can see, with how many records
each has and what the account may do with them (view, add, change, delete, spelled out
rather than shown by colour alone). Superusers also see account totals, and everyone sees
whether their two-factor login is on.

`App::dashboard` puts figures of your own above the models: the same blocks as
[pages of your own](#pages-of-your-own), made for each visit.

```rust
app.dashboard(move |req| {
    let db = db.clone();
    async move {
        let orders = order::Entity::find().count(&db).await?;
        let mut content = PageContent::new()
            .stats([Stat::new("Orders", orders.to_string()).note("since the start")])
            .chart(Chart::line("Sign-ups").labels(days).series("Sign-ups", counts));
        if req.has_permission("store", "sweep") {
            content = content.links([("Sweep stores", req.admin_url("pages/sweep"))]);
        }
        Ok(content)
    }
})
```

Every staff account sees it, so check `req.has_permission` before showing what only some
may see. If it fails, the error is logged and the page says the dashboard is unavailable;
the models are listed as usual. Forms are not shown on the dashboard: link to a page for
those.

## Lists

Each model's list page has:

- **search** across the model's `search_fields`;
- **sorting** by clicking a column heading;
- **pages** of results (25 by default; `ModelOptions::per_page` or `admin.page_size`);
- on phones, each row becomes a card.

<kbd>/</kbd> jumps to the search box, and every control can be reached with the keyboard.

### Columns of your own

`list_column` adds a column that is not in the table, worked out from each row, or for the
whole page at once:

```rust
ModelOptions::new()
    .list_display(["id", "full_name", "orders", "created_at"])
    .list_column(
        ListColumn::new("full_name", "Name", |row| {
            format!("{} {}", row["first_name"].as_str().unwrap_or(""), row["last_name"].as_str().unwrap_or(""))
        })
        .sort_by("last_name"),
    )
    .list_column(ListColumn::batch("orders", "Orders", move |rows| {
        let db = db.clone();
        async move {
            // One query for the page, one text per row in the same order.
            orders::counts_for(&db, &rows).await
        }
    }))
```

- `ListColumn::new` gets each row's values by column name (as JSON values) and returns the
  text to show.
- `ListColumn::batch` gets the page's rows and returns one text per row: a count or a
  lookup costs one query for the page rather than one per row.
- Name it in `list_display` to place it; without `list_display`, it comes after the
  table's columns.
- `sort_by(column)` lets its heading order the list by a column of the table. Without it,
  the heading cannot be clicked.

Columns of your own are shown in the admin's list only, not in the API.

## Filters

`ModelOptions::list_filter(["published", "author_id", "created_at"])` adds a dropdown per
field above the list:

| Field type | Choices |
|---|---|
| true/false | Yes, No |
| link to another model | the related records, by name |
| date or date-time | Today, Past 7 days, Past 30 days, This month, This year |
| anything else | the values present |
| optional fields | also "(empty)" |

Filters combine with search, and sorting and paging keep them. A link someone kept from
before, with a filter that no longer exists, shows nothing rather than failing.

### Filters of your own

`custom_filter` adds a dropdown whose choices each stand for a condition, for what one
column's values can't say:

```rust
ModelOptions::new().custom_filter(
    ListFilter::new("size", "Order size")
        .choice("large", "Over €100", || order::Column::Total.gte(100))
        .choice("odd", "Tiny or huge", || {
            Condition::any()
                .add(order::Column::Total.lt(5))
                .add(order::Column::Total.gt(5000))
        })
        .choice("stale", "Unpaid for a week", || {
            Condition::all()
                .add(order::Column::PaidAt.is_null())
                .add(order::Column::CreatedAt.lt(Utc::now() - Duration::days(7)))
        }),
)
```

Conditions are SeaORM's, so they can use any column, `OR`, and subqueries. Each is built
for each request, so "a week ago" is always a week ago. They come after the `list_filter`
dropdowns, combine with them and with search, and the REST API takes them too
(`GET /api/order?size=large`, listed in its documentation; a choice that does not exist is
refused with `422`).

## Acting on several rows

Rows can be ticked one by one, or all on the page, and acted on together:

- **Delete selected** is offered to accounts that may delete. It asks first, and keeps rows
  that other rows still point to, saying how many.
- **Setting a field:** `set_action("publish", "Mark as published", "published", "true")`
  sets `published` to true on every selected row, as editing them would.
- **Your own code:** `action(name, label, |ids| async move { ... })` runs with the selected
  primary keys:

```rust
ModelOptions::new().action("archive", "Archive", move |ids| {
    let db = db.clone();
    async move {
        post::Entity::update_many()
            .col_expr(post::Column::Archived, Expr::value(true))
            .filter(post::Column::Id.is_in(ids))
            .exec(&db)
            .await?;
        Ok(())
    }
})
```

Actions need the change permission, and at most 1000 rows are done at a time.

## Actions with a page of their own

`add_action(ModelAction::new(...))` adds an action that can do more: ask for values, ask
for confirmation, run on one record from its page or on the whole model from the list, need
a permission of its own, and answer with a message or a page of results.

```rust
ModelOptions::new()
    .permission("refund", "Refund invoices")
    .add_action(
        ModelAction::new("refund", "Refund", move |ctx| {
            let db = db.clone();
            async move {
                let amount: Decimal = ctx.parse("amount")?;
                for id in ctx.ids() {
                    billing::refund(&db, id, amount, ctx.value("reason"), ctx.username()).await?;
                }
                Ok(ActionOutcome::message(format!("Refunded {} invoices.", ctx.ids().len())))
            }
        })
        .on_record()                    // a button on each invoice's page
        .on_selected()                  // and for the rows ticked on the list
        .permission("refund")           // instead of `change`
        .field(ActionField::decimal("amount", "Amount").required())
        .field(ActionField::long_text("reason", "Reason"))
        .confirm("Refund the customer? This cannot be undone.")
        .danger(),                      // a red button
    )
```

- **Where it is offered:** for the rows selected on the list (the default), `on_record()` as
  a button on each record's page, `on_list()` as a button above the list for no record in
  particular (an import, a sweep). Call several to offer it in several places.
- **What it asks first:** `field(...)` adds a value to fill in: `ActionField::text`,
  `long_text`, `integer`, `decimal`, `boolean` and `choice`, each optionally `required()`,
  with a `hint` and a `default`. `confirm(question)` asks a question. Either gives the
  action a page of its own, listing the records it will run on; otherwise the button runs it
  at once.
- **Who may run it:** the account needs `permission(name)` on the model: `change` by
  default, any of the four actions, or one of the model's own (see
  [Permissions of your own](accounts.md#permissions-of-your-own)). Others don't see it, and
  are refused if they try.
- **What it runs with:** `ctx.ids()`, the values with `ctx.value(name)` or
  `ctx.parse::<T>(name)`, and who asked with `ctx.username()` and `ctx.actor()`
  (`acting_user()` works too, so save hooks know).
- **What it answers:** `ActionOutcome::done()` for the usual "Refund: done for 2 records.",
  `ActionOutcome::message(text)` for your own, or `ActionOutcome::show(title)` with
  `.text(...)` and `.value(label, value)` for a page of results, each value with a Copy
  button. That page is not kept anywhere, which suits what must be seen once, such as a new
  key. Returning `AdminError::BadInput` shows the action's page again with the message.

## Pages of your own

`App::admin_page` adds a page at `/admin/pages/<name>`, in the admin's layout, listed in the
menu under *Pages*: a report, a sweep to run now, a form for something that is not a model.

```rust
app.admin_page(
    AdminPage::new("sweep", "Store sweep", move |req| {
        let db = db.clone();
        async move {
            if req.is_post() {
                let days: i64 = req.parse("older_than_days")?;
                let moved = stores::sweep(&db, days).await?;
                return Ok(PageContent::redirect(req.url())
                    .notice(format!("Moved {moved} stores to cold storage.")));
            }
            Ok(PageContent::new()
                .text("Moves stores nobody used for a while to cold storage.")
                .form(
                    PageForm::new("Sweep now")
                        .field(ActionField::integer("older_than_days", "Unused for (days)")
                            .required()
                            .default("90")),
                ))
        }
    })
    .permission("store", "sweep"),
)
```

- **What it shows:** blocks one under the other: `heading`, `text`, `stats` (figures with
  a note), `table` (rows, optionally linking), `chart` (bars or lines, drawn on the server,
  no script), `links` (buttons), `form` and `html` (your own, shown as it is; escape what
  people typed). Text in the other blocks is escaped.
- **Forms** send their values back to the same page, with the CSRF token checked first. The
  handler sees `req.is_post()`, `req.value(name)` and `req.parse::<T>(name)`, and
  `req.form_name()` when a page has several forms (`PageForm::named`). Fields are the same
  kinds actions ask for. Returning `AdminError::BadInput` shows the page again with the
  message and what was typed; `PageContent::redirect(req.url()).notice(...)` goes back to
  the page with a message, so reloading does not send the form again.
- **Who may open it:** any staff account, unless `permission(model, name)` asks for one of
  the four actions or one of the model's own
  ([Permissions of your own](accounts.md#permissions-of-your-own)), or `superuser()` keeps
  it to superusers. Others don't see it in the menu, and get `403`.
- **What it knows:** `req.username()`, `req.actor()`, `req.has_permission(model, name)`,
  `req.query(name)` for the address's parameters, and `req.admin_url(path)` for links in
  the admin. `acting_user()` works too, so save hooks know who did it.
- `hidden()` leaves it out of the menu, for a page reached from a link of your own.

For anything these blocks don't cover, an ordinary route of your own is still there (see
[Your own code](custom-code.md)).

## Forms

- Buttons appear only for what the account may do; a record it cannot change opens
  read-only.
- Deleting asks for confirmation; saving confirms with a short notice.
- Links to other models are dropdowns of the related records, and many-to-many fields
  checkboxes; above 200 records, a box that searches them as you type (see
  [Relations](relations.md)).
- A record's page lists the records of other models that point to it, with links to see
  them all and to add one.
- Fields with choices, and database enums, are dropdowns; lists (PostgreSQL arrays) take one
  item per line; a UUID primary key left empty is made up.
- File fields have a file picker, a preview for images, and "Remove the file" (see
  [File uploads](file-uploads.md)).
- Rich-text fields have an editor with headings, lists, links, images, quotes and code (see
  [Rich text](models.md#rich-text)).
- Invalid input is shown next to the field, and nothing is saved.

## Accounts pages

Superusers also get **Users** and **Groups** in the menu, to manage accounts and their
permissions (see [Accounts and permissions](accounts.md)). Every account has its own pages,
under the buttons by its name: two-factor login, password, and API keys.

## The Data page

Superusers also get **Data** in the menu, under *System*. It copies records from one site to
another without a terminal: tick the models and **Download** a file, then on the other site
choose the file and **Check** it (it is loaded and undone, with what it would add and
replace) or **Load** it. It is the same file and the same rules as the `dump` and `load`
commands; see [Copying records between databases](commands.md#copying-records-between-databases).
Files up to 64 MB load here; larger ones load with the command.

Turn the page off with `App::data_page(false)` where records should only come from the
commands.

## Changing the look

In the `admin` section of [Settings](settings.md):

| Setting | What it changes |
|---|---|
| `site_title` | the name in the header and the browser tab |
| `accent_color` | the colour of buttons and links, e.g. `"#0a7f5a"` |
| `logo_url` | a logo instead of the initial in the corner |
| `theme` | `Theme::Auto` (default: follows the device), `Theme::Light` or `Theme::Dark` |
| `custom_css_url` | your own stylesheet, loaded after the built-in one |
| `footer_text` | a line at the bottom of every page |
| `nav_links` | extra links in the menu |
| `web_fonts` | `false` uses the system typeface instead of loading Fira Sans from Google Fonts |
| `template_dir` | a folder of templates that replace the built-in ones by name |
| `path` | where the admin lives (default `/admin`) |

A replaced template's `<script>` tags must carry the page's nonce, or the browser will not
run them: `<script nonce="{{ csp_nonce }}">`. Scripts from your own site
(`<script src="/static/my.js">`) are allowed too; scripts from other sites, inline event
handlers (`onclick="..."`) and `javascript:` links are not.
