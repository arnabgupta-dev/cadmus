//! The admin's Jobs page, where superusers see how the project's jobs ran and ask for one to
//! run again at once.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use minijinja::context;
use minijinja::value::{Serde, Value};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};

use crate::AdminState;
use crate::auth::Session;
use crate::error::AdminError;
use crate::handlers::{notice_text, render};
use crate::jobs::{self, Jobs, humantime, run, schedule};

type Shared = State<Arc<AdminState>>;

/// How many runs the page of a job shows.
const SHOWN_RUNS: u64 = 50;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let b = format!("{}/system/jobs", state.base);
    Router::new()
        .route(&b, get(job_list))
        .route(&format!("{b}/{{name}}"), get(job_page))
        .route(&format!("{b}/{{name}}/run"), post(job_request))
        .with_state(state)
}

fn jobs(state: &AdminState) -> Result<&Jobs, AdminError> {
    state
        .jobs
        .as_ref()
        .ok_or_else(|| AdminError::NotFound("the app has no jobs".into()))
}

fn when(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

#[derive(Deserialize)]
struct NoticeQuery {
    notice: Option<String>,
}

/// A run, as the pages show it.
#[derive(Serialize)]
struct RunView {
    started: String,
    took: Option<String>,
    status: String,
    error: Option<String>,
    requested_by: Option<String>,
    worker: String,
}

impl From<run::Model> for RunView {
    fn from(run: run::Model) -> Self {
        Self {
            started: when(run.started),
            took: run
                .finished
                .map(|finished| humantime((finished - run.started).to_std().unwrap_or_default())),
            status: run.status,
            error: run.error,
            requested_by: run.requested_by,
            worker: run.worker,
        }
    }
}

/// A job and where it stands.
#[derive(Serialize)]
struct JobView {
    name: String,
    about: String,
    every: String,
    timeout: String,
    /// What it is doing, or when it runs next.
    state: String,
    last: Option<RunView>,
}

fn job_view(job: &jobs::Job, row: Option<&schedule::Model>, last: Option<run::Model>) -> JobView {
    let now = Utc::now();
    let state = match row {
        None => "Runs when a server that runs jobs starts".to_owned(),
        Some(row) => match (&row.lease_owner, row.lease_until) {
            (Some(worker), Some(until)) if until >= now => format!("Running on {worker}"),
            _ => match &row.requested_by {
                Some(by) => format!("Asked for by {by}, waiting for a server"),
                None if row.next_run <= now => "Due now".to_owned(),
                None => format!("Next at {}", when(row.next_run)),
            },
        },
    };
    JobView {
        name: job.name.clone(),
        about: job.about.clone(),
        every: humantime(job.every),
        timeout: humantime(job.timeout),
        state,
        last: last.map(RunView::from),
    }
}

async fn latest_run(jobs: &Jobs, name: &str) -> Result<Option<run::Model>, AdminError> {
    Ok(run::Entity::find()
        .filter(run::Column::Job.eq(name))
        .order_by_desc(run::Column::Id)
        .one(&jobs.db)
        .await?)
}

async fn job_list(
    State(state): Shared,
    session: Session,
    Query(query): Query<NoticeQuery>,
) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    let jobs = jobs(&state)?;
    let rows = schedule::Entity::find().all(&jobs.db).await?;
    let mut views = Vec::new();
    for job in jobs.list.iter() {
        let row = rows.iter().find(|r| r.name == job.name);
        views.push(job_view(job, row, latest_run(jobs, &job.name).await?));
    }
    render(
        &state,
        "jobs.html",
        Some(&session),
        context! {
            section => "jobs",
            jobs => Value::from(Serde(&views)),
            notice => notice_text(query.notice.as_deref()),
        },
    )
}

async fn job_page(
    State(state): Shared,
    session: Session,
    Path(name): Path<String>,
    Query(query): Query<NoticeQuery>,
) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    let jobs = jobs(&state)?;
    let job = jobs
        .find(&name)
        .ok_or_else(|| AdminError::NotFound(format!("job `{name}`")))?;
    let row = schedule::Entity::find_by_id(name.clone())
        .one(&jobs.db)
        .await?;
    let runs: Vec<RunView> = run::Entity::find()
        .filter(run::Column::Job.eq(&name))
        .order_by_desc(run::Column::Id)
        .limit(SHOWN_RUNS)
        .all(&jobs.db)
        .await?
        .into_iter()
        .map(RunView::from)
        .collect();
    let view = job_view(job, row.as_ref(), None);
    render(
        &state,
        "job.html",
        Some(&session),
        context! {
            section => "jobs",
            job => Value::from(Serde(&view)),
            runs => Value::from(Serde(&runs)),
            notice => notice_text(query.notice.as_deref()),
        },
    )
}

#[derive(Deserialize)]
struct RequestForm {
    #[serde(default, rename = "_csrf")]
    csrf: String,
}

async fn job_request(
    State(state): Shared,
    session: Session,
    Path(name): Path<String>,
    axum::Form(form): axum::Form<RequestForm>,
) -> Result<Response, AdminError> {
    session.check_csrf(Some(&form.csrf))?;
    session.require_superuser()?;
    jobs(&state)?.request(&name, &session.username).await?;
    Ok(Redirect::to(&format!(
        "{}/system/jobs/{name}?notice=job_requested",
        state.base
    ))
    .into_response())
}
