//! The admin's pages of the audit log: a record's History, and the superusers' Audit log of
//! every change.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Html;
use axum::routing::get;
use minijinja::context;
use minijinja::value::{Serde, Value};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
};
use serde::{Deserialize, Serialize};

use crate::AdminState;
use crate::access::Action;
use crate::audit::stored as entry;
use crate::auth::Session;
use crate::error::AdminError;
use crate::handlers::{owned_row, render};

type Shared = State<Arc<AdminState>>;

/// Entries per page.
const PER_PAGE: u64 = 50;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let b = &state.base;
    Router::new()
        .route(&format!("{b}/system/audit"), get(audit_log))
        .route(&format!("{b}/{{model}}/{{id}}/history"), get(history))
        .with_state(state)
}

fn log(state: &AdminState) -> Result<&DatabaseConnection, AdminError> {
    state
        .audit
        .as_ref()
        .ok_or_else(|| AdminError::NotFound("the audit log is off".into()))
}

/// One changed field.
#[derive(Serialize)]
struct ChangeView {
    field: String,
    before: String,
    after: String,
}

/// An entry, as the pages show it.
#[derive(Serialize)]
pub(crate) struct EntryView {
    at: String,
    username: Option<String>,
    /// The member of staff signed in as `username` who made it, if one did.
    impersonator: Option<String>,
    via: String,
    action: String,
    model: String,
    model_label: String,
    object_id: String,
    label: String,
    /// The record's page, if its model is registered.
    link: Option<String>,
    changes: Vec<ChangeView>,
}

fn shown(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items.iter().map(shown).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// How the pages name the fields of accounts and groups.
fn account_field(field: &str) -> Option<&'static str> {
    Some(match field {
        "username" => "Username",
        "email" => "Email",
        "first_name" => "First name",
        "last_name" => "Last name",
        "phone" => "Phone",
        "is_active" => "Active",
        "is_staff" => "Staff",
        "is_superuser" => "Superuser",
        "two_factor" => "Two-factor login",
        "groups" => "Groups",
        "permissions" => "Permissions",
        "password" => "Password",
        "name" => "Name",
        _ => return None,
    })
}

pub(crate) fn entry_view(state: &AdminState, entry: entry::Model) -> EntryView {
    let resource = state.resource(&entry.model).ok();
    let label_of = |field: &str| {
        if let Some(resource) = resource {
            if let Some(f) = resource.fields().iter().find(|f| f.name == field) {
                return f.label.clone();
            }
            if let Some(link) = resource.links().into_iter().find(|l| l.name == field) {
                return link.label;
            }
            return field.to_owned();
        }
        account_field(field).map_or_else(|| field.to_owned(), str::to_owned)
    };
    let changes = match serde_json::from_str::<serde_json::Value>(&entry.changes) {
        Ok(serde_json::Value::Object(map)) => map
            .iter()
            .map(|(field, pair)| {
                let side = |i: usize| pair.get(i).map(shown).unwrap_or_default();
                ChangeView {
                    field: label_of(field),
                    before: side(0),
                    after: side(1),
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    EntryView {
        at: entry.at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        username: entry.username,
        impersonator: entry.impersonator,
        via: entry.via,
        link: if entry.action == "delete" {
            None
        } else if resource.is_some() {
            Some(format!(
                "{}/{}/{}",
                state.base,
                entry.model,
                encode(&entry.object_id)
            ))
        } else {
            let page = match entry.model.as_str() {
                "auth_user" => Some("users"),
                "auth_group" => Some("groups"),
                _ => None,
            };
            page.filter(|_| state.accounts.is_some())
                .map(|page| format!("{}/auth/{page}/{}", state.base, encode(&entry.object_id)))
        },
        model_label: match (resource, entry.model.as_str()) {
            (Some(r), _) => r.label().to_owned(),
            (None, "auth_user") => "User".to_owned(),
            (None, "auth_group") => "Group".to_owned(),
            (None, crate::login_log::MODEL) => "Login".to_owned(),
            (None, other) => other.to_owned(),
        },
        model: entry.model,
        object_id: entry.object_id,
        action: entry.action,
        label: entry.label,
        changes,
    }
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

/// One page of entries matching `select`, newest first.
async fn page_of(
    state: &AdminState,
    db: &DatabaseConnection,
    select: sea_orm::Select<entry::Entity>,
    page: Option<u64>,
) -> Result<(Vec<EntryView>, u64, u64), AdminError> {
    let paginator = select
        .order_by_desc(entry::Column::Id)
        .paginate(db, PER_PAGE);
    let pages = paginator.num_pages().await?.max(1);
    let page = page.unwrap_or(1).clamp(1, pages);
    let entries = paginator
        .fetch_page(page - 1)
        .await?
        .into_iter()
        .map(|e| entry_view(state, e))
        .collect();
    Ok((entries, page, pages))
}

/// Every change, for superusers, by model and account.
async fn audit_log(
    State(state): Shared,
    session: Session,
    Query(query): Query<LogQuery>,
) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    let db = log(&state)?;
    let model = query.model.filter(|m| !m.is_empty());
    let user = query.user.filter(|u| !u.trim().is_empty());
    let mut select = entry::Entity::find();
    if let Some(model) = &model {
        select = select.filter(entry::Column::Model.eq(model.as_str()));
    }
    if let Some(user) = &user {
        // What a member of staff did while signed in as others is theirs too.
        select = select.filter(
            sea_orm::Condition::any()
                .add(entry::Column::Username.eq(user.trim()))
                .add(entry::Column::Impersonator.eq(user.trim())),
        );
    }
    let (entries, page, pages) = page_of(&state, db, select, query.page).await?;
    let models: Vec<(String, String)> = state
        .resources
        .iter()
        .filter(|r| !r.options().not_audited)
        .map(|r| (r.slug().to_owned(), r.label().to_owned()))
        .chain(
            state
                .accounts
                .is_some()
                .then(|| {
                    [
                        ("auth_user".to_owned(), "Users".to_owned()),
                        ("auth_group".to_owned(), "Groups".to_owned()),
                    ]
                })
                .into_iter()
                .flatten(),
        )
        .chain([(crate::login_log::MODEL.to_owned(), "Logins".to_owned())])
        .collect();
    let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let mut filter_qs = String::new();
    if let Some(model) = &model {
        filter_qs.push_str(&format!("model={}&", encode(model)));
    }
    if let Some(user) = &user {
        filter_qs.push_str(&format!("user={}&", encode(user.trim())));
    }
    render(
        &state,
        "audit.html",
        Some(&session),
        context! {
            section => "audit",
            whole_log => true,
            entries => Value::from(Serde(&entries)),
            page,
            pages,
            model_choices => Value::from(Serde(&models)),
            chosen_model => model,
            chosen_user => user,
            filter_qs,
        },
    )
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    page: Option<u64>,
}

/// A record's changes, for accounts that may view it; superusers also see those of a record
/// since deleted.
async fn history(
    State(state): Shared,
    session: Session,
    Path((model, id)): Path<(String, String)>,
    Query(query): Query<PageQuery>,
) -> Result<Html<String>, AdminError> {
    let db = log(&state)?;
    let resource = state.resource(&model)?.as_ref();
    session.require(&model, Action::View)?;
    let row = match owned_row(resource, &session, &id).await {
        Ok(row) => Some(row),
        Err(AdminError::NotFound(_)) if session.access.is_superuser() => None,
        Err(error) => return Err(error),
    };
    let select = entry::Entity::find()
        .filter(entry::Column::Model.eq(model.as_str()))
        .filter(entry::Column::ObjectId.eq(id.as_str()));
    let (entries, page, pages) = page_of(&state, db, select, query.page).await?;
    let label = row
        .as_ref()
        .map(|row| crate::handlers::record_title(resource, row, &id))
        .or_else(|| entries.first().map(|e| e.label.clone()))
        .unwrap_or_else(|| format!("{} #{id}", resource.singular()));
    render(
        &state,
        "audit.html",
        Some(&session),
        context! {
            section => resource.slug(),
            whole_log => false,
            model => Value::from(Serde(crate::handlers::NavModel::new(resource, &session))),
            id,
            exists => row.is_some(),
            label,
            entries => Value::from(Serde(&entries)),
            page,
            pages,
            filter_qs => "",
        },
    )
}
