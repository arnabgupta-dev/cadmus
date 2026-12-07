//! Serving the project's own admin pages, and the dashboard on the admin's home page.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use minijinja::context;
use minijinja::value::{Serde, Value};

use super::actions::{opened_message, with_message};
use super::render;
use crate::AdminState;
use crate::acting::{Actor, Via};
use crate::auth::Session;
use crate::error::AdminError;
use crate::pages::{AdminPage, PageContent, PageRequest};

type Shared = State<Arc<AdminState>>;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let path = format!("{}/pages/{{slug}}", state.base);
    Router::new()
        .route(&path, get(show).post(submit))
        .with_state(state)
}

/// The pages an account may open and that are in the menu, as `(slug, title)`.
pub(crate) fn menu<'a>(state: &'a AdminState, session: &Session) -> Vec<(&'a str, &'a str)> {
    state
        .pages
        .iter()
        .filter(|p| p.in_menu && p.allows(&session.access))
        .map(|p| (p.slug.as_str(), p.title.as_str()))
        .collect()
}

fn find<'a>(
    state: &'a AdminState,
    session: &Session,
    slug: &str,
) -> Result<&'a AdminPage, AdminError> {
    let page = state
        .pages
        .iter()
        .find(|p| p.slug == slug)
        .ok_or_else(|| AdminError::NotFound(format!("no page `{slug}`")))?;
    if !page.allows(&session.access) {
        return Err(AdminError::Forbidden(format!(
            "your account may not open `{}`",
            page.title
        )));
    }
    Ok(page)
}

fn request(
    state: &AdminState,
    session: &Session,
    url: String,
    mut query: HashMap<String, String>,
    form: Option<HashMap<String, String>>,
) -> PageRequest {
    query.remove("message");
    PageRequest {
        post: form.is_some(),
        query,
        form: form.unwrap_or_default(),
        actor: Actor {
            username: session.username.clone(),
            access: session.access.clone(),
            via: Via::Admin,
            impersonator: session.impersonator().map(str::to_owned),
        },
        url,
        base: state.base.clone(),
    }
}

async fn show(
    State(state): Shared,
    session: Session,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, AdminError> {
    let page = find(&state, &session, &slug)?;
    let notice = opened_message(&state, query.get("message").map(String::as_str));
    let url = format!("{}/pages/{}", state.base, page.slug);
    let req = request(&state, &session, url, query, None);
    let content = crate::acting::scope(&session, Via::Admin, (page.run)(req)).await?;
    respond(&state, &session, page, content, notice, None)
}

async fn submit(
    State(state): Shared,
    session: Session,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Result<Response, AdminError> {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    session.check_csrf(form.get("_csrf").map(String::as_str))?;
    let page = find(&state, &session, &slug)?;
    let url = format!("{}/pages/{}", state.base, page.slug);
    let typed: HashMap<String, String> = form.into_iter().filter(|(k, _)| k != "_csrf").collect();
    let req = request(
        &state,
        &session,
        url.clone(),
        query.clone(),
        Some(typed.clone()),
    );
    match crate::acting::scope(&session, Via::Admin, (page.run)(req)).await {
        Ok(content) => {
            tracing::info!(page = %page.slug, username = %session.username, "admin page form");
            respond(&state, &session, page, content, None, None)
        }
        // Something the person can fix: the page again, with what was typed and why not.
        Err(AdminError::BadInput { message, .. }) => {
            let req = request(&state, &session, url, query, None);
            let mut content = crate::acting::scope(&session, Via::Admin, (page.run)(req)).await?;
            content.refill(&typed);
            respond(&state, &session, page, content, None, Some(message))
        }
        Err(other) => Err(other),
    }
}

fn respond(
    state: &AdminState,
    session: &Session,
    page: &AdminPage,
    content: PageContent,
    notice: Option<String>,
    error: Option<String>,
) -> Result<Response, AdminError> {
    if let Some(to) = content.redirect {
        let to = match &content.notice {
            Some(text) => with_message(state, &to, text),
            None => to,
        };
        return Ok(Redirect::to(&to).into_response());
    }
    let html = render(
        state,
        "page.html",
        Some(session),
        context! {
            section => format!("page:{}", page.slug),
            title => &page.title,
            blocks => Value::from(Serde(&content.blocks)),
            form_action => format!("{}/pages/{}", state.base, page.slug),
            notice => content.notice.or(notice),
            error,
        },
    )?;
    Ok(html.into_response())
}

/// The dashboard's blocks for the home page; `None` if the app has none. A failing dashboard
/// is logged and shown as a short note, so the rest of the page still works.
pub(crate) async fn dashboard(state: &AdminState, session: &Session) -> Option<Result<Value, ()>> {
    let run = state.dashboard.as_ref()?;
    let req = request(
        state,
        session,
        format!("{}/", state.base),
        HashMap::new(),
        None,
    );
    Some(
        match crate::acting::scope(session, Via::Admin, run(req)).await {
            Ok(content) => Ok(Value::from(Serde(content.blocks))),
            Err(error) => {
                tracing::error!(%error, "the admin dashboard failed");
                Err(())
            }
        },
    )
}
