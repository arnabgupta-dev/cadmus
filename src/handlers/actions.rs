//! The pages of [`ModelAction`]s: their form or question, running them, and their results.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::{Value, context};
use serde::{Deserialize, Serialize};

use minijinja::value::Serde;

use super::{CSRF_FIELD, MAX_BULK, NavModel, Shared, owned_row, owner_filter, render, row_label};
use crate::AdminState;
use crate::actions::{ActionContext, ActionFieldKind, ModelAction};
use crate::auth::Session;
use crate::error::AdminError;
use crate::resource::Resource;

/// What a message travels as in the address after an action: sealed, so a crafted link
/// cannot put words on the page.
const MESSAGE_PURPOSE: &str = "admin-action-message";
const MESSAGE_SECS: u64 = 300;

#[derive(Serialize, Deserialize)]
struct MessageClaims {
    m: String,
    exp: u64,
}

/// The message to show for `?message=…`, if it is one an action left.
pub(crate) fn opened_message(state: &AdminState, sealed: Option<&str>) -> Option<String> {
    state
        .auth
        .open::<MessageClaims>(MESSAGE_PURPOSE, sealed?)
        .map(|claims| claims.m)
}

/// Where to go after an action: the list it was started from, or the record.
#[derive(Debug, Clone, Default)]
pub(crate) struct Back {
    /// The list's own query string, already cleaned.
    pub(crate) list: String,
    /// The record it was started from, if any.
    pub(crate) record: Option<String>,
}

impl Back {
    fn url(&self, state: &AdminState, model: &str) -> String {
        match &self.record {
            Some(id) => format!(
                "{}/{model}/{}",
                state.base,
                url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>()
            ),
            None if self.list.is_empty() => format!("{}/{model}", state.base),
            None => format!("{}/{model}?{}", state.base, self.list),
        }
    }

    fn with_message(&self, state: &AdminState, model: &str, message: &str) -> String {
        with_message(state, &self.url(state, model), message)
    }
}

/// `url` with `message` sealed into it, for the page there to show (see [`opened_message`]).
pub(crate) fn with_message(state: &AdminState, url: &str, message: &str) -> String {
    let claims = MessageClaims {
        m: message.to_owned(),
        exp: crate::auth::unix_now() + MESSAGE_SECS,
    };
    match state.auth.seal(MESSAGE_PURPOSE, &claims) {
        Ok(sealed) => {
            let separator = if url.contains('?') { '&' } else { '?' };
            format!("{url}{separator}message={sealed}")
        }
        Err(_) => url.to_owned(),
    }
}

/// The list's query string without what a redirect adds.
pub(crate) fn clean_back(raw: &str) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        if !matches!(
            key.as_ref(),
            "notice" | "done" | "n" | "failed" | "page" | "message"
        ) {
            query.append_pair(&key, &value);
        }
    }
    query.finish()
}

/// A model's actions this account may run, offered in one place.
pub(crate) fn offered<'a>(
    resource: &'a dyn Resource,
    session: &'a Session,
    place: fn(&ModelAction) -> bool,
) -> impl Iterator<Item = &'a ModelAction> {
    resource
        .options()
        .model_actions
        .iter()
        .filter(move |a| place(a) && session.has_permission(resource.slug(), &a.permission))
}

/// A button for an action, on a record's page or the list's.
#[derive(Serialize)]
pub(crate) struct ActionButton {
    name: String,
    label: String,
    danger: bool,
    /// Whether it opens the action's page first; otherwise it posts at once.
    asks: bool,
}

pub(crate) fn buttons(
    resource: &dyn Resource,
    session: &Session,
    place: fn(&ModelAction) -> bool,
) -> Vec<ActionButton> {
    offered(resource, session, place)
        .map(|a| ActionButton {
            name: a.name.clone(),
            label: a.label.clone(),
            danger: a.danger,
            asks: a.asks_first(),
        })
        .collect()
}

#[derive(Serialize)]
struct FieldView<'a> {
    name: &'a str,
    label: &'a str,
    kind: &'static str,
    required: bool,
    hint: Option<&'a str>,
    value: String,
    choices: &'a [String],
}

/// Shows an action's page: its question, the records it runs on and its fields.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn page(
    state: &AdminState,
    session: &Session,
    resource: &dyn Resource,
    action: &ModelAction,
    ids: &[String],
    back: &Back,
    values: &HashMap<String, String>,
    error: Option<String>,
) -> Result<Response, AdminError> {
    let fields: Vec<FieldView<'_>> = action
        .fields
        .iter()
        .map(|f| FieldView {
            name: &f.name,
            label: &f.label,
            kind: match f.kind {
                ActionFieldKind::Text => "text",
                ActionFieldKind::LongText => "long_text",
                ActionFieldKind::Integer => "integer",
                ActionFieldKind::Decimal => "decimal",
                ActionFieldKind::Boolean => "boolean",
                ActionFieldKind::Choice(_) => "choice",
            },
            required: f.required,
            hint: f.hint.as_deref(),
            value: values
                .get(&f.name)
                .cloned()
                .or_else(|| f.default.clone())
                .unwrap_or_default(),
            choices: match &f.kind {
                ActionFieldKind::Choice(choices) => choices,
                _ => &[],
            },
        })
        .collect();
    // Name the records, as far as a short list goes.
    let shown: Vec<String> = ids.iter().take(20).cloned().collect();
    let labels: Vec<String> = resource
        .get_many(&shown)
        .await?
        .iter()
        .map(|row| row_label(resource, row))
        .collect();
    let subject = match ids.len() {
        0 => format!("For all of {}.", resource.label()),
        1 => "For this record:".to_owned(),
        n => format!("For {n} selected records:"),
    };
    let html = render(
        state,
        "action.html",
        Some(session),
        context! {
            section => resource.slug(),
            model => Value::from(Serde(NavModel::new(resource, session))),
            action => context! {
                name => &action.name,
                label => &action.label,
                confirm => &action.confirm,
                danger => action.danger,
            },
            subject,
            labels,
            more => ids.len().saturating_sub(shown.len()),
            ids => Value::from(Serde(ids)),
            back => &back.list,
            record => &back.record,
            cancel => back.url(state, resource.slug()),
            fields => Value::from(Serde(fields)),
            error,
        },
    )?;
    Ok(html.into_response())
}

/// Runs `action` on `ids` for this account, and answers with its results.
pub(crate) async fn run(
    state: &AdminState,
    session: &Session,
    resource: &dyn Resource,
    action: &ModelAction,
    ids: Vec<String>,
    values: HashMap<String, String>,
    back: Back,
) -> Result<Response, AdminError> {
    let model = resource.slug();
    let count = ids.len();
    let ctx = ActionContext {
        ids: ids.clone(),
        values: values.clone(),
        actor: crate::acting::Actor {
            username: session.username.clone(),
            access: session.access.clone(),
            via: crate::acting::Via::Admin,
            impersonator: session.impersonator().map(str::to_owned),
        },
    };
    let outcome = crate::acting::scope(session, crate::acting::Via::Admin, (action.run)(ctx)).await;
    match outcome {
        Ok(outcome) => {
            tracing::info!(%model, action = %action.name, rows = count, username = %session.username, "admin action");
            if let Some(result) = outcome.page {
                let html = render(
                    state,
                    "action_result.html",
                    Some(session),
                    context! {
                        section => model,
                        model => Value::from(Serde(NavModel::new(resource, session))),
                        action => &action.label,
                        result => Value::from(Serde(result)),
                        back => back.url(state, model),
                    },
                )?;
                return Ok(html.into_response());
            }
            let message = outcome.message.unwrap_or_else(|| match count {
                0 => format!("{}: done.", action.label),
                1 => format!("{}: done for 1 record.", action.label),
                n => format!("{}: done for {n} records.", action.label),
            });
            Ok(Redirect::to(&back.with_message(state, model, &message)).into_response())
        }
        // Something the person can fix: say so where they asked.
        Err(error @ (AdminError::BadInput { .. } | AdminError::Forbidden(_)))
            if action.asks_first() =>
        {
            let message = match &error {
                AdminError::BadInput { message, .. } => message.clone(),
                other => other.to_string(),
            };
            page(
                state,
                session,
                resource,
                action,
                &ids,
                &back,
                &values,
                Some(message),
            )
            .await
        }
        Err(AdminError::BadInput { message, .. } | AdminError::Forbidden(message)) => {
            let text = format!("{} did not run: {message}", action.label);
            Ok(Redirect::to(&back.with_message(state, model, &text)).into_response())
        }
        Err(other) => {
            tracing::error!(%model, action = %action.name, error = %other, "admin action failed");
            Err(other)
        }
    }
}

/// The records an action may run on: the ones asked for that this account may see, at most
/// [`MAX_BULK`], checked against where the action is offered.
async fn allowed_ids(
    resource: &dyn Resource,
    session: &Session,
    action: &ModelAction,
    mut ids: Vec<String>,
) -> Result<Vec<String>, AdminError> {
    ids.retain(|id| !id.is_empty());
    ids.sort();
    ids.dedup();
    let refuse = |message: &str| AdminError::BadInput {
        field: "ids".into(),
        message: message.to_owned(),
    };
    if ids.is_empty() && !action.list {
        return Err(refuse("choose the records to run it on"));
    }
    if !ids.is_empty() && !(action.on_selected_rows() || action.record) {
        return Err(refuse("this action runs on no record in particular"));
    }
    if ids.len() > 1 && !action.on_selected_rows() {
        return Err(refuse("this action runs on one record at a time"));
    }
    if ids.len() > MAX_BULK {
        return Err(refuse(&format!("at most {MAX_BULK} records at a time")));
    }
    // Rows of other accounts are left out, as if they had not been asked for; a record must
    // exist.
    if owner_filter(resource, session).is_some() || session.policy.is_some() || ids.len() == 1 {
        let mut kept = Vec::new();
        for id in ids {
            let Ok(row) = owned_row(resource, session, &id).await else {
                continue;
            };
            // An action changes its records, as far as the policy is concerned.
            if session
                .can_record(resource.slug(), crate::Action::Change, &row)
                .await?
            {
                kept.push(id);
            }
        }
        if kept.is_empty() {
            return Err(AdminError::NotFound("those records".into()));
        }
        ids = kept;
    }
    Ok(ids)
}

fn find<'a>(resource: &'a dyn Resource, name: &str) -> Result<&'a ModelAction, AdminError> {
    resource
        .options()
        .model_actions
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| AdminError::NotFound(format!("action `{name}`")))
}

#[derive(Deserialize)]
pub(crate) struct ActionQuery {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    back: Option<String>,
}

/// `GET <admin>/<model>/actions/<name>?id=…`: the action's page, from a button.
pub(crate) async fn show(
    State(state): Shared,
    session: Session,
    Path((model, name)): Path<(String, String)>,
    Query(query): Query<ActionQuery>,
) -> Result<Response, AdminError> {
    let resource = state.resource(&model)?.as_ref();
    let action = find(resource, &name)?;
    session.require_permission(&model, &action.permission)?;
    let ids = allowed_ids(
        resource,
        &session,
        action,
        query.id.clone().into_iter().collect(),
    )
    .await?;
    let back = Back {
        list: clean_back(query.back.as_deref().unwrap_or_default()),
        record: query.id.filter(|_| action.record),
    };
    page(
        &state,
        &session,
        resource,
        action,
        &ids,
        &back,
        &HashMap::new(),
        None,
    )
    .await
}

/// `POST <admin>/<model>/actions/<name>`: runs the action, from its page or a button.
pub(crate) async fn submit(
    State(state): Shared,
    session: Session,
    Path((model, name)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Result<Response, AdminError> {
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&body).into_owned().collect();
    let one = |key: &str| form.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    session.check_csrf(one(CSRF_FIELD))?;
    let resource = state.resource(&model)?.as_ref();
    let action = find(resource, &name)?;
    session.require_permission(&model, &action.permission)?;
    let ids: Vec<String> = form
        .iter()
        .filter(|(k, _)| k == "ids")
        .map(|(_, v)| v.clone())
        .collect();
    let ids = allowed_ids(resource, &session, action, ids).await?;
    let back = Back {
        list: clean_back(one("back").unwrap_or_default()),
        record: one("record")
            .filter(|id| !id.is_empty() && action.record && ids.iter().any(|i| i == id))
            .map(str::to_owned),
    };
    let submitted: HashMap<String, String> = form
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "ids" | "back" | "record") && k != CSRF_FIELD)
        .cloned()
        .collect();
    let values = match action.check(&submitted) {
        Ok(values) => values,
        Err(AdminError::BadInput { message, .. }) => {
            return page(
                &state,
                &session,
                resource,
                action,
                &ids,
                &back,
                &submitted,
                Some(message),
            )
            .await;
        }
        Err(other) => return Err(other),
    };
    run(&state, &session, resource, action, ids, values, back).await
}

/// From the list's bulk form: the page first if the action asks, otherwise run it.
pub(crate) async fn from_bulk(
    state: &AdminState,
    session: &Session,
    resource: &dyn Resource,
    action: &ModelAction,
    ids: Vec<String>,
    back: String,
) -> Result<Response, AdminError> {
    session.require_permission(resource.slug(), &action.permission)?;
    if !action.on_selected_rows() {
        return Err(AdminError::BadInput {
            field: "action".into(),
            message: format!("`{}` is not offered for selected rows", action.name),
        });
    }
    let ids = allowed_ids(resource, session, action, ids).await?;
    let back = Back {
        list: back,
        record: None,
    };
    if action.asks_first() {
        return page(
            state,
            session,
            resource,
            action,
            &ids,
            &back,
            &HashMap::new(),
            None,
        )
        .await;
    }
    run(state, session, resource, action, ids, HashMap::new(), back).await
}
