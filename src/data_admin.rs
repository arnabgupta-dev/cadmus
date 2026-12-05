//! The admin's Data page, where superusers download the records of some models as a file
//! made by `dump`, and load such a file.

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, RawQuery, State};
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use minijinja::context;
use minijinja::value::{Serde, Value};
use serde::Serialize;

use crate::AdminState;
use crate::auth::Session;
use crate::error::AdminError;
use crate::handlers::render;

type Shared = State<Arc<AdminState>>;

/// The largest file the page loads.
const MAX_FILE: usize = 64 * 1024 * 1024;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let b = format!("{}/system/data", state.base);
    Router::new()
        .route(&b, get(page))
        .route(&format!("{b}/dump"), get(download))
        .route(
            &format!("{b}/load"),
            post(load).layer(DefaultBodyLimit::max(MAX_FILE + 64 * 1024)),
        )
        .with_state(state)
}

#[derive(Serialize)]
struct ModelView<'a> {
    slug: &'a str,
    label: &'a str,
}

fn database(state: &AdminState) -> Result<&sea_orm::DatabaseConnection, AdminError> {
    state
        .data
        .as_ref()
        .ok_or_else(|| AdminError::NotFound("the Data page is turned off".into()))
}

fn show(
    state: &AdminState,
    session: &Session,
    result: Option<Vec<String>>,
    checked: bool,
    error: Option<String>,
) -> Result<Html<String>, AdminError> {
    let models: Vec<ModelView<'_>> = state
        .resources
        .iter()
        .map(|r| ModelView {
            slug: r.slug(),
            label: r.label(),
        })
        .collect();
    render(
        state,
        "data.html",
        Some(session),
        context! {
            section => "data",
            data_models => Value::from(Serde(&models)),
            result => result,
            checked => checked,
            error => error,
        },
    )
}

async fn page(State(state): Shared, session: Session) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    database(&state)?;
    show(&state, &session, None, false, None)
}

async fn download(
    State(state): Shared,
    session: Session,
    RawQuery(query): RawQuery,
) -> Result<Response, AdminError> {
    session.require_superuser()?;
    database(&state)?;
    let names: Vec<String> = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "model")
        .map(|(_, value)| value.into_owned())
        .collect();
    if names.is_empty() {
        return Err(AdminError::BadInput {
            field: "model".into(),
            message: "tick at least one model".into(),
        });
    }
    let body = crate::dump::dump_body(&state.resources, &names)?;
    let name = format!("dump-{}.json", chrono::Utc::now().format("%Y-%m-%d-%H%M%S"));
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        body,
    )
        .into_response())
}

async fn load(
    State(state): Shared,
    session: Session,
    mut form: Multipart,
) -> Result<Html<String>, AdminError> {
    // Before a byte of the upload is read: a file of up to 64 MB is read into memory.
    session.require_superuser()?;
    let mut csrf = None;
    let mut mode = String::new();
    let mut file = None;
    let bad = |message: String| AdminError::BadInput {
        field: "file".into(),
        message,
    };
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| bad(format!("the upload broke off: {e}")))?
    {
        match field.name() {
            Some("_csrf") => csrf = Some(field.text().await.unwrap_or_default()),
            Some("mode") => mode = field.text().await.unwrap_or_default(),
            Some("file") => {
                // The form sends its token first; without it, the file is not read.
                session.check_csrf(csrf.as_deref())?;
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| bad(format!("the upload broke off: {e}")))?;
                file = Some(bytes);
            }
            _ => {}
        }
    }
    session.check_csrf(csrf.as_deref())?;
    let db = database(&state)?;
    let check = mode != "load";
    let refused = |message: String| show(&state, &session, None, check, Some(message));
    let Some(bytes) = file.filter(|b| !b.is_empty()) else {
        return refused("Choose a file to load.".into());
    };
    if bytes.len() > MAX_FILE {
        return refused(format!(
            "The file is larger than {} MB; load it with the `load` command.",
            MAX_FILE / (1024 * 1024)
        ));
    }
    let document: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(e) => return refused(format!("The file is not JSON ({e}).")),
    };
    match crate::dump::load(db, &state.resources, &document, check).await {
        Ok(report) => {
            if !check {
                tracing::info!(
                    by = %session.username,
                    "loaded records on the Data page: {}",
                    crate::dump::summary(&report).join("; ")
                );
            }
            show(
                &state,
                &session,
                Some(crate::dump::summary(&report)),
                check,
                None,
            )
        }
        Err(AdminError::BadInput { field, message }) => refused(format!("{field}: {message}.")),
        Err(AdminError::Config(message) | AdminError::Conflict(message)) => {
            refused(format!("{message}."))
        }
        Err(other) => Err(other),
    }
}
