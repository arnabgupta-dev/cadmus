//! Copying records between databases: the `dump` and `load` commands, and the admin's Data
//! page.
//!
//! A dump is one JSON document:
//!
//! ```json
//! { "cadmus_dump": 1, "models": [ { "model": "plan", "rows": [ { "id": 1, ... } ] } ] }
//! ```
//!
//! Models come in an order where each comes after those its foreign keys point to, which is
//! also the order they are loaded in.

use std::collections::BTreeSet;
use std::sync::Arc;

use sea_orm::{DatabaseConnection, TransactionTrait};
use serde_json::{Value, json};

use crate::error::AdminError;
use crate::resource::{Loaded, Resource, Row};

/// The version of the document format, in its `cadmus_dump` key.
const FORMAT: u64 = 1;

/// A JSON value as the text a form would send, `None` for null: strings as they are, other
/// values as JSON.
pub(crate) fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// The models named, or all of them, ordered so that each comes after the models its
/// foreign keys point to (a cycle keeps the order they were added to the app in).
///
/// # Errors
/// [`AdminError::Config`] for a name that is not a model.
pub(crate) fn ordered(
    resources: &[Arc<dyn Resource>],
    names: &[String],
) -> Result<Vec<Arc<dyn Resource>>, AdminError> {
    for name in names {
        if !resources.iter().any(|r| r.slug() == name) {
            return Err(unknown(name, resources));
        }
    }
    let mut left: Vec<Arc<dyn Resource>> = resources
        .iter()
        .filter(|r| names.is_empty() || names.iter().any(|n| n == r.slug()))
        .cloned()
        .collect();
    let chosen: BTreeSet<String> = left.iter().map(|r| r.slug().to_owned()).collect();
    let mut out: Vec<Arc<dyn Resource>> = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let placed: BTreeSet<String> = out.iter().map(|r| r.slug().to_owned()).collect();
        let ready = left.iter().position(|r| {
            r.fields().iter().all(|f| match &f.reference {
                Some(target) => {
                    target.model == r.slug()
                        || !chosen.contains(&target.model)
                        || placed.contains(&target.model)
                }
                None => true,
            })
        });
        out.push(left.remove(ready.unwrap_or(0)));
    }
    Ok(out)
}

fn unknown(name: &str, resources: &[Arc<dyn Resource>]) -> AdminError {
    let known: Vec<&str> = resources.iter().map(|r| r.slug()).collect();
    AdminError::Config(format!(
        "there is no model `{name}`; the models are: {}",
        known.join(", ")
    ))
}

/// The dump of these models (all of them if `names` is empty).
///
/// # Errors
/// [`AdminError::Config`] for a name that is not a model, or what reading a model returns.
pub(crate) async fn dump(
    resources: &[Arc<dyn Resource>],
    names: &[String],
) -> Result<Value, AdminError> {
    let mut models = Vec::new();
    for resource in ordered(resources, names)? {
        let rows = resource.dump().await?;
        models.push(json!({ "model": resource.slug(), "rows": rows }));
    }
    Ok(json!({ "cadmus_dump": FORMAT, "models": models }))
}

/// What a load wrote to one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelLoaded {
    pub(crate) model: String,
    pub(crate) loaded: Loaded,
}

/// A model and the rows a dump has for it.
type ModelRows = (Arc<dyn Resource>, Vec<Row>);

/// The rows of each model in a dump, checked against the app's models.
fn parse(
    resources: &[Arc<dyn Resource>],
    document: &Value,
) -> Result<Vec<ModelRows>, AdminError> {
    let bad = |message: String| AdminError::BadInput {
        field: "dump".into(),
        message,
    };
    match document.get("cadmus_dump").and_then(Value::as_u64) {
        Some(FORMAT) => {}
        Some(other) => {
            return Err(bad(format!(
                "this dump is in format {other}; this version of Cadmus reads format {FORMAT}"
            )));
        }
        None => return Err(bad("this is not a dump made by `dump`".into())),
    }
    let entries = document
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("the dump has no `models` list".into()))?;
    let mut found: Vec<(String, Vec<Row>)> = Vec::new();
    for entry in entries {
        let name = entry
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("an entry of `models` has no `model` name".into()))?;
        let resource = resources
            .iter()
            .find(|r| r.slug() == name)
            .ok_or_else(|| unknown(name, resources))?;
        let mut known: BTreeSet<&str> = resource.fields().iter().map(|f| f.name.as_str()).collect();
        let links = resource.links();
        known.extend(links.iter().map(|l| l.name.as_str()));
        let mut rows = Vec::new();
        for row in entry
            .get("rows")
            .and_then(Value::as_array)
            .ok_or_else(|| bad(format!("`{name}` has no `rows` list")))?
        {
            let Value::Object(row) = row else {
                return Err(bad(format!("a row of `{name}` is not an object")));
            };
            if let Some(column) = row.keys().find(|k| !known.contains(k.as_str())) {
                return Err(bad(format!(
                    "`{name}` has no field `{column}` (was it renamed since the dump?)"
                )));
            }
            rows.push(row.clone());
        }
        match found.iter_mut().find(|(n, _)| n == name) {
            Some((_, existing)) => existing.extend(rows),
            None => found.push((name.to_owned(), rows)),
        }
    }
    let names: Vec<String> = found.iter().map(|(n, _)| n.clone()).collect();
    let mut out = Vec::new();
    for resource in ordered(resources, &names)? {
        if let Some(i) = found.iter().position(|(n, _)| n == resource.slug()) {
            let (_, rows) = found.swap_remove(i);
            out.push((resource, rows));
        }
    }
    Ok(out)
}

/// Writes a dump in one transaction: everything, or nothing if a row is refused. With
/// `check`, the transaction is rolled back at the end, so nothing is kept either way.
///
/// # Errors
/// [`AdminError::BadInput`] if the document is not a dump or names fields the models do
/// not have, [`AdminError::Config`] for a model the app does not have, and what writing a
/// row returns (with the model it belongs to).
pub(crate) async fn load(
    db: &DatabaseConnection,
    resources: &[Arc<dyn Resource>],
    document: &Value,
    check: bool,
) -> Result<Vec<ModelLoaded>, AdminError> {
    let models = parse(resources, document)?;
    let txn = db.begin().await?;
    let mut report = Vec::new();
    for (resource, rows) in &models {
        let loaded = resource
            .load(&txn, rows)
            .await
            .map_err(|e| in_model(resource.slug(), e))?;
        report.push(ModelLoaded {
            model: resource.slug().to_owned(),
            loaded,
        });
    }
    for (resource, rows) in &models {
        resource
            .load_links(&txn, rows)
            .await
            .map_err(|e| in_model(resource.slug(), e))?;
    }
    if check {
        txn.rollback().await?;
    } else {
        txn.commit().await?;
    }
    Ok(report)
}

/// Says which model a refused row belongs to.
fn in_model(model: &str, error: AdminError) -> AdminError {
    match error {
        AdminError::BadInput { field, message } => AdminError::BadInput {
            field: format!("{model}.{field}"),
            message,
        },
        AdminError::Db(e) => AdminError::Config(format!("loading `{model}`: {e}")),
        other => other,
    }
}

/// A one-line account of a load, for the command and the admin.
pub(crate) fn summary(report: &[ModelLoaded]) -> Vec<String> {
    report
        .iter()
        .map(|m| {
            format!(
                "{}: {} added, {} replaced",
                m.model, m.loaded.added, m.loaded.replaced
            )
        })
        .collect()
}
