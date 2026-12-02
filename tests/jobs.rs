//! Jobs (`App::job`): chores on a schedule, run on one server at a time, recorded, and run
//! again from the admin.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cadmus::{AdminError, App, AuthConfig, Job, create_superuser, job_run, job_schedule};
use chrono::Utc;
use http_body_util::BodyExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};
use tower::ServiceExt;

mod common;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

/// A job that counts its runs.
fn counting(name: &str, every: Duration, count: &Arc<AtomicU32>) -> Job {
    let count = Arc::clone(count);
    Job::every(name, every, move |_| {
        let count = Arc::clone(&count);
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    })
}

/// An app over `db` with these jobs, migrated.
async fn app(db: &DatabaseConnection, jobs: Vec<Job>) -> App {
    let mut app = App::new(db.clone(), AuthConfig::new(SECRET).unwrap());
    for job in jobs {
        app = app.job(job);
    }
    app.migrate().await.unwrap();
    app
}

async fn runs(db: &DatabaseConnection, job: &str) -> Vec<job_run::Model> {
    job_run::Entity::find()
        .filter(job_run::Column::Job.eq(job))
        .order_by_asc(job_run::Column::Id)
        .all(db)
        .await
        .unwrap()
}

async fn schedule(db: &DatabaseConnection, job: &str) -> job_schedule::Model {
    job_schedule::Entity::find_by_id(job.to_owned())
        .one(db)
        .await
        .unwrap()
        .expect("the job has a schedule")
}

#[tokio::test]
async fn a_job_runs_when_due_and_then_waits_its_period() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![counting("tick", Duration::from_secs(3600), &count).about("Counts")],
    )
    .await;

    // Due as soon as a server looks for the first time.
    assert_eq!(app.run_due_jobs().await.unwrap(), ["tick"]);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // Then not for an hour.
    assert!(app.run_due_jobs().await.unwrap().is_empty());
    assert_eq!(count.load(Ordering::SeqCst), 1);

    let recorded = runs(&db, "tick").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].status, "succeeded");
    assert!(recorded[0].finished.is_some() && recorded[0].requested_by.is_none());
    let row = schedule(&db, "tick").await;
    assert!(row.lease_owner.is_none() && row.lease_until.is_none());
    let wait = row.next_run - recorded[0].started;
    assert!(wait >= chrono::Duration::seconds(3599), "{wait}");
}

#[tokio::test]
async fn failures_panics_and_runs_too_long_are_recorded_and_the_job_runs_again_later() {
    let db = common::database().await;
    let jobs = vec![
        Job::every("fails", Duration::from_secs(1), |_| async {
            Err(AdminError::Config("the ledger does not balance".into()))
        }),
        Job::every("panics", Duration::from_secs(1), |_| async {
            panic!("index out of range");
        }),
        Job::every("hangs", Duration::from_secs(1), |_| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        })
        .timeout(Duration::from_millis(100)),
    ];
    let app = app(&db, jobs).await;
    let mut ran = app.run_due_jobs().await.unwrap();
    ran.sort();
    assert_eq!(ran, ["fails", "hangs", "panics"]);

    let error = |job: &'static str| {
        let db = db.clone();
        async move {
            let recorded = runs(&db, job).await;
            assert_eq!(recorded.len(), 1, "{job}");
            assert_eq!(recorded[0].status, "failed", "{job}");
            recorded[0].error.clone().unwrap()
        }
    };
    assert!(error("fails").await.contains("the ledger does not balance"));
    assert!(
        error("panics")
            .await
            .contains("panicked: index out of range")
    );
    assert!(error("hangs").await.contains("time limit (100ms)"));

    // A failed run does not stop the schedule.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(app.run_due_jobs().await.unwrap().len(), 3);
}

#[tokio::test]
async fn with_several_servers_each_run_happens_on_one() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let slow = {
        let count = Arc::clone(&count);
        Job::every("slow", Duration::from_secs(3600), move |_| {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(())
            }
        })
    };
    let first = app(&db, vec![slow.clone()]).await;
    let second = app(&db, vec![slow]).await;
    let (a, b) = tokio::join!(first.run_due_jobs(), second.run_due_jobs());
    assert_eq!(a.unwrap().len() + b.unwrap().len(), 1);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(runs(&db, "slow").await.len(), 1);
}

#[tokio::test]
async fn a_run_cut_off_with_its_server_is_marked_abandoned_and_taken_over() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![counting("tick", Duration::from_secs(3600), &count)],
    )
    .await;
    let long_ago = Utc::now() - chrono::Duration::hours(2);
    // A server took the job two hours ago and stopped in the middle.
    job_schedule::ActiveModel {
        name: Set("tick".into()),
        next_run: Set(long_ago),
        lease_until: Set(Some(long_ago + chrono::Duration::minutes(11))),
        lease_owner: Set(Some("gone-1-abc".into())),
        requested_by: Set(None),
    }
    .insert(&db)
    .await
    .unwrap();
    job_run::ActiveModel {
        job: Set("tick".into()),
        started: Set(long_ago),
        finished: Set(None),
        status: Set("running".into()),
        error: Set(None),
        requested_by: Set(None),
        worker: Set("gone-1-abc".into()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    assert_eq!(app.run_due_jobs().await.unwrap(), ["tick"]);
    let recorded = runs(&db, "tick").await;
    let statuses: Vec<&str> = recorded.iter().map(|r| r.status.as_str()).collect();
    assert_eq!(statuses, ["abandoned", "succeeded"]);
    assert!(recorded[0].finished.is_some());

    // While a server holds a job, nobody else runs it, due or not.
    let mut row: job_schedule::ActiveModel = schedule(&db, "tick").await.into();
    row.next_run = Set(long_ago);
    row.lease_owner = Set(Some("busy-2-def".into()));
    row.lease_until = Set(Some(Utc::now() + chrono::Duration::minutes(5)));
    row.update(&db).await.unwrap();
    assert!(app.run_due_jobs().await.unwrap().is_empty());
    let error = app.run_job("tick").await.unwrap_err();
    assert!(matches!(error, AdminError::Conflict(_)), "{error}");
}

#[tokio::test]
async fn runjob_runs_a_job_at_once_and_reports_its_failure() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![
            counting("tick", Duration::from_secs(3600), &count),
            Job::every("fails", Duration::from_secs(3600), |_| async {
                Err(AdminError::Config("nothing to reconcile".into()))
            }),
        ],
    )
    .await;
    assert_eq!(app.run_due_jobs().await.unwrap().len(), 2);

    app.run_job("tick").await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let recorded = runs(&db, "tick").await;
    assert_eq!(recorded[1].requested_by.as_deref(), Some("command line"));
    // The next scheduled run is a period after this one.
    let wait = schedule(&db, "tick").await.next_run - recorded[1].started;
    assert!(wait >= chrono::Duration::seconds(3599), "{wait}");

    let error = app.run_job("fails").await.unwrap_err();
    assert!(
        error.to_string().contains("nothing to reconcile"),
        "{error}"
    );
    let error = app.run_job("nope").await.unwrap_err();
    assert!(matches!(error, AdminError::NotFound(_)), "{error}");

    // The same through the command line.
    let app = self::app(
        &db,
        vec![counting("tick", Duration::from_secs(3600), &count)],
    )
    .await;
    app.run_from(["app", "runjob", "tick"]).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn only_the_latest_hundred_runs_are_kept() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![counting("tick", Duration::from_secs(3600), &count)],
    )
    .await;
    for _ in 0..105 {
        job_run::ActiveModel {
            job: Set("tick".into()),
            started: Set(Utc::now()),
            finished: Set(Some(Utc::now())),
            status: Set("succeeded".into()),
            error: Set(None),
            requested_by: Set(None),
            worker: Set("old".into()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    app.run_due_jobs().await.unwrap();
    let kept = job_run::Entity::find()
        .filter(job_run::Column::Job.eq("tick"))
        .count(&db)
        .await
        .unwrap();
    assert_eq!(kept, 100);
    // The oldest went; the new run stays.
    assert_ne!(runs(&db, "tick").await.last().unwrap().worker, "old");
}

#[test]
#[should_panic(expected = "letters, digits")]
fn a_job_needs_a_name_that_urls_and_the_command_line_can_carry() {
    let db = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(common::database());
    let _ = App::new(db, AuthConfig::new(SECRET).unwrap()).job(Job::every(
        "two words",
        Duration::from_secs(1),
        |_| async { Ok(()) },
    ));
}

// ---- the admin's Jobs page --------------------------------------------------------------------

struct Reply {
    status: StatusCode,
    location: String,
    body: String,
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        location,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

/// Logs in through the admin form; returns the cookie and the page's CSRF token.
async fn login(router: &Router, username: &str) -> (String, String) {
    let request = Request::post("/admin/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username={username}&password={}",
            PASSWORD.replace(' ', "+")
        )))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let home = send(router, get("/admin/", &cookie)).await;
    let marker = "name=\"_csrf\" value=\"";
    let start = home.body.find(marker).expect("a CSRF token") + marker.len();
    let csrf = home.body[start..].split('"').next().unwrap().to_owned();
    (cookie, csrf)
}

fn get(path: &str, cookie: &str) -> Request<Body> {
    Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn post(path: &str, cookie: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn superusers_see_the_runs_and_run_a_job_again_from_the_admin() {
    let db = common::database().await;
    let count = Arc::new(AtomicU32::new(0));
    let app = app(
        &db,
        vec![
            counting("tick", Duration::from_secs(3600), &count).about("Counts the ticks"),
            Job::every("fails", Duration::from_secs(3600), |_| async {
                Err(AdminError::Config("the <ledger> does not balance".into()))
            }),
        ],
    )
    .await;
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    common::create_staff(&db, "editor", PASSWORD).await;
    let router = app.router().unwrap();
    let (root, csrf) = login(&router, "root").await;

    // Before any server has looked.
    let page = send(&router, get("/admin/system/jobs", &root)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Counts the ticks") && page.body.contains("Never"));
    // Linked in the menu (the template escapes the slash of `/admin`).
    assert!(
        page.body
            .contains("admin/system/jobs\" aria-current=\"page\"")
    );

    app.run_due_jobs().await.unwrap();
    let page = send(&router, get("/admin/system/jobs", &root)).await;
    assert!(page.body.contains("Succeeded") && page.body.contains("Failed"));
    assert!(page.body.contains("Next at"));
    let detail = send(&router, get("/admin/system/jobs/fails", &root)).await;
    assert_eq!(detail.status, StatusCode::OK);
    assert!(
        detail.body.contains("the &lt;ledger&gt; does not balance"),
        "{}",
        detail.body
    );

    // Asking for a run: the next server to look runs it, though it is not due.
    let asked = send(
        &router,
        post(
            "/admin/system/jobs/tick/run",
            &root,
            format!("_csrf={csrf}"),
        ),
    )
    .await;
    assert_eq!(asked.status, StatusCode::SEE_OTHER);
    assert_eq!(
        asked.location,
        "/admin/system/jobs/tick?notice=job_requested"
    );
    let detail = send(&router, get(&asked.location, &root)).await;
    assert!(detail.body.contains("Asked for by root"), "{}", detail.body);
    assert_eq!(app.run_due_jobs().await.unwrap(), ["tick"]);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(
        runs(&db, "tick").await[1].requested_by.as_deref(),
        Some("root")
    );
    assert!(schedule(&db, "tick").await.requested_by.is_none());

    // Without the page's token, or not a superuser: refused.
    let forged = send(
        &router,
        post("/admin/system/jobs/tick/run", &root, String::new()),
    )
    .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    let (editor, editor_csrf) = login(&router, "editor").await;
    let home = send(&router, get("/admin/", &editor)).await;
    assert!(!home.body.contains("system/jobs"));
    for reply in [
        send(&router, get("/admin/system/jobs", &editor)).await,
        send(
            &router,
            post(
                "/admin/system/jobs/tick/run",
                &editor,
                format!("_csrf={editor_csrf}"),
            ),
        )
        .await,
    ] {
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
    }
    assert!(schedule(&db, "tick").await.requested_by.is_none());

    assert_eq!(
        send(&router, get("/admin/system/jobs/nope", &root))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_app_without_jobs_has_no_jobs_page_or_tables() {
    let db = common::database().await;
    let app = app(&db, Vec::new()).await;
    create_superuser(&db, "root", PASSWORD).await.unwrap();
    let router = app.router().unwrap();
    let (root, _) = login(&router, "root").await;
    let home = send(&router, get("/admin/", &root)).await;
    assert!(!home.body.contains("system/jobs"));
    let error = app.run_due_jobs().await.unwrap_err();
    assert!(error.to_string().contains("no jobs"), "{error}");
    assert!(job_run::Entity::find().all(&db).await.is_err(), "no table");
}
