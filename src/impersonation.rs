//! Signing in as another account, for staff helping someone: what they see, with their
//! permissions, as [`crate::App::impersonation`] describes.
//!
//! Each sign-in is a grant, a row of `auth_impersonation`, whose id the token carries. Every
//! request made with the token checks that the grant still stands (not ended, not expired)
//! and that the member of staff may still do it, so ending a grant, or taking the permission
//! away, stops it at once on every server.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Digest as _;

use crate::AdminState;
use crate::access::Access;
use crate::auth::{COOKIE, Session};
use crate::error::{AdminError, ApiResult};

type Shared = State<Arc<AdminState>>;

/// The permission, on [`MODEL`], that lets staff sign in as other accounts.
pub(crate) const PERMISSION: &str = "impersonate_user";
/// What the permission is about, in the account forms: accounts.
pub(crate) const MODEL: &str = "auth_user";
/// Keeps the token of the member of staff while they are signed in as someone else in the
/// admin, so that ending it takes them back to their own login.
const OWN_COOKIE: &str = "admin_own_token";
/// How long the code handed to the app (see [`Impersonation::handoff_url`]) may be traded.
const CODE_SECS: i64 = 120;
/// The longest reason kept.
const LONGEST_REASON: usize = 500;

/// Lets staff sign in as other accounts, to see what they see: see
/// [`crate::App::impersonation`].
#[derive(Clone, Debug)]
pub struct Impersonation {
    lasts: Duration,
    handoff_url: Option<String>,
}

impl Default for Impersonation {
    fn default() -> Self {
        Self::new()
    }
}

impl Impersonation {
    /// Signing in as another account, for an hour at most each time.
    #[must_use]
    pub fn new() -> Self {
        Self {
            lasts: Duration::from_secs(3600),
            handoff_url: None,
        }
    }

    /// How long a sign-in as another account lasts at most (default an hour). It cannot be
    /// extended: it ends then, or before when ended.
    #[must_use]
    pub fn lasts(mut self, lasts: Duration) -> Self {
        self.lasts = lasts.max(Duration::from_secs(60));
        self
    }

    /// The page of your app the admin sends staff to when they sign in as an account that
    /// does not use the admin (one that is not staff), such as
    /// `https://console.example.com/impersonate`. It gets `#impersonation_code=<code>`, which
    /// it trades within two minutes, once, for a token at `POST /api/auth/impersonate/code`.
    /// Without it, the admin only signs in as staff accounts.
    #[must_use]
    pub fn handoff_url(mut self, url: impl Into<String>) -> Self {
        self.handoff_url = Some(url.into());
        self
    }
}

/// The `auth_impersonation` table: each time a member of staff signed in as another account.
pub(crate) mod grant {
    use sea_orm::entity::prelude::*;

    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("auth_impersonation")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        /// What tokens carry: random, so it cannot be guessed.
        #[sea_orm(unique)]
        pub grant_id: String,
        /// The member of staff.
        pub staff: String,
        /// The account they signed in as.
        pub username: String,
        pub reason: Option<String>,
        /// `admin` or `api`.
        pub via: String,
        pub started: DateTimeUtc,
        pub expires: DateTimeUtc,
        pub ended: Option<DateTimeUtc>,
        pub ended_by: Option<String>,
        /// The digest of a code the app has yet to trade for the token, and until when it may.
        pub code_digest: Option<String>,
        pub code_expires: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Whether an account with `access` may sign in as others at all.
fn may_impersonate(access: &Access) -> bool {
    access.is_staff() && access.has_permission(MODEL, PERMISSION)
}

/// Why `staff` may not sign in as `username`, or `None` if they may. Checked when they start,
/// and again on every request, so that a change to either account counts at once.
fn refusal(
    staff: &str,
    staff_access: &Access,
    username: &str,
    access: &Access,
) -> Option<&'static str> {
    if !may_impersonate(staff_access) {
        Some("you do not have permission to sign in as other accounts")
    } else if staff == username {
        Some("you cannot sign in as yourself")
    } else if access.is_superuser() {
        Some("nobody can sign in as a superuser")
    } else if access.is_staff() && !staff_access.is_superuser() {
        Some("only superusers can sign in as staff")
    } else {
        None
    }
}

fn database(state: &AdminState) -> Result<&DatabaseConnection, AdminError> {
    match (&state.impersonation, &state.accounts) {
        (Some(_), Some(db)) => Ok(db),
        _ => Err(AdminError::NotFound("signing in as other accounts".into())),
    }
}

fn digest(code: &str) -> String {
    sha2::Sha256::digest(code.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_id() -> String {
    rand::random::<[u8; 24]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The member of staff signed in as `username` under `grant_id`, if the grant still stands
/// and they may still do it; `None` refuses the request. `access` is the account's.
pub(crate) async fn check(
    state: &AdminState,
    grant_id: &str,
    username: &str,
    access: &Access,
) -> Result<Option<String>, AdminError> {
    let Ok(db) = database(state) else {
        return Ok(None);
    };
    let Some(grant) = grant::Entity::find()
        .filter(grant::Column::GrantId.eq(grant_id))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    if grant.ended.is_some() || grant.expires <= Utc::now() || grant.username != username {
        return Ok(None);
    }
    let Some((staff, Some(staff_access))) = state.users.find_with_access(&grant.staff).await?
    else {
        return Ok(None);
    };
    if staff.username != grant.staff
        || refusal(&grant.staff, &staff_access, username, access).is_some()
    {
        return Ok(None);
    }
    Ok(Some(grant.staff))
}

/// A sign-in as another account, just started.
struct Started {
    grant: grant::Model,
    token: String,
}

impl Started {
    fn expires_in(&self) -> u64 {
        u64::try_from((self.grant.expires - Utc::now()).num_seconds()).unwrap_or_default()
    }

    fn answer(&self) -> serde_json::Value {
        answer(&self.grant, &self.token, self.expires_in())
    }
}

fn answer(grant: &grant::Model, token: &str, expires_in: u64) -> serde_json::Value {
    json!({
        "access_token": token,
        "token_type": "Bearer",
        "expires_in": expires_in,
        "impersonation": view(grant),
    })
}

fn view(grant: &grant::Model) -> serde_json::Value {
    json!({
        "id": grant.grant_id,
        "username": grant.username,
        "by": grant.staff,
        "reason": grant.reason,
        "started_at": grant.started.to_rfc3339(),
        "expires_at": grant.expires.to_rfc3339(),
    })
}

/// Starts a sign-in of the member of staff `session` as the account `target` (a username,
/// or an e-mail address the account store accepts).
async fn start(
    state: &AdminState,
    session: &Session,
    target: &str,
    reason: Option<&str>,
    minutes: Option<u64>,
    via: &'static str,
) -> Result<Started, AdminError> {
    let db = database(state)?;
    let config = state
        .impersonation
        .as_ref()
        .ok_or_else(|| AdminError::NotFound("signing in as other accounts".into()))?;
    session.require_login()?;
    if !may_impersonate(&session.access) {
        return Err(AdminError::Forbidden(
            "you do not have permission to sign in as other accounts".into(),
        ));
    }
    let Some((user, Some(access))) = state.users.find_with_access(target).await? else {
        return Err(AdminError::NotFound(format!(
            "account `{}`",
            crate::auth::cut(target, 100)
        )));
    };
    if let Some(why) = refusal(&session.username, &session.access, &user.username, &access) {
        return Err(AdminError::Forbidden(why.into()));
    }
    let longest = config.lasts.as_secs();
    let lasts = minutes.map_or(longest, |m| m.saturating_mul(60).clamp(60, longest));
    let now = Utc::now();
    let expires = now + chrono::Duration::seconds(i64::try_from(lasts).unwrap_or(i64::MAX / 2));
    let reason = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| crate::auth::cut(r, LONGEST_REASON).to_owned());
    let grant = grant::ActiveModel {
        grant_id: Set(random_id()),
        staff: Set(session.username.clone()),
        username: Set(user.username.clone()),
        reason: Set(reason.clone()),
        via: Set(via.to_owned()),
        started: Set(now),
        expires: Set(expires),
        ended: Set(None),
        ended_by: Set(None),
        code_digest: Set(None),
        code_expires: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?;
    let token = state.auth.issue_impersonation(
        &user.username,
        &user.password_hash,
        &grant.grant_id,
        u64::try_from(expires.timestamp()).unwrap_or_default(),
    )?;
    let mut details = vec![("until", json!(expires.to_rfc3339()))];
    if let Some(reason) = reason {
        details.push(("reason", json!(reason)));
    }
    crate::login_log::impersonation(
        state,
        "impersonation_started",
        &session.username,
        &user.username,
        &details,
        via,
    )
    .await;
    tracing::info!(staff = %session.username, username = %user.username, via, "signed in as another account");
    Ok(Started { grant, token })
}

/// Ends the grant `grant_id`, for `by`. `false` if it had already ended or expired.
async fn end(
    state: &AdminState,
    grant_id: &str,
    by: &str,
    via: &'static str,
) -> Result<bool, AdminError> {
    let db = database(state)?;
    let Some(grant) = grant::Entity::find()
        .filter(grant::Column::GrantId.eq(grant_id))
        .one(db)
        .await?
    else {
        return Ok(false);
    };
    let now = Utc::now();
    let ended = grant::Entity::update_many()
        .col_expr(grant::Column::Ended, sea_orm::sea_query::Expr::value(now))
        .col_expr(
            grant::Column::EndedBy,
            sea_orm::sea_query::Expr::value(by.to_owned()),
        )
        .col_expr(
            grant::Column::CodeDigest,
            sea_orm::sea_query::Expr::value(Option::<String>::None),
        )
        .filter(grant::Column::GrantId.eq(grant_id))
        .filter(grant::Column::Ended.is_null())
        .exec(db)
        .await?
        .rows_affected
        == 1;
    if ended && grant.expires > now {
        crate::login_log::impersonation(
            state,
            "impersonation_ended",
            by,
            &grant.username,
            &[("started_by", json!(grant.staff))],
            via,
        )
        .await;
    }
    Ok(ended && grant.expires > now)
}

/// The sign-ins as other accounts that still stand, newest first; only those as `username`
/// if given.
async fn standing(
    db: &DatabaseConnection,
    username: Option<&str>,
) -> Result<Vec<grant::Model>, AdminError> {
    let mut select = grant::Entity::find()
        .filter(grant::Column::Ended.is_null())
        .filter(grant::Column::Expires.gt(Utc::now()));
    if let Some(username) = username {
        select = select.filter(grant::Column::Username.eq(username));
    }
    Ok(select.order_by_desc(grant::Column::Id).all(db).await?)
}

/// A code for the app to trade for the token of `grant`, kept as a digest.
async fn handoff_code(db: &DatabaseConnection, grant: &grant::Model) -> Result<String, AdminError> {
    let code = random_id();
    let mut row: grant::ActiveModel = grant.clone().into();
    row.code_digest = Set(Some(digest(&code)));
    row.code_expires = Set(Some(Utc::now() + chrono::Duration::seconds(CODE_SECS)));
    row.update(db).await?;
    Ok(code)
}

// ---- the API ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct StartBody {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    user_id: Option<i32>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    minutes: Option<u64>,
}

/// `POST /api/auth/impersonate`: a token for the account `username` (or `user_id`), for the
/// member of staff the request is logged in as.
pub(crate) async fn api_start(
    State(state): Shared,
    session: Session,
    Json(body): Json<StartBody>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    session.require_bearer()?;
    let db = database(&state)?;
    let target = match (body.username, body.user_id) {
        (Some(username), _) => username,
        (None, Some(id)) => {
            crate::users::user::Entity::find_by_id(id)
                .one(db)
                .await?
                .ok_or_else(|| AdminError::NotFound(format!("account `{id}`")))?
                .username
        }
        (None, None) => {
            return Err(AdminError::BadInput {
                field: "username".into(),
                message: "send the account's `username` or `user_id`".into(),
            }
            .into());
        }
    };
    let started = start(
        &state,
        &session,
        &target,
        body.reason.as_deref(),
        body.minutes,
        "api",
    )
    .await?;
    Ok((StatusCode::CREATED, Json(started.answer())))
}

#[derive(Deserialize, Default)]
struct EndBody {
    #[serde(default)]
    id: Option<String>,
}

/// `POST /api/auth/impersonate/end`: ends the sign-in the request is made under, or, for
/// staff who may sign in as others, the one whose `id` is sent.
pub(crate) async fn api_end(
    State(state): Shared,
    session: Session,
    body: Bytes,
) -> ApiResult<StatusCode> {
    session.require_bearer()?;
    let body: EndBody = if body.iter().all(u8::is_ascii_whitespace) {
        EndBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| AdminError::BadInput {
            field: "body".into(),
            message: format!("not a valid body: {e}"),
        })?
    };
    let (grant, by) = match (body.id, session.grant(), session.impersonator()) {
        (None, Some(grant), Some(staff)) => (grant.to_owned(), staff.to_owned()),
        (None, _, _) => {
            return Err(AdminError::Forbidden(
                "this request is not signed in as another account; send the `id` of the one to end"
                    .into(),
            )
            .into());
        }
        (Some(id), _, _) => {
            session.require_login()?;
            if !may_impersonate(&session.access) {
                return Err(AdminError::Forbidden(
                    "you do not have permission to sign in as other accounts".into(),
                )
                .into());
            }
            (id, session.username.clone())
        }
    };
    if end(&state, &grant, &by, "api").await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AdminError::NotFound("a sign-in that still stands with that id".into()).into())
    }
}

/// `GET /api/auth/impersonations`: the sign-ins as other accounts that still stand.
pub(crate) async fn api_list(
    State(state): Shared,
    session: Session,
) -> ApiResult<Json<serde_json::Value>> {
    session.require_bearer()?;
    session.require_login()?;
    let db = database(&state)?;
    if !may_impersonate(&session.access) {
        return Err(AdminError::Forbidden(
            "you do not have permission to sign in as other accounts".into(),
        )
        .into());
    }
    let grants: Vec<serde_json::Value> = standing(db, None).await?.iter().map(view).collect();
    Ok(Json(json!({ "impersonations": grants })))
}

#[derive(Deserialize)]
pub(crate) struct CodeBody {
    code: String,
}

/// `POST /api/auth/impersonate/code`: the token for a code the admin handed the app, once.
pub(crate) async fn api_code(
    State(state): Shared,
    Json(body): Json<CodeBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let refused = || {
        AdminError::custom(
            StatusCode::UNAUTHORIZED,
            "invalid_impersonation_code",
            "that code is not valid, was used, or took too long; start again from the admin",
        )
    };
    let db = database(&state)?;
    let digest = digest(body.code.trim());
    let now = Utc::now();
    let grant = grant::Entity::find()
        .filter(grant::Column::CodeDigest.eq(digest.as_str()))
        .one(db)
        .await?
        .ok_or_else(refused)?;
    // Spent now, whatever follows, and only once, even when two requests race.
    let spent = grant::Entity::update_many()
        .col_expr(
            grant::Column::CodeDigest,
            sea_orm::sea_query::Expr::value(Option::<String>::None),
        )
        .filter(grant::Column::Id.eq(grant.id))
        .filter(grant::Column::CodeDigest.eq(digest.as_str()))
        .exec(db)
        .await?
        .rows_affected
        == 1;
    if !spent
        || grant.code_expires.is_none_or(|until| until <= now)
        || grant.ended.is_some()
        || grant.expires <= now
    {
        return Err(refused().into());
    }
    let user = state
        .users
        .find(&grant.username)
        .await?
        .filter(|user| user.username == grant.username)
        .ok_or_else(refused)?;
    let token = state.auth.issue_impersonation(
        &user.username,
        &user.password_hash,
        &grant.grant_id,
        u64::try_from(grant.expires.timestamp()).unwrap_or_default(),
    )?;
    let expires_in = u64::try_from((grant.expires - now).num_seconds()).unwrap_or_default();
    Ok(Json(answer(&grant, &token, expires_in)))
}

// ---- the admin -------------------------------------------------------------------------

/// What the account page shows about signing in as the account.
#[derive(Serialize)]
pub(crate) struct AccountView {
    /// Whether the button is offered.
    can_start: bool,
    /// Why it is not, when that is worth saying.
    why_not: Option<String>,
    standing: Vec<StandingView>,
}

#[derive(Serialize)]
struct StandingView {
    id: String,
    staff: String,
    reason: Option<String>,
    started: String,
    expires: String,
}

/// `why` as a sentence: a capital letter and a full stop.
fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}.", first.to_uppercase(), chars.as_str())
    })
}

fn minute(at: chrono::DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// For the page of the account `account`, as `session` sees it; `None` when impersonation
/// is off.
pub(crate) async fn account_view(
    state: &AdminState,
    session: &Session,
    account: &crate::users::user::Model,
) -> Result<Option<AccountView>, AdminError> {
    let Ok(db) = database(state) else {
        return Ok(None);
    };
    let Some(config) = &state.impersonation else {
        return Ok(None);
    };
    let access = state.users.access(&account.username).await?;
    let why_not =
        match &access {
            // Nothing to explain on one's own page.
            _ if session.username == account.username => None,
            None => Some("This account cannot log in.".to_owned()),
            Some(access) => {
                match refusal(&session.username, &session.access, &account.username, access) {
                Some(why) => Some(sentence(why)),
                None if !access.is_staff() && config.handoff_url.is_none() => Some(
                    "This account does not use the admin, and no page of the app is set to take \
                     over (Impersonation::handoff_url)."
                        .to_owned(),
                ),
                None => None,
            }
            }
        };
    let can_start = why_not.is_none()
        && session.username != account.username
        && session.impersonator().is_none();
    let standing = standing(db, Some(&account.username))
        .await?
        .into_iter()
        .map(|grant| StandingView {
            id: grant.grant_id,
            staff: grant.staff,
            reason: grant.reason,
            started: minute(grant.started),
            expires: minute(grant.expires),
        })
        .collect();
    Ok(Some(AccountView {
        can_start,
        why_not,
        standing,
    }))
}

pub(crate) fn router(state: Arc<AdminState>) -> axum::Router {
    use axum::routing::post;
    let b = format!("{}/auth", state.base);
    axum::Router::new()
        .route(&format!("{b}/users/{{id}}/impersonate"), post(admin_start))
        .route(&format!("{b}/impersonation/end"), post(admin_end_own))
        .route(
            &format!("{b}/impersonations/{{grant}}/end"),
            post(admin_end),
        )
        .with_state(state)
}

fn form(body: &Bytes) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

fn field<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn own_cookie(state: &AdminState, token: String) -> Cookie<'static> {
    Cookie::build((OWN_COOKIE, token))
        .path(state.base.clone())
        .http_only(true)
        .same_site(SameSite::Strict)
        .secure(state.auth.cookie_secure)
        .build()
}

fn removal(state: &AdminState, name: &'static str) -> Cookie<'static> {
    Cookie::build((name, "")).path(state.base.clone()).build()
}

/// `POST /admin/auth/users/{id}/impersonate`: signs the member of staff in as the account,
/// here in the admin for staff accounts, otherwise in the app (see
/// [`Impersonation::handoff_url`]).
async fn admin_start(
    State(state): Shared,
    session: Session,
    jar: CookieJar,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, AdminError> {
    let form = form(&body);
    session.check_csrf(field(&form, "_csrf"))?;
    let db = database(&state)?;
    let id: i32 = id
        .parse()
        .map_err(|_| AdminError::NotFound(format!("user `{id}`")))?;
    let account = crate::users::user::Entity::find_by_id(id)
        .one(db)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("user `{id}`")))?;
    let handoff = state
        .impersonation
        .as_ref()
        .and_then(|config| config.handoff_url.clone());
    if !account.is_staff && handoff.is_none() {
        return Err(AdminError::Forbidden(
            "this account does not use the admin, and no page of the app is set to take over"
                .into(),
        ));
    }
    let started = start(
        &state,
        &session,
        &account.username,
        field(&form, "reason"),
        None,
        "admin",
    )
    .await?;
    if account.is_staff {
        let own = jar.get(COOKIE).map(|c| c.value().to_owned());
        let mut jar = jar.add(crate::handlers::session_cookie(&state, started.token));
        if let Some(own) = own {
            jar = jar.add(own_cookie(&state, own));
        }
        return Ok((jar, Redirect::to(&format!("{}/", state.base))).into_response());
    }
    let code = handoff_code(db, &started.grant).await?;
    let url = handoff.unwrap_or_default();
    let encoded: String = url::form_urlencoded::byte_serialize(code.as_bytes()).collect();
    Ok(Redirect::to(&format!("{url}#impersonation_code={encoded}")).into_response())
}

/// `POST /admin/auth/impersonation/end`: ends the sign-in as another account the admin is
/// under, back to the member of staff's own login if it still stands.
async fn admin_end_own(
    State(state): Shared,
    session: Session,
    jar: CookieJar,
    body: Bytes,
) -> Result<Response, AdminError> {
    let form = form(&body);
    session.check_csrf(field(&form, "_csrf"))?;
    let (Some(grant), Some(staff)) = (session.grant(), session.impersonator()) else {
        return Ok(Redirect::to(&format!("{}/", state.base)).into_response());
    };
    end(&state, grant, staff, "admin").await?;
    let own = jar
        .get(OWN_COOKIE)
        .map(|c| c.value().to_owned())
        .filter(|token| {
            state
                .auth
                .verify(token)
                .is_some_and(|claims| claims.imp.is_none() && claims.sub == staff)
        });
    let jar = jar.remove(removal(&state, OWN_COOKIE));
    let back = format!("{}/auth/users?notice=impersonation_ended", state.base);
    Ok(match own {
        Some(own) => (
            jar.add(crate::handlers::session_cookie(&state, own)),
            Redirect::to(&back),
        )
            .into_response(),
        None => (
            jar.remove(removal(&state, COOKIE)),
            Redirect::to(&format!("{}/login", state.base)),
        )
            .into_response(),
    })
}

/// `POST /admin/auth/impersonations/{grant}/end`: ends someone's sign-in as an account.
async fn admin_end(
    State(state): Shared,
    session: Session,
    Path(grant_id): Path<String>,
    body: Bytes,
) -> Result<Response, AdminError> {
    let form = form(&body);
    session.check_csrf(field(&form, "_csrf"))?;
    session.require_login()?;
    if !may_impersonate(&session.access) {
        return Err(AdminError::Forbidden(
            "you do not have permission to sign in as other accounts".into(),
        ));
    }
    end(&state, &grant_id, &session.username, "admin").await?;
    let back = match field(&form, "back").and_then(|id| id.parse::<i32>().ok()) {
        Some(id) => format!("{}/auth/users/{id}?notice=impersonation_ended", state.base),
        None => format!("{}/auth/users?notice=impersonation_ended", state.base),
    };
    Ok(Redirect::to(&back).into_response())
}

/// When the admin logs out while signed in as another account: the grant ends, and the
/// member of staff's own login is forgotten too.
pub(crate) async fn on_logout(state: &AdminState, session: &Session, jar: CookieJar) -> CookieJar {
    if let (Some(grant), Some(staff)) = (session.grant(), session.impersonator())
        && let Err(error) = end(state, grant, staff, "admin").await
    {
        tracing::warn!(%error, "could not end a sign-in as another account at logout");
    }
    if let Some(own) = jar.get(OWN_COOKIE)
        && let Some(claims) = state.auth.verify(own.value())
    {
        crate::auth::end_login(state, &claims);
    }
    jar.remove(removal(state, OWN_COOKIE))
}
