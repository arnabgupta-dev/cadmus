//! The audit log: who changed what, and when.
//!
//! With [`crate::App::audit_log`] on, every row a model saves or deletes through the admin
//! or the REST API gets an entry, written in the same transaction as the change: the
//! account, where the change came from, and each changed field's value before and after.
//! Code of your own adds entries with [`record`], in its own transaction if it has one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use sea_orm::{ConnectionTrait, EntityTrait, Set};
use serde_json::Value;

use crate::acting::{Via, acting_user};
use crate::error::AdminError;
use crate::resource::Row;

/// The `audit_entry` table: one change to one record.
pub mod entry {
    use sea_orm::entity::prelude::*;

    /// The `audit_entry` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("audit_entry")
        }
    }

    /// One change to one record.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        /// Primary key; later entries have larger ones.
        #[sea_orm(primary_key)]
        pub id: i64,
        /// When the change was made.
        #[sea_orm(indexed)]
        pub at: DateTimeUtc,
        /// The account that made it; `None` for changes made by the app itself.
        pub username: Option<String>,
        /// Where it came from: `admin`, `api`, `api_key`, `app` or `system`. When a member
        /// of staff made it while signed in as the account, the audit log's pages and the
        /// history endpoint also name them.
        pub via: String,
        /// The model's slug, as in the admin's addresses (`post`), or `auth_user` and
        /// `auth_group` for accounts and groups.
        pub model: String,
        /// The record's id.
        #[sea_orm(indexed)]
        pub object_id: String,
        /// `create`, `update`, `delete`, or a name of your own.
        pub action: String,
        /// The record's name at the time.
        pub label: String,
        /// The changed fields, as a JSON object of `[before, after]` pairs.
        #[sea_orm(column_type = "Text")]
        pub changes: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The `audit_entry` table as it is stored, with the column [`entry::Model`] leaves out:
/// who was signed in as the account (added in 0.7.1).
pub(crate) mod stored {
    use sea_orm::entity::prelude::*;

    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("audit_entry")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(indexed)]
        pub at: DateTimeUtc,
        pub username: Option<String>,
        pub via: String,
        pub model: String,
        #[sea_orm(indexed)]
        pub object_id: String,
        pub action: String,
        pub label: String,
        #[sea_orm(column_type = "Text")]
        pub changes: String,
        /// The member of staff signed in as `username` who made the change, if one did.
        pub impersonator: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// What a hidden field's values are written as.
pub(crate) const HIDDEN: &str = "(hidden)";

/// Longest text kept for a value; longer ones are cut, ending with `…`.
const LONGEST: usize = 2000;

/// Whether an app's audit log is on, shared with the models it registers.
#[derive(Clone, Default)]
pub(crate) struct Switch(Arc<AtomicBool>);

impl Switch {
    pub(crate) fn turn_on(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_on(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// An entry for the audit log, written with [`record`].
///
/// ```ignore
/// let entry = cadmus::AuditEntry::new("invoice", invoice.id.to_string(), "settle")
///     .label(&invoice.number)
///     .change("status", "open", "settled");
/// cadmus::audit::record(&txn, entry).await?;
/// ```
#[derive(Clone, Debug)]
pub struct AuditEntry {
    model: String,
    object_id: String,
    action: String,
    label: String,
    changes: BTreeMap<String, (Value, Value)>,
}

impl AuditEntry {
    /// An entry for the record `object_id` of `model` (its slug, so the admin's History page
    /// for the record shows it), doing `action`: `create`, `update`, `delete` or a name of
    /// your own.
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        object_id: impl Into<String>,
        action: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            object_id: object_id.into(),
            action: action.into(),
            label: String::new(),
            changes: BTreeMap::new(),
        }
    }

    /// The record's name, as lists show it.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// A field that changed, with its value before and after (`null` for none).
    #[must_use]
    pub fn change(
        mut self,
        field: impl Into<String>,
        before: impl Into<Value>,
        after: impl Into<Value>,
    ) -> Self {
        self.changes.insert(
            field.into(),
            (shorten(before.into()), shorten(after.into())),
        );
        self
    }

    /// Whether the entry names no change.
    pub(crate) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

fn shorten(value: Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > LONGEST => Value::String(format!(
            "{}…",
            text.chars().take(LONGEST).collect::<String>()
        )),
        other => other,
    }
}

fn via_name(via: Option<Via>) -> &'static str {
    match via {
        Some(Via::Admin) => "admin",
        Some(Via::Api) => "api",
        Some(Via::ApiKey) => "api_key",
        Some(Via::App) => "app",
        None => "system",
    }
}

/// Writes `entry` to the audit log on `db`, which can be a transaction of yours, so the entry
/// is kept only if your change is. The account is the [`crate::acting_user`], if any, with
/// the member of staff signed in as it, if one is.
///
/// # Errors
/// [`AdminError::Db`] if the entry cannot be written, as when `migrate` has not yet added the
/// `audit_entry` table.
pub async fn record<C: ConnectionTrait>(db: &C, entry: AuditEntry) -> Result<(), AdminError> {
    let actor = acting_user();
    let username = actor.as_ref().map(|a| a.username.clone());
    let via = via_name(actor.as_ref().map(|a| a.via));
    let impersonator = actor.and_then(|a| a.impersonator);
    write(db, entry, username, via, impersonator).await
}

/// Like [`record`], for an entry made outside any account's request (a login): the account
/// and where it came from are given.
pub(crate) async fn record_as<C: ConnectionTrait>(
    db: &C,
    entry: AuditEntry,
    username: Option<&str>,
    via: &str,
) -> Result<(), AdminError> {
    write(db, entry, username.map(str::to_owned), via, None).await
}

async fn write<C: ConnectionTrait>(
    db: &C,
    entry: AuditEntry,
    username: Option<String>,
    via: &str,
    impersonator: Option<String>,
) -> Result<(), AdminError> {
    let changes: serde_json::Map<String, Value> = entry
        .changes
        .into_iter()
        .map(|(field, (before, after))| (field, Value::Array(vec![before, after])))
        .collect();
    let row = stored::ActiveModel {
        at: Set(Utc::now()),
        username: Set(username),
        via: Set(via.to_owned()),
        model: Set(entry.model),
        object_id: Set(entry.object_id),
        action: Set(entry.action),
        label: Set(entry.label),
        changes: Set(Value::Object(changes).to_string()),
        // Named only when there is one, so that entries are still written to a table that
        // `migrate` has yet to give the column.
        impersonator: impersonator.map_or(sea_orm::ActiveValue::NotSet, |who| Set(Some(who))),
        ..Default::default()
    };
    // Not `insert`, which would read the whole row back, column included.
    stored::Entity::insert(row).exec(db).await?;
    Ok(())
}

/// How many entries one statement of [`trim`] deletes at most, so that it never holds a
/// lock on the table for long.
const TRIM_BATCH: u64 = 5000;

/// Deletes the entries older than `kept`, a batch at a time, and returns how many.
pub(crate) async fn trim(
    db: &sea_orm::DatabaseConnection,
    kept: std::time::Duration,
) -> Result<u64, AdminError> {
    use sea_orm::{ColumnTrait, QueryFilter, QueryOrder, QuerySelect};
    let cutoff = Utc::now()
        - chrono::Duration::from_std(kept).unwrap_or_else(|_| chrono::Duration::days(36_500));
    let mut deleted = 0;
    loop {
        let ids: Vec<i64> = entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .filter(entry::Column::At.lt(cutoff))
            .order_by_asc(entry::Column::Id)
            .limit(TRIM_BATCH)
            .into_tuple()
            .all(db)
            .await?;
        let full = ids.len() as u64 == TRIM_BATCH;
        if ids.is_empty() {
            break;
        }
        deleted += entry::Entity::delete_many()
            .filter(entry::Column::Id.is_in(ids))
            .exec(db)
            .await?
            .rows_affected;
        if !full {
            break;
        }
    }
    if deleted > 0 {
        tracing::info!(deleted, "audit log entries past their time deleted");
    }
    Ok(deleted)
}

/// The fields that differ between `before` and `after` (either missing for a new or deleted
/// record), with `hidden` fields' values left out.
pub(crate) fn changes(
    mut entry: AuditEntry,
    before: Option<&Row>,
    after: Option<&Row>,
    hidden: &[String],
) -> AuditEntry {
    let empty = Row::new();
    let (old, new) = (before.unwrap_or(&empty), after.unwrap_or(&empty));
    let mut names: Vec<&String> = old.keys().chain(new.keys()).collect();
    names.sort();
    names.dedup();
    for name in names {
        let (a, b) = (
            old.get(name).cloned().unwrap_or(Value::Null),
            new.get(name).cloned().unwrap_or(Value::Null),
        );
        if same(&a, &b) {
            continue;
        }
        entry = if hidden.contains(name) {
            let shown = |v: &Value| {
                if v.is_null() {
                    Value::Null
                } else {
                    Value::from(HIDDEN)
                }
            };
            entry.change(name.clone(), shown(&a), shown(&b))
        } else {
            entry.change(name.clone(), a, b)
        };
    }
    entry
}

/// Whether two values are the same, reading numbers written as text (decimals) and lists of
/// ids in any order alike.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            let key = |items: &Vec<Value>| {
                let mut texts: Vec<String> = items.iter().map(text).collect();
                texts.sort();
                texts
            };
            key(x) == key(y)
        }
        _ => text(a) == text(b) && a.is_null() == b.is_null(),
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(value: Value) -> Row {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn only_changed_fields_are_kept_and_hidden_ones_without_values() {
        let before =
            row(json!({ "id": 1, "title": "a", "secret": "x", "tags": [1, 2], "n": "1.50" }));
        let after =
            row(json!({ "id": 1, "title": "b", "secret": "y", "tags": ["2", "1"], "n": "1.50" }));
        let entry = changes(
            AuditEntry::new("post", "1", "update"),
            Some(&before),
            Some(&after),
            &["secret".to_owned()],
        );
        assert_eq!(
            entry.changes.into_iter().collect::<Vec<_>>(),
            [
                ("secret".to_owned(), (json!(HIDDEN), json!(HIDDEN))),
                ("title".to_owned(), (json!("a"), json!("b"))),
            ]
        );
    }

    #[test]
    fn a_new_record_has_every_field_and_long_texts_are_cut() {
        let long = "x".repeat(LONGEST + 10);
        let after = row(json!({ "id": 7, "body": long, "note": null }));
        let entry = changes(
            AuditEntry::new("post", "7", "create"),
            None,
            Some(&after),
            &[],
        );
        assert_eq!(
            entry.changes.len(),
            2,
            "a null that stays null is no change"
        );
        let body = &entry.changes["body"].1;
        assert_eq!(body.as_str().unwrap().chars().count(), LONGEST + 1);
        assert!(body.as_str().unwrap().ends_with('…'));
    }
}
