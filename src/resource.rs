//! The `Resource` seam: what the admin needs from a model, independent of the ORM.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde::Serialize;

use crate::error::AdminError;

/// One database row as a JSON object keyed by column name.
pub type Row = serde_json::Map<String, serde_json::Value>;

/// Values to write, keyed by column name. `None` is an explicit null; a missing key means
/// "not provided".
pub type Input = HashMap<String, Option<String>>;

/// Raw HTML form submission.
pub(crate) type FormData = HashMap<String, String>;

/// How [`Resource::update`] treats columns that are missing from the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Every writable column must be provided (or be nullable): HTML forms and HTTP `PUT`.
    Replace,
    /// Missing columns keep their current value: HTTP `PATCH`.
    Patch,
}

/// How a field is rendered and parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    /// Single-line text.
    Text,
    /// Multi-line text.
    LongText,
    /// Formatted text kept as HTML, edited in the admin with a rich-text editor
    /// ([`ModelOptions::rich_text`]). Cleaned of anything unsafe before it is stored.
    Html,
    /// Whole number.
    Integer,
    /// Floating-point number.
    Float,
    /// Checkbox.
    Boolean,
    /// Date and time.
    DateTime,
    /// Calendar date.
    Date,
    /// Time of day.
    Time,
    /// JSON document.
    Json,
    /// A universally unique id; a new one is made when a primary key is left empty.
    Uuid,
    /// An exact decimal number, such as a price.
    Decimal,
    /// One of a fixed list of values ([`Field::choices`]): a database enum, or a column
    /// given [`ModelOptions::choices`].
    Choice,
    /// A list of values (a PostgreSQL array), entered one per line.
    List,
    /// A type the admin can display but not edit.
    Other,
}

/// Metadata for one column of a model.
#[derive(Debug, Clone, Serialize)]
pub struct Field {
    /// Column name (also the key in [`Row`] and [`Input`]).
    pub name: String,
    /// Label shown in the UI.
    pub label: String,
    /// Rendering/parsing kind.
    pub kind: FieldKind,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Whether the column is the primary key.
    pub primary_key: bool,
    /// Whether the database generates the value (auto-increment primary key).
    pub auto: bool,
    /// Whether the admin can write this column.
    pub editable: bool,
    /// Whether the database fills the column in when a new row leaves it out.
    pub has_default: bool,
    /// The row of another model this column points to, if it is a foreign key.
    pub reference: Option<Reference>,
    /// The values a [`FieldKind::Choice`] field may hold, in order.
    pub choices: Vec<String>,
}

/// What a foreign-key column points to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reference {
    /// URL name ([`Resource::slug`]) of the model pointed to.
    pub model: String,
    /// The column of that model holding the value, normally its primary key.
    pub column: String,
}

type ActionFn =
    Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, Result<(), AdminError>> + Send + Sync>;

/// What a bulk action does to the selected rows.
#[derive(Clone)]
pub(crate) enum ActionKind {
    /// Sets one column to one value, as an edit would.
    Set { field: String, value: String },
    /// Runs your code with the selected primary keys.
    Custom(ActionFn),
}

/// An action offered for the rows selected on a list page.
#[derive(Clone)]
pub(crate) struct BulkAction {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) kind: ActionKind,
}

impl std::fmt::Debug for BulkAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BulkAction")
            .field("name", &self.name)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// How a model appears in the admin: list columns, search, filters, read-only and hidden
/// fields, actions and more.
#[derive(Debug, Clone, Default)]
pub struct ModelOptions {
    pub(crate) label: Option<String>,
    pub(crate) list_display: Vec<String>,
    pub(crate) search_fields: Vec<String>,
    /// Leaves the model's changes out of the audit log.
    pub(crate) not_audited: bool,
    pub(crate) readonly_fields: Vec<String>,
    pub(crate) hidden_fields: Vec<String>,
    /// Written through forms and the API, never shown or returned.
    pub(crate) write_only_fields: Vec<String>,
    /// Write-only, and stored encrypted.
    pub(crate) encrypted_fields: Vec<String>,
    pub(crate) per_page: Option<u64>,
    pub(crate) display_field: Option<String>,
    /// What one record is called, when `label` names them all.
    pub(crate) singular: Option<String>,
    pub(crate) list_filter: Vec<String>,
    pub(crate) list_columns: Vec<crate::ListColumn>,
    pub(crate) custom_filters: Vec<crate::ListFilter>,
    pub(crate) actions: Vec<BulkAction>,
    pub(crate) file_fields: Vec<String>,
    pub(crate) choices: Vec<(String, Vec<String>)>,
    pub(crate) rich_text: Vec<String>,
    pub(crate) many_to_many: Vec<ManyToMany>,
    pub(crate) owner_field: Option<String>,
    pub(crate) rate_limit: Option<crate::rate_limit::Rate>,
    /// Nobody may add, change or delete rows, superusers included.
    pub(crate) read_only: bool,
    /// Rows for which this holds can no longer be changed or deleted.
    pub(crate) locked: Option<Lock>,
    /// Check constraints: name and SQL condition.
    pub(crate) checks: Vec<(String, String)>,
    /// Indexes and unique constraints over several columns, or over some rows only.
    pub(crate) indexes: Vec<crate::migrations::Index>,
    /// Kept out of the REST API and its documentation.
    pub(crate) no_api: bool,
    /// Rows of other models edited inside this model's form.
    pub(crate) inlines: Vec<Inline>,
    /// Permissions of the model's own: name and label.
    pub(crate) permissions: Vec<(String, String)>,
    /// Actions with pages of their own, on rows, records or the list.
    pub(crate) model_actions: Vec<crate::actions::ModelAction>,
}

/// Rows of another model that point to a record, edited in a table inside the record's form,
/// added with [`ModelOptions::inline`]: an author's books on the author's page.
#[derive(Debug, Clone)]
pub struct Inline {
    pub(crate) model: String,
    pub(crate) via: Option<String>,
    pub(crate) fields: Vec<String>,
    pub(crate) extra: usize,
    pub(crate) label: Option<String>,
}

impl Inline {
    /// The rows of `model` (its URL name, such as `book`) that point to the record.
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            via: None,
            fields: Vec::new(),
            extra: 1,
            label: None,
        }
    }

    /// The foreign key of the other model that points to the record, such as `author_id`.
    /// Needed only when it has more than one pointing to this model.
    #[must_use]
    pub fn via(mut self, field: impl Into<String>) -> Self {
        self.via = Some(field.into());
        self
    }

    /// The columns shown, in order (default: every column the form of the other model shows,
    /// except its primary key, the foreign key, rich text and files).
    #[must_use]
    pub fn fields<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fields = fields.into_iter().map(Into::into).collect();
        self
    }

    /// How many empty rows are offered for adding (default 1); `0` offers none.
    #[must_use]
    pub fn extra(mut self, rows: usize) -> Self {
        self.extra = rows;
        self
    }

    /// The table's heading (default: the other model's name).
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// A test for rows that can no longer be changed, set with [`ModelOptions::locked_when`].
#[derive(Clone)]
pub(crate) struct Lock(Arc<dyn Fn(&Row) -> bool + Send + Sync>);

impl std::fmt::Debug for Lock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lock")
    }
}

/// A many-to-many field, added with [`ModelOptions::many_to_many`].
#[derive(Clone)]
pub(crate) struct ManyToMany {
    /// Field name in forms, filters and API bodies, e.g. `tags`.
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) link: Arc<dyn crate::seaorm::LinkTable>,
}

impl std::fmt::Debug for ManyToMany {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManyToMany")
            .field("name", &self.name)
            .field("target", &self.link.target())
            .finish_non_exhaustive()
    }
}

/// A many-to-many field as the admin and the API see it.
#[derive(Debug, Clone, Serialize)]
pub struct LinkField {
    /// Field name, e.g. `tags`.
    pub name: String,
    /// Label shown in the UI.
    pub label: String,
    /// URL name ([`Resource::slug`]) of the model linked to.
    pub model: String,
}

impl ModelOptions {
    /// Starts from the defaults: every column listed, every text column searchable.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the name shown in the navigation and on the list page, such as `Books`.
    /// One record keeps the name made from the table (`Book`) unless [`singular`](Self::singular)
    /// changes it.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// What one record is called, such as `Person` for a table named `people`: the edit page
    /// of a record whose display field is empty is titled `Person #4`, and its confirmation
    /// messages use it. Defaults to the name made from the table.
    #[must_use]
    pub fn singular(mut self, name: impl Into<String>) -> Self {
        self.singular = Some(name.into());
        self
    }

    /// Columns shown on the list page, in order.
    #[must_use]
    pub fn list_display<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.list_display = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Leaves this model's changes out of the audit log of [`crate::App::audit_log`], for
    /// rows that change too often to be worth recording, such as counters.
    #[must_use]
    pub fn not_audited(mut self) -> Self {
        self.not_audited = true;
        self
    }

    /// Columns matched by the search box.
    #[must_use]
    pub fn search_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.search_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Columns shown on forms but never written.
    #[must_use]
    pub fn readonly_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.readonly_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Columns never shown or returned (e.g. password hashes).
    #[must_use]
    pub fn hidden_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.hidden_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Columns that can be set but never read back: API keys of other services, webhook
    /// secrets. Forms and the REST API accept them, and nothing shows or returns them: not
    /// lists, record pages, API answers, searches, sorting, filters or the audit log, which
    /// notes only that one changed. A record's form says whether a value is saved; leave the
    /// box empty to keep it. The REST API keeps it too when a `PUT` or `PATCH` leaves it out,
    /// and `null` clears it.
    #[must_use]
    pub fn write_only_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.write_only_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Write-only text columns (see [`ModelOptions::write_only_fields`]) that are also
    /// stored encrypted, each value bound to its row and column, with the app's encryption
    /// keys (`encryption_keys` in the settings, or [`crate::App::encryption_keys`]). Your
    /// code reads them with [`crate::FieldCipher`].
    #[must_use]
    pub fn encrypted_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.encrypted_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// A permission of this model's own, beyond view, add, change and delete: settling an
    /// invoice, re-running a job, impersonating an account. `name` is how code refers to it
    /// (lower case letters, digits and `_`), `label` how the account forms show it. Grant it
    /// to groups or accounts on their forms; superusers have it. Check it with
    /// [`crate::CurrentUser::has_permission`], or require it for an action or a page.
    #[must_use]
    pub fn permission(mut self, name: impl Into<String>, label: impl Into<String>) -> Self {
        self.permissions.push((name.into(), label.into()));
        self
    }

    /// Whether a column's values are kept from view: hidden, write-only or encrypted.
    pub(crate) fn unreadable(&self, name: &str) -> bool {
        self.hidden_fields.iter().any(|f| f == name) || self.write_only(name)
    }

    /// Whether a column can be written but not read.
    pub(crate) fn write_only(&self, name: &str) -> bool {
        self.write_only_fields.iter().any(|f| f == name) || self.encrypted(name)
    }

    pub(crate) fn encrypted(&self, name: &str) -> bool {
        self.encrypted_fields.iter().any(|f| f == name)
    }

    /// Every column whose values are kept from view.
    pub(crate) fn unreadable_fields(&self) -> Vec<String> {
        let mut names = self.hidden_fields.clone();
        names.extend(self.write_only_fields.iter().cloned());
        names.extend(self.encrypted_fields.iter().cloned());
        names
    }

    /// The column that names a row wherever another model points to it: in the dropdown on
    /// that model's form and in its list. Defaults to the first text column, e.g. `name` or
    /// `title`.
    #[must_use]
    pub fn display_field(mut self, column: impl Into<String>) -> Self {
        self.display_field = Some(column.into());
        self
    }

    /// Columns the list page offers filters for, in order, each as a dropdown: yes/no
    /// for booleans, the related rows for foreign keys, periods such as "past 7 days" for
    /// dates, and the values present for other columns.
    #[must_use]
    pub fn list_filter<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.list_filter = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Adds a column to the list page that is not a column of the table, worked out from
    /// each row or for the whole page: see [`crate::ListColumn`]. Name it in
    /// [`ModelOptions::list_display`] to place it; without `list_display`, it comes after
    /// the table's columns.
    #[must_use]
    pub fn list_column(mut self, column: crate::ListColumn) -> Self {
        self.list_columns.push(column);
        self
    }

    /// Adds a filter of your own to the list page, after the `list_filter` ones: a dropdown
    /// whose choices each stand for a condition. See [`crate::ListFilter`].
    #[must_use]
    pub fn custom_filter(mut self, filter: crate::ListFilter) -> Self {
        self.custom_filters.push(filter);
        self
    }

    /// Offers an action for the rows selected on the list page that sets `field` to `value`
    /// in each, as editing them would: e.g. `set_action("publish", "Mark as published",
    /// "published", "true")`. Needs the `change` permission. "Delete selected" is always
    /// offered to accounts that may delete.
    #[must_use]
    pub fn set_action(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        field: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.actions.push(BulkAction {
            name: name.into(),
            label: label.into(),
            kind: ActionKind::Set {
                field: field.into(),
                value: value.into(),
            },
        });
        self
    }

    /// Offers an action for the rows selected on the list page that runs `run` with their
    /// primary keys. Needs the `change` permission. Capture what it needs, such as a
    /// database connection:
    ///
    /// ```ignore
    /// let db = app.db().clone();
    /// ModelOptions::new().action("archive", "Archive", move |ids| {
    ///     let db = db.clone();
    ///     async move {
    ///         post::Entity::update_many()
    ///             .col_expr(post::Column::Archived, Expr::value(true))
    ///             .filter(post::Column::Id.is_in(ids.iter().filter_map(|id| id.parse::<i32>().ok())))
    ///             .exec(&db)
    ///             .await?;
    ///         Ok(())
    ///     }
    /// })
    /// ```
    #[must_use]
    pub fn action<F, Fut>(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        run: F,
    ) -> Self
    where
        F: Fn(Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), AdminError>> + Send + 'static,
    {
        let run: ActionFn = Arc::new(move |ids| Box::pin(run(ids)));
        self.actions.push(BulkAction {
            name: name.into(),
            label: label.into(),
            kind: ActionKind::Custom(run),
        });
        self
    }

    /// Adds an action of the admin that runs your code: on the rows selected on the list
    /// page, as a button on each record's page, or as a button on the list page, with a form
    /// or a question first, a permission it needs, and a message or a page of results after.
    /// See [`crate::ModelAction`].
    #[must_use]
    pub fn add_action(mut self, action: crate::actions::ModelAction) -> Self {
        self.model_actions.push(action);
        self
    }

    /// Integer columns that hold an uploaded file's id: the form shows a file picker (with
    /// the current file, a preview for images, and "Remove" when the column is nullable),
    /// and the list shows the file's name. Needs file uploads (`uploads.storage_url`). API
    /// clients upload to `/api/files` and send the returned id.
    #[must_use]
    pub fn file_fields<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.file_fields = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Makes these text columns formatted text: the admin edits them with a rich-text editor
    /// (headings, bold, lists, links, images by address, quotes, code), and the column holds
    /// HTML. Whatever is written, through the admin or the API, is cleaned first: scripts,
    /// event handlers, styles and unknown tags are removed. `rich_text(["body"])`.
    #[must_use]
    pub fn rich_text<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rich_text = columns.into_iter().map(Into::into).collect();
        self
    }

    /// Offers a dropdown of these values for a text or number column, and refuses others:
    /// `choices("status", ["draft", "published"])`. Database enums get theirs automatically.
    #[must_use]
    pub fn choices<I, S>(mut self, column: impl Into<String>, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.choices
            .push((column.into(), values.into_iter().map(Into::into).collect()));
        self
    }

    /// Makes the model read-only for everyone, superusers included: the admin shows it and
    /// the REST API lists and reads it, but nothing can be added, changed or deleted there.
    /// Your own code still writes it. For ledgers, payments and event logs.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Stops rows from being changed or deleted once `locked` holds for them, for everyone,
    /// superusers included: a price that has come into effect, an invoice that was sent. The
    /// admin shows such a row as view-only, and the API answers `403`. New rows can still be
    /// added.
    ///
    /// ```
    /// # use cadmus::ModelOptions;
    /// let prices = ModelOptions::new().locked_when(|row| {
    ///     row.get("effective_from")
    ///         .and_then(|v| v.as_str())
    ///         .is_some_and(|from| from <= "2026-12-01")
    /// });
    /// ```
    #[must_use]
    pub fn locked_when(mut self, locked: impl Fn(&Row) -> bool + Send + Sync + 'static) -> Self {
        self.locked = Some(Lock(Arc::new(locked)));
        self
    }

    /// A rule every row must meet, kept by the database as a check constraint: `condition`
    /// is SQL, such as `(user_id IS NULL) <> (org_id IS NULL)`. `makemigrations` adds it under
    /// `name`, which MySQL wants unique in the whole database, so a name such as
    /// `subscription_owner_xor` is safest. A save that breaks it is refused with `409`. It needs
    /// [versioned migrations](crate::App::migrations).
    #[must_use]
    pub fn check(mut self, name: impl Into<String>, condition: impl Into<String>) -> Self {
        self.checks.push((name.into(), condition.into()));
        self
    }

    /// Values of `columns` that no two rows may share, such as one wallet per organisation
    /// and currency: `unique("wallet_org_currency", ["org_id", "currency"])`. For one column,
    /// `#[sea_orm(unique)]` on the field does the same. `makemigrations` adds it as the unique
    /// index `name`, which must be unique in the database. A save that breaks it is refused
    /// with `409`. It needs [versioned migrations](crate::App::migrations).
    #[must_use]
    pub fn unique<I, S>(mut self, name: impl Into<String>, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.indexes
            .push(crate::migrations::Index::new(name, columns).unique());
        self
    }

    /// Values of `columns` that must differ only among the rows for which `condition` (SQL)
    /// holds, such as one live subscription per owner:
    /// `unique_where("one_live", ["owner_id"], "status = 'live'")`. `makemigrations` adds it
    /// as the partial unique index `name`, which must be unique in the database. PostgreSQL and SQLite; MySQL has no
    /// partial indexes. It needs [versioned migrations](crate::App::migrations).
    #[must_use]
    pub fn unique_where<I, S>(
        mut self,
        name: impl Into<String>,
        columns: I,
        condition: impl Into<String>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.indexes.push(
            crate::migrations::Index::new(name, columns)
                .unique()
                .condition(condition),
        );
        self
    }

    /// An index on `columns`, so that queries filtering or sorting by them are quick:
    /// `index("wallet_currency_idx", ["currency"])`. For one column, `#[sea_orm(indexed)]` on
    /// the field does the same under a name of SeaORM's; this keeps the name an existing
    /// database gave it. `makemigrations` adds it as the index `name`, which must be unique in
    /// the database. It needs [versioned migrations](crate::App::migrations).
    #[must_use]
    pub fn index<I, S>(mut self, name: impl Into<String>, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.indexes
            .push(crate::migrations::Index::new(name, columns));
        self
    }

    /// An index on `columns` over the rows for which `condition` (SQL) holds only, such as
    /// `index_where("job_due", ["run_at"], "finished_at IS NULL")`. PostgreSQL and SQLite;
    /// MySQL has no partial indexes. It needs [versioned migrations](crate::App::migrations).
    #[must_use]
    pub fn index_where<I, S>(
        mut self,
        name: impl Into<String>,
        columns: I,
        condition: impl Into<String>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.indexes
            .push(crate::migrations::Index::new(name, columns).condition(condition));
        self
    }

    /// Whether the model has REST API endpoints (default: yes). With `false` it is only in
    /// the admin: `/api/<model>` answers `404` and the API documentation leaves it out. For
    /// wallets, ledgers, credentials and anything else programs should reach only through
    /// your own routes.
    #[must_use]
    pub fn api(mut self, enabled: bool) -> Self {
        self.no_api = !enabled;
        self
    }

    /// Rows of another model that point to this one, edited in a table inside its form: on
    /// an author's page, their books. Each row can be changed, deleted or added there, with the
    /// other model's permissions, hooks and locks, and saved with the record.
    ///
    /// ```
    /// # use cadmus::{Inline, ModelOptions};
    /// let authors = ModelOptions::new().inline(Inline::new("book").fields(["title", "year"]));
    /// ```
    #[must_use]
    pub fn inline(mut self, inline: Inline) -> Self {
        self.inlines.push(inline);
        self
    }

    /// Whether `row` can no longer be changed or deleted.
    pub(crate) fn is_locked(&self, row: &Row) -> bool {
        self.locked.as_ref().is_some_and(|lock| (lock.0)(row))
    }

    /// Makes each row belong to the account named in `column` (a text column holding a
    /// username). Accounts that are not superusers then see, change and delete only their
    /// own rows, and new rows are given to the account that adds them. Superusers see every
    /// row and can choose the owner.
    #[must_use]
    pub fn owned_by(mut self, column: impl Into<String>) -> Self {
        self.owner_field = Some(column.into());
        self
    }

    /// A request limit of its own for this model's REST API endpoints, instead of the
    /// app-wide one: e.g. `Rate::per_minute(30)` for every caller (each account, API key or
    /// address counts separately). See [`crate::settings::RateLimitSettings`].
    #[must_use]
    pub fn rate_limit(mut self, rate: crate::rate_limit::Rate) -> Self {
        self.rate_limit = Some(rate);
        self
    }

    /// Rows per list page for this model (overrides the global setting).
    #[must_use]
    pub fn per_page(mut self, per_page: u64) -> Self {
        self.per_page = Some(per_page.max(1));
        self
    }
}

/// A page request for [`Resource::list`].
#[derive(Debug, Clone)]
pub struct ListQuery {
    /// Zero-based page index.
    pub page: u64,
    /// Rows per page.
    pub per_page: u64,
    /// Free-text search, if any.
    pub search: Option<String>,
    /// Column to order by; by primary key if `None`. Callers only pass visible columns.
    pub sort: Option<String>,
    /// Whether `sort` runs from highest to lowest.
    pub descending: bool,
    /// Conditions every row must meet. Callers only pass visible, filterable columns.
    pub filters: Vec<Filter>,
}

/// How a [`Filter`] compares the column with its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterOp {
    /// Equal to the value.
    Equal,
    /// Greater than the value.
    Greater,
    /// Greater than or equal to the value.
    GreaterOrEqual,
    /// Less than the value.
    Less,
    /// Less than or equal to the value.
    LessOrEqual,
    /// Empty (NULL); the value is unused.
    IsNull,
    /// Not empty; the value is unused.
    IsNotNull,
}

/// One condition on a column, as `?published=true` or `?created_at__gte=2026-01-01` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// Column name.
    pub field: String,
    /// The comparison.
    pub op: FilterOp,
    /// The value as text, parsed like form input for the column's type.
    pub value: String,
}

impl ListQuery {
    /// The first `per_page` rows, in primary-key order.
    #[must_use]
    pub fn first(per_page: u64) -> Self {
        Self {
            page: 0,
            per_page,
            search: None,
            sort: None,
            descending: false,
            filters: Vec::new(),
        }
    }
}

/// One page of rows plus the total match count.
#[derive(Debug, Clone, Serialize)]
pub struct Page {
    /// Rows on this page.
    pub rows: Vec<Row>,
    /// Total rows matching the query.
    pub total: u64,
}

/// A model the admin can list and edit.
///
/// [`crate::SeaOrmResource`] implements this for any SeaORM entity. Implement it yourself to
/// expose something else (another ORM, a remote API) through the same UI.
#[async_trait]
pub trait Resource: Send + Sync {
    /// URL segment, unique per admin.
    fn slug(&self) -> &str;
    /// Name shown in the UI.
    fn label(&self) -> &str;
    /// What one record is called (default: the same as [`label`](Self::label)).
    fn singular(&self) -> &str {
        self.label()
    }
    /// Column metadata, in display order.
    fn fields(&self) -> &[Field];
    /// UI options for this model.
    fn options(&self) -> &ModelOptions;

    /// Returns one page of rows.
    async fn list(&self, query: &ListQuery) -> Result<Page, AdminError>;
    /// Returns the row with primary key `id`, if it exists.
    async fn get(&self, id: &str) -> Result<Option<Row>, AdminError>;
    /// Returns the rows with these primary keys, in any order, leaving out those that do not
    /// exist. Used to show what foreign keys point to.
    ///
    /// The default asks for them one by one; override it if they can be fetched together.
    async fn get_many(&self, ids: &[String]) -> Result<Vec<Row>, AdminError> {
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            rows.extend(self.get(id).await?);
        }
        Ok(rows)
    }
    /// Up to `limit` distinct non-empty values of column `field`, in order, for a list filter.
    /// The default offers none, so the filter is left out.
    async fn distinct(&self, _field: &str, _limit: u64) -> Result<Vec<String>, AdminError> {
        Ok(Vec::new())
    }
    /// Inserts a row and returns it as stored (`None` if it cannot be read back by id).
    async fn create(&self, input: &Input) -> Result<Option<Row>, AdminError>;
    /// Updates the row with primary key `id`.
    async fn update(&self, id: &str, input: &Input, mode: WriteMode) -> Result<(), AdminError>;
    /// Deletes the row with primary key `id`.
    async fn delete(&self, id: &str) -> Result<(), AdminError>;
    /// Seals again, with the first encryption key, every value of an encrypted field
    /// ([`ModelOptions::encrypted_fields`]) sealed with another key or not at all, and
    /// returns how many it rewrote. The `reencrypt` command runs it.
    ///
    /// The default rewrites nothing.
    async fn reencrypt(&self) -> Result<u64, AdminError> {
        Ok(0)
    }

    /// The many-to-many fields. Rows from [`Resource::list`] and [`Resource::get`] hold each
    /// as a list of ids, and [`Input`] sets one with a JSON array of ids.
    ///
    /// The default has none.
    fn links(&self) -> Vec<LinkField> {
        Vec::new()
    }

    /// Every row, for the `dump` command: each column as stored (encrypted values still
    /// sealed, hidden fields included), and each many-to-many field as a list of ids.
    ///
    /// The default reads [`Resource::list`] page by page.
    async fn dump(&self) -> Result<Vec<Row>, AdminError> {
        const PER_PAGE: u64 = 500;
        let mut rows = Vec::new();
        let mut query = ListQuery::first(PER_PAGE);
        loop {
            let page = self.list(&query).await?;
            let last = (page.rows.len() as u64) < PER_PAGE
                || rows.len() as u64 + page.rows.len() as u64 >= page.total;
            rows.extend(page.rows);
            if last {
                return Ok(rows);
            }
            query.page += 1;
        }
    }

    /// Writes rows from [`Resource::dump`], for the `load` command: a row whose primary key
    /// exists replaces it, the others are added with their keys. Many-to-many fields are left
    /// for [`Resource::load_links`], once every model's rows are in. Returns how many rows
    /// were added and how many replaced.
    ///
    /// `txn` is the transaction the whole load runs in. The default writes through
    /// [`Resource::create`] and [`Resource::update`] instead, outside it, so what they check
    /// and refuse applies.
    async fn load(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        rows: &[Row],
    ) -> Result<Loaded, AdminError> {
        let _ = txn;
        let links: Vec<String> = self.links().into_iter().map(|l| l.name).collect();
        let pk = self
            .fields()
            .iter()
            .find(|f| f.primary_key)
            .map(|f| f.name.clone())
            .ok_or_else(|| {
                AdminError::Unsupported(format!("`{}` has no primary key to load by", self.slug()))
            })?;
        let mut loaded = Loaded::default();
        for row in rows {
            let input: Input = row
                .iter()
                .filter(|(name, _)| !links.contains(name))
                .map(|(name, value)| (name.clone(), crate::dump::text(value)))
                .collect();
            let id = crate::dump::text(row.get(&pk).unwrap_or(&serde_json::Value::Null))
                .unwrap_or_default();
            if !id.is_empty() && self.get(&id).await?.is_some() {
                self.update(&id, &input, WriteMode::Replace).await?;
                loaded.replaced += 1;
            } else {
                self.create(&input).await?;
                loaded.added += 1;
            }
        }
        Ok(loaded)
    }

    /// Sets the many-to-many fields of rows written by [`Resource::load`].
    ///
    /// The default updates each row's links through [`Resource::update`].
    async fn load_links(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        rows: &[Row],
    ) -> Result<(), AdminError> {
        let _ = txn;
        let links: Vec<String> = self.links().into_iter().map(|l| l.name).collect();
        let Some(pk) = self.fields().iter().find(|f| f.primary_key) else {
            return Ok(());
        };
        if links.is_empty() {
            return Ok(());
        }
        for row in rows {
            let input: Input = row
                .iter()
                .filter(|(name, _)| links.contains(name))
                .map(|(name, value)| (name.clone(), Some(value.to_string())))
                .collect();
            let id = crate::dump::text(row.get(&pk.name).unwrap_or(&serde_json::Value::Null));
            if let (Some(id), false) = (id, input.is_empty()) {
                self.update(&id, &input, WriteMode::Patch).await?;
            }
        }
        Ok(())
    }
}

/// What [`Resource::load`] wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Loaded {
    /// Rows that were not there before.
    pub added: u64,
    /// Rows that replaced one with the same primary key.
    pub replaced: u64,
}

/// Turns `created_at` into `Created at`.
pub(crate) fn humanize(name: &str) -> String {
    let spaced = name.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => spaced,
    }
}
