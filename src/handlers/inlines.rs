//! Inlines: rows of another model that point to a record, edited in a table inside the
//! record's form (see [`crate::Inline`]).
//!
//! Their inputs are named `inline.<k>.<n>.<column>`, `<k>` counting the record's inlines and
//! `<n>` the rows of one, so they never mix with the record's own columns, whose names have
//! no dots. Each row also has `inline.<k>.<n>.#id` (an existing row), `.#edit` (its inputs
//! were on the form) and `.#delete`.
//!
//! Every row is checked before the record is saved: that the account may do what the row asks
//! of the other model, and that an existing row is one of the record's own. Then the record is
//! saved, then the rows one by one, through the other model, so its hooks and checks apply. A
//! row the other model refuses is shown again with its error; the others are saved.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::Serialize;

use super::{
    Choice, FormData, Search, display, form_fields, input_value, locked_error, owned_row, pk_name,
    scoped, search_labels, stamp_owner, visible_fields,
};
use crate::AdminState;
use crate::access::Action;
use crate::auth::Session;
use crate::error::AdminError;
use crate::resource::{
    Field, FieldKind, Filter, FilterOp, Inline, Input, ListQuery, Resource, WriteMode,
};

/// How many rows an inline shows.
const SHOWN_ROWS: u64 = 50;
/// What every inline input name starts with.
const PREFIX: &str = "inline.";

/// An inline, checked against the models.
pub(super) struct Resolved<'a> {
    index: usize,
    child: &'a dyn Resource,
    /// The child's column pointing to the record.
    fk: &'a str,
    fields: Vec<&'a Field>,
    extra: usize,
    label: String,
}

/// Checks an inline of `parent` against the registered models.
pub(super) fn resolve<'a>(
    resources: &'a [Arc<dyn Resource>],
    parent: &dyn Resource,
    index: usize,
    inline: &'a Inline,
) -> Result<Resolved<'a>, AdminError> {
    let error = |message: String| {
        AdminError::Config(format!(
            "model `{}`, inline `{}`: {message}",
            parent.slug(),
            inline.model
        ))
    };
    let child = resources
        .iter()
        .map(AsRef::as_ref)
        .find(|r| r.slug() == inline.model)
        .ok_or_else(|| error("no model has this name".into()))?;
    let (Some(parent_pk), Some(_)) = (pk_name(parent), pk_name(child)) else {
        return Err(error("both models need a single-column primary key".into()));
    };
    let pointing: Vec<&Field> = visible_fields(child)
        .filter(|f| {
            f.reference
                .as_ref()
                .is_some_and(|r| r.model == parent.slug() && r.column == parent_pk)
        })
        .collect();
    let fk = match &inline.via {
        Some(via) => pointing
            .iter()
            .find(|f| &f.name == via)
            .ok_or_else(|| error(format!("`{via}` is not a column pointing to this model")))?,
        None => match pointing.as_slice() {
            [only] => only,
            [] => return Err(error("none of its columns points to this model".into())),
            _ => {
                return Err(error(
                    "more than one of its columns points to this model; choose one with `via`"
                        .into(),
                ));
            }
        },
    };
    let shown = |f: &Field| {
        !f.primary_key
            && f.name != fk.name
            && f.kind != FieldKind::Html
            && !child.options().file_fields.contains(&f.name)
    };
    let fields: Vec<&Field> = if inline.fields.is_empty() {
        visible_fields(child)
            .filter(|f| shown(f) && f.editable && !f.auto)
            .collect()
    } else {
        let mut fields = Vec::new();
        for name in &inline.fields {
            let field = visible_fields(child)
                .find(|f| &f.name == name)
                .ok_or_else(|| error(format!("no column `{name}` (or it is hidden)")))?;
            if !shown(field) {
                return Err(error(format!(
                    "`{name}` cannot be edited here: the primary key, the column pointing to \
                     this model, rich text and files are left out of inlines"
                )));
            }
            fields.push(field);
        }
        fields
    };
    Ok(Resolved {
        index,
        child,
        fk: &fk.name,
        fields,
        extra: inline.extra,
        label: inline
            .label
            .clone()
            .unwrap_or_else(|| child.label().to_owned()),
    })
}

/// Checks every model's inlines, when the admin is built.
pub(crate) fn check(resources: &[Arc<dyn Resource>]) -> Result<(), AdminError> {
    for parent in resources {
        for (index, inline) in parent.options().inlines.iter().enumerate() {
            resolve(resources, parent.as_ref(), index, inline)?;
        }
    }
    Ok(())
}

/// The `(model, column)` pairs of `parent`'s inlines, which its related lists leave out.
pub(super) fn pairs(state: &AdminState, parent: &dyn Resource) -> Vec<(String, String)> {
    parent
        .options()
        .inlines
        .iter()
        .enumerate()
        .filter_map(|(index, inline)| resolve(&state.resources, parent, index, inline).ok())
        .map(|r| (r.child.slug().to_owned(), r.fk.to_owned()))
        .collect()
}

// ---- what was typed ---------------------------------------------------------------------------

/// One row of an inline as the form sent it.
#[derive(Debug, Default, Clone)]
struct Typed {
    id: Option<String>,
    values: HashMap<String, String>,
    /// Its inputs were on the form; an unticked checkbox among them means `false`.
    edited: bool,
    delete: bool,
    error: Option<String>,
}

impl Typed {
    /// Whether a new row was left empty.
    fn is_blank(&self) -> bool {
        self.values
            .values()
            .all(|v| v.trim().is_empty() || v == "false")
    }
}

/// The inline rows of a form, by inline and row number.
fn typed_rows(form: &FormData) -> BTreeMap<usize, BTreeMap<usize, Typed>> {
    let mut rows: BTreeMap<usize, BTreeMap<usize, Typed>> = BTreeMap::new();
    for (name, value) in form {
        let Some(rest) = name.strip_prefix(PREFIX) else {
            continue;
        };
        let mut parts = rest.splitn(3, '.');
        let (Some(k), Some(n), Some(column)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(k), Ok(n)) = (k.parse(), n.parse()) else {
            continue;
        };
        let row = rows.entry(k).or_default().entry(n).or_default();
        match column {
            "#id" => row.id = Some(value.clone()).filter(|id| !id.is_empty()),
            "#edit" => row.edited = true,
            "#delete" => row.delete = value == "true",
            column => {
                row.values.insert(column.to_owned(), value.clone());
            }
        }
    }
    rows
}

/// Whether a form field's name belongs to an inline, not to the record.
pub(super) fn is_inline_input(name: &str) -> bool {
    name.starts_with(PREFIX)
}

/// The inline rows to show again as they were typed, when a form comes back.
#[derive(Default)]
pub(crate) struct Echo {
    rows: BTreeMap<usize, BTreeMap<usize, Typed>>,
    /// Every row as typed, since nothing was saved; otherwise only the rows that failed.
    all: bool,
}

impl Echo {
    /// Every row as typed: the record was refused, so none of them was saved.
    pub(super) fn unsaved(form: &FormData) -> Self {
        Self {
            rows: typed_rows(form),
            all: true,
        }
    }
}

// ---- showing them -----------------------------------------------------------------------------

#[derive(Serialize)]
pub(super) struct InlineView {
    index: usize,
    label: String,
    model: String,
    columns: Vec<ColumnView>,
    rows: Vec<RowView>,
    total: u64,
    /// The list's query string for the record's rows, for "See all".
    query: String,
    can_delete: bool,
}

#[derive(Serialize)]
struct ColumnView {
    label: String,
    required: bool,
}

#[derive(Serialize)]
struct RowView {
    n: usize,
    id: Option<String>,
    /// Its inputs can be changed.
    editable: bool,
    deletable: bool,
    delete: bool,
    cells: Vec<CellView>,
    error: Option<String>,
}

#[derive(Serialize)]
struct CellView {
    name: String,
    label: String,
    kind: FieldKind,
    value: String,
    readonly: bool,
    required: bool,
    choices: Option<Vec<Choice>>,
    /// A search box, if the column points to more rows than a dropdown lists.
    search: Option<Search>,
}

/// The inline tables of `parent`'s form: of the record `parent_id`, or of a new one.
pub(super) async fn views(
    state: &AdminState,
    session: &Session,
    parent: &dyn Resource,
    parent_id: Option<&str>,
    echo: Option<&Echo>,
    can_save: bool,
) -> Result<Vec<InlineView>, AdminError> {
    let mut views = Vec::new();
    for (index, inline) in parent.options().inlines.iter().enumerate() {
        let r = resolve(&state.resources, parent, index, inline)?;
        let slug = r.child.slug();
        if !session.can(slug, Action::View) {
            continue;
        }
        let can = |action| can_save && session.can(slug, action);
        let (can_change, can_add, can_delete) =
            (can(Action::Change), can(Action::Add), can(Action::Delete));
        // A blank row, once, for the dropdowns of other foreign keys and what is read-only.
        let template = form_fields(state, session, r.child, None, true).await?;
        let template: HashMap<&str, &super::FormField<'_>> =
            template.iter().map(|f| (f.name, f)).collect();
        let columns = r
            .fields
            .iter()
            .map(|f| ColumnView {
                label: f.label.clone(),
                required: template.get(f.name.as_str()).is_some_and(|t| t.required),
            })
            .collect();
        let cells = |values: &dyn Fn(&Field) -> String, editable: bool| -> Vec<CellView> {
            r.fields
                .iter()
                .map(|f| {
                    let value = values(f);
                    let base = template.get(f.name.as_str());
                    let choices = base.and_then(|t| t.choices.as_ref()).map(|choices| {
                        let mut choices: Vec<Choice> = choices
                            .iter()
                            .map(|c| Choice {
                                selected: c.value == value,
                                ..c.clone()
                            })
                            .collect();
                        if !value.is_empty() && !choices.iter().any(|c| c.selected) {
                            choices.push(Choice {
                                label: format!("{value} (not found)"),
                                value: value.clone(),
                                selected: true,
                            });
                        }
                        choices
                    });
                    CellView {
                        name: f.name.clone(),
                        label: f.label.clone(),
                        kind: f.kind,
                        readonly: !editable || base.is_none_or(|t| t.readonly),
                        required: base.is_some_and(|t| t.required),
                        search: base.and_then(|t| t.search.clone()),
                        value,
                        choices,
                    }
                })
                .collect()
        };
        let typed = echo.and_then(|e| e.rows.get(&index));
        let typed_existing =
            |id: &str| typed.and_then(|rows| rows.values().find(|t| t.id.as_deref() == Some(id)));
        let mut rows = Vec::new();
        let mut total = 0;
        if let Some(parent_id) = parent_id {
            let pk = pk_name(r.child).unwrap_or_default();
            let mut query = ListQuery::first(SHOWN_ROWS);
            query.filters.push(Filter {
                field: r.fk.to_owned(),
                op: FilterOp::Equal,
                value: parent_id.to_owned(),
            });
            let page = r
                .child
                .list(&scoped(query, r.child, session).await?)
                .await?;
            total = page.total;
            for row in &page.rows {
                let id = display(row.get(pk));
                let locked = r.child.options().is_locked(row);
                let editable = can_change && !locked;
                let shown_as_typed = typed_existing(&id)
                    .filter(|t| echo.is_some_and(|e| e.all) || t.error.is_some());
                let values = |f: &Field| match shown_as_typed.filter(|t| t.edited) {
                    Some(t) => t.values.get(&f.name).cloned().unwrap_or_else(|| {
                        if f.kind == FieldKind::Boolean {
                            "false".into()
                        } else {
                            input_value(f, row.get(&f.name))
                        }
                    }),
                    None => input_value(f, row.get(&f.name)),
                };
                rows.push(RowView {
                    n: rows.len(),
                    id: Some(id.clone()),
                    editable,
                    deletable: can_delete && !locked,
                    delete: shown_as_typed.is_some_and(|t| t.delete),
                    cells: cells(&values, editable),
                    error: shown_as_typed.and_then(|t| t.error.clone()),
                });
            }
        }
        if can_add {
            // New rows typed before, then empty ones.
            let again = typed.into_iter().flat_map(BTreeMap::values).filter(|t| {
                t.id.is_none()
                    && !t.is_blank()
                    && (echo.is_some_and(|e| e.all) || t.error.is_some())
            });
            for t in again {
                let values = |f: &Field| t.values.get(&f.name).cloned().unwrap_or_default();
                rows.push(RowView {
                    n: rows.len(),
                    id: None,
                    editable: true,
                    deletable: false,
                    delete: false,
                    cells: cells(&values, true),
                    error: t.error.clone(),
                });
            }
            for _ in 0..r.extra {
                let values = |_: &Field| String::new();
                rows.push(RowView {
                    n: rows.len(),
                    id: None,
                    editable: true,
                    deletable: false,
                    delete: false,
                    cells: cells(&values, true),
                    error: None,
                });
            }
        }
        name_pointed_rows(state, &mut rows).await?;
        let encode =
            |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        views.push(InlineView {
            index,
            label: r.label.clone(),
            model: slug.to_owned(),
            columns,
            rows,
            total,
            query: parent_id
                .map(|id| format!("{}={}", encode(r.fk), encode(id)))
                .unwrap_or_default(),
            can_delete,
        });
    }
    Ok(views)
}

/// Gives each search box in the table the name of the row its cell points to.
async fn name_pointed_rows(state: &AdminState, rows: &mut [RowView]) -> Result<(), AdminError> {
    let models: Vec<Option<String>> = match rows.first() {
        Some(first) => first
            .cells
            .iter()
            .map(|c| c.search.as_ref().map(|s| s.model.clone()))
            .collect(),
        None => return Ok(()),
    };
    for (column, model) in models.into_iter().enumerate() {
        let Some(model) = model else {
            continue;
        };
        let target = state.resource(&model)?.as_ref();
        let ids: Vec<String> = rows.iter().map(|r| r.cells[column].value.clone()).collect();
        let names: HashMap<String, String> =
            search_labels(target, &ids).await?.into_iter().collect();
        for row in rows.iter_mut() {
            let cell = &mut row.cells[column];
            if let Some(search) = cell.search.as_mut() {
                search.labels = names
                    .get(&cell.value)
                    .map(|name| vec![(cell.value.clone(), name.clone())])
                    .unwrap_or_default();
            }
        }
    }
    Ok(())
}

// ---- saving them ------------------------------------------------------------------------------

enum Change {
    Create(Input),
    Update(String, Input),
    Delete(String),
}

struct Step {
    inline: usize,
    n: usize,
    change: Change,
}

/// What the rows of a form ask for, checked: see [`plan`].
pub(super) struct Plan<'a> {
    inlines: Vec<Resolved<'a>>,
    steps: Vec<Step>,
}

impl Plan<'_> {
    pub(super) fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// Whether the account may write `field` of `child`, as the child's own form allows.
fn writable(child: &dyn Resource, session: &Session, field: &Field) -> bool {
    let options = child.options();
    field.editable
        && !field.auto
        && !options.readonly_fields.contains(&field.name)
        && !(options.owner_field.as_ref() == Some(&field.name) && !session.access.is_superuser())
}

/// Checks what the inline rows of `form` ask for before anything is saved: that this account
/// may add, change or delete rows of each model, and that every existing row named is one of
/// the record's own (`parent_id`; `None` for a new record, which has none). Rows left as they
/// were, and new rows left empty, ask for nothing.
pub(super) async fn plan<'a>(
    state: &'a AdminState,
    session: &Session,
    parent: &'a dyn Resource,
    parent_id: Option<&str>,
    form: &FormData,
) -> Result<Plan<'a>, AdminError> {
    let mut plan = Plan {
        inlines: Vec::new(),
        steps: Vec::new(),
    };
    for (k, rows) in typed_rows(form) {
        let inline = parent
            .options()
            .inlines
            .get(k)
            .ok_or_else(|| AdminError::BadInput {
                field: "form".into(),
                message: "the form names a table of rows this page does not have".into(),
            })?;
        let r = resolve(&state.resources, parent, k, inline)?;
        let child = r.child;
        session.require(child.slug(), Action::View)?;
        for (n, t) in rows {
            // The values of the row's columns that this account may set.
            let values = |current: Option<&crate::resource::Row>| -> Input {
                r.fields
                    .iter()
                    .filter(|f| writable(child, session, f))
                    .filter_map(|f| {
                        let typed = t.values.get(&f.name).cloned().or_else(|| {
                            (t.edited && f.kind == FieldKind::Boolean).then(|| "false".to_owned())
                        })?;
                        let unchanged = current.is_some_and(|row| {
                            input_value(f, row.get(&f.name)) == typed
                                || (f.kind == FieldKind::Boolean
                                    && super::boolean_value(
                                        row.get(&f.name).unwrap_or(&serde_json::Value::Null),
                                    ) == Some(typed == "true"))
                        });
                        (!unchanged).then(|| (f.name.clone(), Some(typed)))
                    })
                    .collect()
            };
            let Some(id) = t.id.clone() else {
                if t.is_blank() {
                    continue;
                }
                session.require(child.slug(), Action::Add)?;
                let mut input = values(None);
                stamp_owner(child, session, &mut input, true);
                // With the record it belongs to, where it is already saved.
                let mut judged = input.clone();
                if let Some(parent_id) = parent_id {
                    judged.insert(r.fk.to_owned(), Some(parent_id.to_owned()));
                }
                crate::handlers::check_new(child, session, &judged).await?;
                crate::handlers::check_references(state, child, session, &input, None).await?;
                plan.steps.push(Step {
                    inline: plan.inlines.len(),
                    n,
                    change: Change::Create(input),
                });
                continue;
            };
            // Only rows of this record: a row id is no way to reach other rows.
            let missing = || AdminError::NotFound(format!("{} `{id}`", child.slug()));
            let parent_id = parent_id.ok_or_else(missing)?;
            let row = owned_row(child, session, &id).await?;
            if display(row.get(r.fk)) != parent_id {
                return Err(missing());
            }
            let locked = child.options().is_locked(&row);
            if t.delete {
                session.require(child.slug(), Action::Delete)?;
                if locked {
                    return Err(locked_error());
                }
                crate::handlers::check_record(child, session, Action::Delete, &row).await?;
                plan.steps.push(Step {
                    inline: plan.inlines.len(),
                    n,
                    change: Change::Delete(id),
                });
                continue;
            }
            if !t.edited {
                continue;
            }
            let mut input = values(Some(&row));
            if input.is_empty() {
                continue;
            }
            session.require(child.slug(), Action::Change)?;
            if locked {
                return Err(locked_error());
            }
            crate::handlers::check_record(child, session, Action::Change, &row).await?;
            stamp_owner(child, session, &mut input, false);
            crate::handlers::check_change(child, session, &row, &input).await?;
            crate::handlers::check_references(state, child, session, &input, Some(&row)).await?;
            plan.steps.push(Step {
                inline: plan.inlines.len(),
                n,
                change: Change::Update(id, input),
            });
        }
        plan.inlines.push(r);
    }
    Ok(plan)
}

/// Saves the rows of a plan, now that the record `parent_id` is saved, and returns the rows
/// to show again: those the other model refused, with its reason. `Err` only for failures
/// that are not about a row's values.
pub(super) async fn apply(
    plan: Plan<'_>,
    session: &Session,
    parent_id: &str,
    form: &FormData,
) -> Result<Option<(Echo, String)>, AdminError> {
    let mut typed = typed_rows(form);
    let mut failed = BTreeMap::<usize, BTreeMap<usize, Typed>>::new();
    let mut reasons = Vec::new();
    for step in plan.steps {
        let r = &plan.inlines[step.inline];
        let child = r.child;
        let done = match step.change {
            Change::Create(mut input) => {
                input.insert(r.fk.to_owned(), Some(parent_id.to_owned()));
                let create = child.create(&input);
                crate::acting::scope(session, crate::acting::Via::Admin, create)
                    .await
                    .map(|_| ())
            }
            Change::Update(id, input) => {
                let update = child.update(&id, &input, WriteMode::Patch);
                crate::acting::scope(session, crate::acting::Via::Admin, update).await
            }
            Change::Delete(id) => {
                let delete = child.delete(&id);
                crate::acting::scope(session, crate::acting::Via::Admin, delete).await
            }
        };
        let reason = match done {
            Ok(()) => continue,
            Err(error @ (AdminError::BadInput { .. } | AdminError::Conflict(_))) => {
                crate::login::capitalised(&error.to_string())
            }
            Err(AdminError::Db(db)) => {
                tracing::warn!(model = child.slug(), error = %db, "inline row rejected by database");
                "The database rejected this row (check required and unique fields).".to_owned()
            }
            Err(other) => return Err(other),
        };
        let mut row = typed
            .get_mut(&r.index)
            .and_then(|rows| rows.remove(&step.n))
            .unwrap_or_default();
        reasons.push(format!("{}, row {}: {reason}", r.label, step.n + 1));
        row.error = Some(reason);
        failed.entry(r.index).or_default().insert(step.n, row);
    }
    if reasons.is_empty() {
        return Ok(None);
    }
    let message = format!(
        "Saved, except for {}: {}",
        if reasons.len() == 1 {
            "one row".to_owned()
        } else {
            format!("{} rows", reasons.len())
        },
        reasons.join(" ")
    );
    Ok(Some((
        Echo {
            rows: failed,
            all: false,
        },
        message,
    )))
}
