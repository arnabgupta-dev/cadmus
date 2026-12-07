//! One-off tasks (`App::task`, `cadmus::tasks::queue`): queued with a change, tried again
//! after failures, kept as dead when they keep failing, and retried from the admin.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::tasks::{self, task};
use cadmus::{AdminError, App, AuthConfig, Task, create_superuser};
use http_body_util::BodyExt;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

#[derive(Serialize, Deserialize)]
struct Greeting {
    name: String,
}

async fn app(db: &DatabaseConnection, tasks: Vec<Task>) -> App {
    let mut app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    for task in tasks {
        app = app.task(task);
    }
    app.migrate().await.unwrap();
    app
}

async fn all(db: &DatabaseConnection) -> Vec<task::Model> {
    task::Entity::find()
        .order_by_asc(task::Column::Id)
        .all(db)
        .await
        .unwrap()
}

/// A task that fails its first `failures` attempts, counting them all.
fn flaky(name: &str, failures: u32, count: &Arc<AtomicU32>) -> Task {
    let count = Arc::clone(count);
    Task::new(name, move |_| {
        let count = Arc::clone(&count);
        async move {
            let attempt = count.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= failures {
                return Err(AdminError::Config(format!("attempt {attempt} failed")));
            }
            Ok(())
        }
    })
    .wait(Duration::ZERO, Duration::ZERO)
}

#[tokio::test]
async fn a_task_queued_with_a_change_runs_only_if_the_change_is_saved() {
    let db = common::database().await;
    let greeted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&greeted);
    let app = app(
        &db,
        vec![Task::new("greet", move |ctx| {
            let seen = Arc::clone(&seen);
            async move {
                let Greeting { name } = ctx.payload()?;
                assert_eq!(ctx.attempt, 1);
                seen.lock().unwrap().push(name);
                Ok(())
            }
        })],
    )
    .await;

    let txn = db.begin().await.unwrap();
    tasks::queue(
        &txn,
        "greet",
        &Greeting {
            name: "rolled back".into(),
        },
    )
    .await
    .unwrap();
    txn.rollback().await.unwrap();
    let txn = db.begin().await.unwrap();
    let id = tasks::queue(&txn, "greet", &Greeting { name: "ada".into() })
        .await
        .unwrap();
    txn.commit().await.unwrap();
    // Due tomorrow: not yet.
    let later = chrono::Utc::now() + chrono::Duration::days(1);
    tasks::queue_at(
        &db,
        "greet",
        &Greeting {
            name: "later".into(),
        },
        later,
    )
    .await
    .unwrap();

    assert_eq!(app.run_due_tasks().await.unwrap(), 1);
    assert_eq!(*greeted.lock().unwrap(), ["ada"]);
    let rows = all(&db).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].id, rows[0].status.as_str(), rows[0].attempts),
        (id, "done", 1)
    );
    assert!(rows[0].finished.is_some());
    assert_eq!(rows[1].status, "queued");
    assert_eq!(app.run_due_tasks().await.unwrap(), 0);
}

#[tokio::test]
async fn failed_attempts_are_retried_and_a_task_that_keeps_failing_is_kept_as_dead() {
    let db = common::database().await;
    let recovers = Arc::new(AtomicU32::new(0));
    let never = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![
            flaky("recovers", 2, &recovers).attempts(3),
            flaky("never", 100, &never).attempts(3),
            Task::new("refused", |_| async {
                Err(AdminError::BadInput {
                    field: "card".into(),
                    message: "declined".into(),
                })
            })
            .retry_if(|error| !matches!(error, AdminError::BadInput { .. })),
            Task::new("panics", |_| async {
                let empty: Vec<u8> = Vec::new();
                let _ = empty[3];
                Ok(())
            })
            .attempts(1),
            Task::new("hangs", |_| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            })
            .attempts(1)
            .timeout(Duration::from_millis(100)),
        ],
    )
    .await;
    for name in ["recovers", "never", "refused", "panics", "hangs"] {
        tasks::queue(&db, name, &()).await.unwrap();
    }
    app.run_due_tasks().await.unwrap();

    let rows = all(&db).await;
    let summary: Vec<(&str, &str, i32)> = rows
        .iter()
        .map(|r| (r.task.as_str(), r.status.as_str(), r.attempts))
        .collect();
    assert_eq!(
        summary,
        [
            ("recovers", "done", 3),
            ("never", "dead", 3),
            ("refused", "dead", 1),
            ("panics", "dead", 1),
            ("hangs", "dead", 1),
        ]
    );
    assert_eq!(recovers.load(Ordering::SeqCst), 3);
    assert_eq!(never.load(Ordering::SeqCst), 3);
    assert_eq!(rows[0].error, None);
    assert!(
        rows[1]
            .error
            .as_deref()
            .unwrap()
            .ends_with("attempt 3 failed")
    );
    assert!(rows[3].error.as_deref().unwrap().starts_with("panicked"));
    assert!(rows[4].error.as_deref().unwrap().contains("time limit"));

    // Done tasks go after a week, dead ones after 30 days.
    for (name, days) in [("recovers", 8), ("never", 31), ("refused", 29)] {
        task::Entity::update_many()
            .col_expr(
                task::Column::Finished,
                sea_orm::sea_query::Expr::value(chrono::Utc::now() - chrono::Duration::days(days)),
            )
            .filter(task::Column::Task.eq(name))
            .exec(&db)
            .await
            .unwrap();
    }
    app.run_due_tasks().await.unwrap();
    let left: Vec<String> = all(&db).await.into_iter().map(|r| r.task).collect();
    assert_eq!(left, ["refused", "panics", "hangs"]);
}

#[tokio::test]
async fn a_failed_attempt_waits_before_the_next() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![flaky("slow", 1, &count).wait(Duration::from_secs(3600), Duration::from_secs(3600))],
    )
    .await;
    tasks::queue(&db, "slow", &()).await.unwrap();
    assert_eq!(app.run_due_tasks().await.unwrap(), 1);
    let row = &all(&db).await[0];
    assert_eq!((row.status.as_str(), row.attempts), ("queued", 1));
    let wait = row.run_at - chrono::Utc::now();
    // An hour, less up to half at random.
    assert!(
        wait > chrono::Duration::minutes(29) && wait <= chrono::Duration::minutes(60),
        "{wait}"
    );
    assert_eq!(app.run_due_tasks().await.unwrap(), 0);
}

#[tokio::test]
async fn a_task_whose_server_stopped_counts_as_a_failed_attempt_and_runs_again() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(&db, vec![flaky("cut", 0, &count)]).await;
    let id = tasks::queue(&db, "cut", &()).await.unwrap();
    // As if a server took it and stopped an hour ago.
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    task::Entity::update_many()
        .col_expr(
            task::Column::Status,
            sea_orm::sea_query::Expr::value("running"),
        )
        .col_expr(
            task::Column::LeaseUntil,
            sea_orm::sea_query::Expr::value(past),
        )
        .col_expr(
            task::Column::Worker,
            sea_orm::sea_query::Expr::value("gone"),
        )
        .filter(task::Column::Id.eq(id))
        .exec(&db)
        .await
        .unwrap();
    assert_eq!(app.run_due_tasks().await.unwrap(), 1);
    let row = &all(&db).await[0];
    assert_eq!((row.status.as_str(), row.attempts), ("done", 2));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn servers_running_tasks_at_once_run_each_once() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let first = app(&db, vec![flaky("once", 0, &count)]).await;
    let second = app(&db, vec![flaky("once", 0, &count)]).await;
    for n in 0..20 {
        tasks::queue(&db, "once", &n).await.unwrap();
    }
    let (a, b) = tokio::join!(first.run_due_tasks(), second.run_due_tasks());
    assert_eq!(a.unwrap() + b.unwrap(), 20);
    assert_eq!(count.load(Ordering::SeqCst), 20);
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn superusers_retry_and_delete_dead_tasks_from_the_admin() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(&db, vec![flaky("mail", 1, &count).attempts(1)]).await;
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let dead = tasks::queue(
        &db,
        "mail",
        &Greeting {
            name: "<ada>".into(),
        },
    )
    .await
    .unwrap();
    let other = tasks::queue(&db, "mail", &Greeting { name: "bob".into() })
        .await
        .unwrap();
    app.run_due_tasks().await.unwrap();
    let statuses: Vec<String> = all(&db).await.into_iter().map(|r| r.status).collect();
    assert_eq!(statuses, ["dead", "done"]);

    let login = Request::post("/admin/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username=root&password={}",
            PASSWORD.replace(' ', "+")
        )))
        .unwrap();
    let response = router.clone().oneshot(login).await.unwrap();
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let get = |path: &str| {
        Request::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (status, page) = send(&router, get("/admin/system/tasks")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("attempt 1 failed"), "{page}");
    assert!(page.contains("&lt;ada&gt;") && !page.contains("<ada>"));
    assert!(page.contains(">Tasks</span>"), "the nav links to the page");
    let marker = "name=\"_csrf\" value=\"";
    let start = page.find(marker).unwrap() + marker.len();
    let csrf = page[start..].split('"').next().unwrap().to_owned();
    let post = |path: String| {
        Request::post(path)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}")))
            .unwrap()
    };

    let (status, _) = send(&router, post(format!("/admin/system/tasks/{dead}/retry"))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let row = &all(&db).await[0];
    assert_eq!((row.status.as_str(), row.attempts), ("queued", 0));
    app.run_due_tasks().await.unwrap();
    assert_eq!(all(&db).await[0].status, "done");

    let (status, _) = send(&router, post(format!("/admin/system/tasks/{other}/delete"))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(all(&db).await.len(), 1);
    // Only with the page's token.
    let (status, _) = send(
        &router,
        Request::post(format!("/admin/system/tasks/{dead}/delete"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("_csrf=wrong"))
            .unwrap(),
    )
    .await;
    assert_ne!(status, StatusCode::SEE_OTHER);
}

/// `queue_unique` queues a task of a kind once per key while it waits or runs, even when
/// asked for at the same moment, without spoiling the caller's transaction.
#[tokio::test]
async fn a_task_with_a_key_is_queued_once_while_it_waits_or_runs() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(&db, vec![flaky("reindex", 0, &count)]).await;

    let first = tasks::queue_unique(&db, "reindex", "product:7", &7)
        .await
        .unwrap();
    assert!(first.is_some());
    assert_eq!(
        tasks::queue_unique(&db, "reindex", "product:7", &7)
            .await
            .unwrap(),
        None,
        "already waiting"
    );
    // Another key, or another kind with the same key, is another task.
    assert!(
        tasks::queue_unique(&db, "reindex", "product:8", &8)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        tasks::queue_unique(&db, "other", "product:7", &7)
            .await
            .unwrap()
            .is_some()
    );

    // In a transaction: a key already taken leaves it usable.
    let txn = db.begin().await.unwrap();
    assert_eq!(
        tasks::queue_unique(&txn, "reindex", "product:7", &7)
            .await
            .unwrap(),
        None
    );
    tasks::queue(&txn, "reindex", &9).await.unwrap();
    txn.commit().await.unwrap();

    // Once it has run, the key is free again.
    app.run_due_tasks().await.unwrap();
    assert!(count.load(Ordering::SeqCst) >= 3);
    let again = tasks::queue_unique(&db, "reindex", "product:7", &7)
        .await
        .unwrap();
    assert!(again.is_some());
    assert_ne!(again, first);

    // Many at once: one is queued.
    let asks = (0..8).map(|_| {
        let db = db.clone();
        async move { tasks::queue_unique(&db, "reindex", "product:42", &42).await }
    });
    let queued = futures_util::future::join_all(asks)
        .await
        .into_iter()
        .map(Result::unwrap)
        .filter(Option::is_some)
        .count();
    assert_eq!(queued, 1);
}
