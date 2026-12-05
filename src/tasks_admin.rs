//! The admin's Tasks page, where superusers see how many tasks wait, run and finished, and
//! retry or delete the ones that kept failing.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use minijinja::context;
use minijinja::value::{Serde, Value};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};

use crate::AdminState;
use crate::auth::Session;
use crate::error::AdminError;
use crate::handlers::{notice_text, render};
use crate::tasks::{self, task};

type Shared = State<Arc<AdminState>>;

/// How many tasks of a status the page lists.
const SHOWN: u64 = 50;
/// The longest payload the page shows.
const PAYLOAD_CHARS: usize = 300;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let b = format!("{}/system/tasks", state.base);
    Router::new()
        .route(&b, get(task_list))
        .route(&format!("{b}/{{id}}/retry"), post(task_retry))
        .route(&format!("{b}/{{id}}/delete"), post(task_delete))
        .with_state(state)
}

fn db(state: &AdminState) -> Result<&sea_orm::DatabaseConnection, AdminError> {
    state
        .jobs
        .as_ref()
        .map(|jobs| &jobs.db)
        .ok_or_else(|| AdminError::NotFound("the app has no tasks".into()))
}

#[derive(Deserialize)]
struct ListQuery {
    notice: Option<String>,
    status: Option<String>,
}

/// A task, as the page shows it.
#[derive(Serialize)]
struct TaskView {
    id: i64,
    task: String,
    payload: String,
    status: String,
    attempts: i32,
    run_at: String,
    created: String,
    finished: Option<String>,
    error: Option<String>,
    worker: Option<String>,
}

fn when(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

impl From<task::Model> for TaskView {
    fn from(row: task::Model) -> Self {
        let mut payload: String = row.payload.chars().take(PAYLOAD_CHARS).collect();
        if payload.len() < row.payload.len() {
            payload.push('…');
        }
        Self {
            id: row.id,
            task: row.task,
            payload,
            status: row.status,
            attempts: row.attempts,
            run_at: when(row.run_at),
            created: when(row.created),
            finished: row.finished.map(when),
            error: row.error,
            worker: row.worker,
        }
    }
}

/// How many tasks of one kind are in each status.
#[derive(Serialize, Default)]
struct Counts {
    task: String,
    queued: u64,
    running: u64,
    done: u64,
    dead: u64,
}

async fn task_list(
    State(state): Shared,
    session: Session,
    Query(query): Query<ListQuery>,
) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    let db = db(&state)?;
    let status = match query.status.as_deref() {
        Some(s @ (tasks::QUEUED | tasks::RUNNING | tasks::DONE | tasks::DEAD)) => s,
        _ => tasks::DEAD,
    };
    let tallies: Vec<(String, String, i64)> = task::Entity::find()
        .select_only()
        .column(task::Column::Task)
        .column(task::Column::Status)
        .column_as(task::Column::Id.count(), "n")
        .group_by(task::Column::Task)
        .group_by(task::Column::Status)
        .into_tuple()
        .all(db)
        .await?;
    let mut counts: Vec<Counts> = state
        .jobs
        .as_ref()
        .map(|jobs| {
            jobs.tasks
                .list
                .iter()
                .map(|t| Counts {
                    task: t.name.clone(),
                    ..Counts::default()
                })
                .collect()
        })
        .unwrap_or_default();
    for (name, status, n) in tallies {
        let index = match counts.iter().position(|c| c.task == name) {
            Some(index) => index,
            None => {
                counts.push(Counts {
                    task: name,
                    ..Counts::default()
                });
                counts.len() - 1
            }
        };
        let n = u64::try_from(n).unwrap_or(0);
        let row = &mut counts[index];
        match status.as_str() {
            tasks::QUEUED => row.queued += n,
            tasks::RUNNING => row.running += n,
            tasks::DONE => row.done += n,
            tasks::DEAD => row.dead += n,
            _ => {}
        }
    }
    let mut listed = task::Entity::find().filter(task::Column::Status.eq(status));
    listed = if status == tasks::QUEUED {
        listed.order_by_asc(task::Column::RunAt)
    } else {
        listed.order_by_desc(task::Column::Id)
    };
    let listed: Vec<TaskView> = listed
        .limit(SHOWN)
        .all(db)
        .await?
        .into_iter()
        .map(TaskView::from)
        .collect();
    render(
        &state,
        "tasks.html",
        Some(&session),
        context! {
            section => "tasks",
            counts => Value::from(Serde(&counts)),
            status => status,
            listed => Value::from(Serde(&listed)),
            notice => notice_text(query.notice.as_deref()),
        },
    )
}

#[derive(Deserialize)]
struct CsrfForm {
    #[serde(default, rename = "_csrf")]
    csrf: String,
}

async fn task_retry(
    State(state): Shared,
    session: Session,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<CsrfForm>,
) -> Result<Response, AdminError> {
    session.check_csrf(Some(&form.csrf))?;
    session.require_superuser()?;
    tasks::retry(db(&state)?, id).await?;
    tracing::info!(id, by = %session.username, "task queued again");
    Ok(Redirect::to(&format!("{}/system/tasks?notice=task_retried", state.base)).into_response())
}

async fn task_delete(
    State(state): Shared,
    session: Session,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<CsrfForm>,
) -> Result<Response, AdminError> {
    session.check_csrf(Some(&form.csrf))?;
    session.require_superuser()?;
    tasks::delete(db(&state)?, id).await?;
    tracing::info!(id, by = %session.username, "task deleted");
    Ok(Redirect::to(&format!("{}/system/tasks?notice=task_deleted", state.base)).into_response())
}
