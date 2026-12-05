//! Who may get an account by signing up, kept in the database and edited by superusers on
//! the admin's Sign-up page: domains whose addresses may sign up, and single addresses
//! invited to, each with groups to put the new account in and an optional end date. They add
//! to `auth.signup` in the settings.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{NaiveDate, Utc};
use minijinja::context;
use minijinja::value::{Serde, Value};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, Set,
};
use serde::{Deserialize, Serialize};

use crate::AdminState;
use crate::auth::Session;
use crate::error::AdminError;
use crate::handlers::render;
use crate::oauth::Methods;
use crate::settings::Signup;
use crate::users::user;

/// The `auth_signup_rule` entity.
pub(crate) mod signup_rule {
    use sea_orm::entity::prelude::*;

    /// The `auth_signup_rule` table (with the prefix of [`crate::set_table_prefix`], if any).
    #[derive(Copy, Clone, Default, Debug, DeriveEntity)]
    pub struct Entity;

    impl EntityName for Entity {
        fn table_name(&self) -> &'static str {
            crate::tables::name("auth_signup_rule")
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        /// `domain` or `address`.
        pub kind: String,
        /// A domain (`acme.com`) or an address (`ada@example.com`), in lower case. Addresses
        /// hold an `@` and domains do not, so one column keeps both unique.
        #[sea_orm(unique)]
        pub value: String,
        /// Groups the new account is put in, by name, one per line.
        pub groups: String,
        pub note: Option<String>,
        /// When it stops letting people sign up; `None` for never.
        pub expires: Option<DateTimeUtc>,
        pub created: DateTimeUtc,
        pub created_by: Option<String>,
        /// When someone last signed up through it.
        pub used: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// What lets an address sign up.
#[derive(Debug, Clone)]
pub(crate) struct Allowed {
    /// The groups to put the account in: `auth.signup_groups`, then the rule's.
    pub(crate) groups: Vec<String>,
    /// The rule that matched, if one did.
    rule: Option<i32>,
}

/// The rule for `email`, if one lets it sign up now: the address itself before its domain.
async fn matching_rule(
    db: &DatabaseConnection,
    email: &str,
) -> Result<Option<signup_rule::Model>, AdminError> {
    let email = email.trim().to_lowercase();
    let Some((_, domain)) = email.rsplit_once('@') else {
        return Ok(None);
    };
    let rules = signup_rule::Entity::find()
        .filter(signup_rule::Column::Value.is_in([email.as_str(), domain]))
        .filter(
            Condition::any()
                .add(signup_rule::Column::Expires.is_null())
                .add(signup_rule::Column::Expires.gt(Utc::now())),
        )
        .all(db)
        .await?;
    Ok(rules
        .iter()
        .find(|r| r.kind == "address" && r.value == email)
        .or_else(|| {
            rules
                .iter()
                .find(|r| r.kind == "domain" && r.value == domain)
        })
        .cloned())
}

/// Whether `email`, which has no account, may get one, and with which groups: if the
/// settings allow it, or a rule on the Sign-up page does.
///
/// # Errors
/// What reading the rules returns, except a missing table (before `migrate`), which counts
/// as no rules.
pub(crate) async fn allowed(
    db: &DatabaseConnection,
    methods: &Methods,
    email: &str,
) -> Result<Option<Allowed>, AdminError> {
    let by_settings = methods.signup_allows(email);
    let rule = match matching_rule(db, email).await {
        Ok(rule) => rule,
        Err(error) => {
            tracing::warn!(%error, "cannot read the sign-up rules; run `migrate`");
            None
        }
    };
    if !by_settings && rule.is_none() {
        return Ok(None);
    }
    let mut groups = methods.signup_groups.clone();
    if let Some(rule) = &rule {
        for name in rule.groups.lines().map(str::trim).filter(|n| !n.is_empty()) {
            if !groups.iter().any(|g| g == name) {
                groups.push(name.to_owned());
            }
        }
    }
    Ok(Some(Allowed {
        groups,
        rule: rule.map(|r| r.id),
    }))
}

/// Creates the account of someone `allowed` lets sign up, as [`crate::users::signup`] does,
/// and notes that the rule was used.
///
/// # Errors
/// What creating the account returns.
pub(crate) async fn sign_up(
    db: &DatabaseConnection,
    allowed: &Allowed,
    email: &str,
    names: (Option<String>, Option<String>),
    staff: bool,
    source: &str,
) -> Result<user::Model, AdminError> {
    let account =
        crate::users::signup(db, email, names.0, names.1, &allowed.groups, staff, source).await?;
    if let Some(id) = allowed.rule {
        signup_rule::Entity::update_many()
            .col_expr(
                signup_rule::Column::Used,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(signup_rule::Column::Id.eq(id))
            .exec(db)
            .await?;
    }
    Ok(account)
}

// ---- the admin's Sign-up page ---------------------------------------------------------------

type Shared = State<Arc<AdminState>>;

pub(crate) fn router(state: Arc<AdminState>) -> Router {
    let b = format!("{}/auth/signup", state.base);
    Router::new()
        .route(&b, get(page).post(add))
        .route(&format!("{b}/{{id}}/delete"), post(remove))
        .with_state(state)
}

fn database(state: &AdminState) -> Result<&DatabaseConnection, AdminError> {
    state
        .accounts
        .as_ref()
        .ok_or_else(|| AdminError::NotFound("sign-up rules need the built-in accounts".into()))
}

#[derive(Serialize)]
struct RuleView {
    id: i32,
    kind: String,
    value: String,
    groups: Vec<String>,
    note: Option<String>,
    expires: Option<String>,
    expired: bool,
    created: String,
    created_by: Option<String>,
    used: Option<String>,
}

impl From<signup_rule::Model> for RuleView {
    fn from(rule: signup_rule::Model) -> Self {
        let day = |at: chrono::DateTime<Utc>| at.format("%Y-%m-%d").to_string();
        Self {
            id: rule.id,
            kind: rule.kind,
            value: rule.value,
            groups: rule
                .groups
                .lines()
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(str::to_owned)
                .collect(),
            note: rule.note,
            // Stored as the start of the day after the last one.
            expires: rule
                .expires
                .map(|at| day(at - chrono::Duration::seconds(1))),
            expired: rule.expires.is_some_and(|at| at <= Utc::now()),
            created: day(rule.created),
            created_by: rule.created_by,
            used: rule.used.map(day),
        }
    }
}

/// What the settings say, in a sentence, above the rules.
fn settings_text(signup: &Signup) -> String {
    match signup {
        Signup::Closed => "In the settings, sign-up is closed: only the rules here let people \
                           make an account."
            .to_owned(),
        Signup::Open => "In the settings, anyone with a verified address may make an account; \
                         the rules here only add groups."
            .to_owned(),
        Signup::Domains(domains) => format!(
            "In the settings, addresses at {} may make an account; the rules here add to them.",
            domains.join(", ")
        ),
    }
}

#[derive(Default)]
struct RuleForm {
    csrf: String,
    kind: String,
    value: String,
    note: String,
    expires: String,
    /// Group names, sent as `group=a&group=b`.
    groups: Vec<String>,
}

impl RuleForm {
    fn parse(body: &str) -> Self {
        let mut form = Self::default();
        for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
            let value = value.into_owned();
            match key.as_ref() {
                "_csrf" => form.csrf = value,
                "kind" => form.kind = value,
                "value" => form.value = value,
                "note" => form.note = value,
                "expires" => form.expires = value,
                "group" if !value.is_empty() => form.groups.push(value),
                _ => {}
            }
        }
        form
    }
}

#[derive(Deserialize)]
struct NoticeQuery {
    notice: Option<String>,
}

fn notice(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "added" => "Rule added.",
        "removed" => "Rule removed.",
        _ => return None,
    })
}

async fn show(
    state: &AdminState,
    session: &Session,
    form: &RuleForm,
    error: Option<String>,
    notice: Option<&'static str>,
) -> Result<Html<String>, AdminError> {
    let db = database(state)?;
    let rules: Vec<RuleView> = signup_rule::Entity::find()
        .order_by_asc(signup_rule::Column::Kind)
        .order_by_asc(signup_rule::Column::Value)
        .all(db)
        .await?
        .into_iter()
        .map(RuleView::from)
        .collect();
    let groups: Vec<String> = crate::users::all_groups(db)
        .await?
        .into_iter()
        .map(|g| g.name)
        .collect();
    render(
        state,
        "signup.html",
        Some(session),
        context! {
            section => "signup",
            rules => Value::from(Serde(&rules)),
            all_groups => groups,
            settings_text => settings_text(&state.auth.methods.signup),
            form_kind => if form.kind.is_empty() { "domain" } else { form.kind.as_str() },
            form_value => &form.value,
            form_note => &form.note,
            form_expires => &form.expires,
            form_groups => &form.groups,
            error,
            notice,
        },
    )
}

async fn page(
    State(state): Shared,
    session: Session,
    Query(query): Query<NoticeQuery>,
) -> Result<Html<String>, AdminError> {
    session.require_superuser()?;
    show(
        &state,
        &session,
        &RuleForm::default(),
        None,
        notice(query.notice.as_deref()),
    )
    .await
}

/// Checks and normalises the value of a rule.
fn checked_value(kind: &str, value: &str) -> Result<String, String> {
    let value = value.trim().to_lowercase();
    let simple = |text: &str| {
        !text.is_empty()
            && !text.starts_with('.')
            && !text.ends_with('.')
            && text.contains('.')
            && !text.contains("..")
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    };
    match kind {
        "domain" => {
            let domain = value.trim_start_matches('@');
            if simple(domain) {
                Ok(domain.to_owned())
            } else {
                Err(format!("`{value}` is not a domain, such as acme.com"))
            }
        }
        "address" => match value.rsplit_once('@') {
            Some((local, domain))
                if !local.is_empty() && !local.contains(char::is_whitespace) && simple(domain) =>
            {
                Ok(value)
            }
            _ => Err(format!("`{value}` is not an e-mail address")),
        },
        _ => Err("choose a domain or an address".to_owned()),
    }
}

async fn add(State(state): Shared, session: Session, body: String) -> Result<Response, AdminError> {
    let form = RuleForm::parse(&body);
    session.check_csrf(Some(&form.csrf))?;
    session.require_superuser()?;
    let db = database(&state)?;
    let refused = |message: String| async {
        show(&state, &session, &form, Some(message), None)
            .await
            .map(IntoResponse::into_response)
    };
    let value = match checked_value(&form.kind, &form.value) {
        Ok(value) => value,
        Err(message) => return refused(message).await,
    };
    let expires = match form.expires.trim() {
        "" => None,
        text => match NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            // Through the whole of the last day, in UTC.
            Ok(day) => Some(
                day.succ_opt()
                    .unwrap_or(day)
                    .and_hms_opt(0, 0, 0)
                    .unwrap_or_default()
                    .and_utc(),
            ),
            Err(_) => return refused(format!("`{text}` is not a date")).await,
        },
    };
    let known: Vec<String> = crate::users::all_groups(db)
        .await?
        .into_iter()
        .map(|g| g.name)
        .collect();
    if let Some(unknown) = form.groups.iter().find(|g| !known.contains(g)) {
        return refused(format!("there is no group `{unknown}`")).await;
    }
    if signup_rule::Entity::find()
        .filter(signup_rule::Column::Value.eq(value.as_str()))
        .one(db)
        .await?
        .is_some()
    {
        return refused(format!("there is a rule for `{value}` already")).await;
    }
    let note = form.note.trim();
    signup_rule::ActiveModel {
        kind: Set(form.kind.clone()),
        value: Set(value.clone()),
        groups: Set(form.groups.join("\n")),
        note: Set((!note.is_empty()).then(|| note.to_owned())),
        expires: Set(expires),
        created: Set(Utc::now()),
        created_by: Set(Some(session.username.clone())),
        used: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?;
    tracing::info!(by = %session.username, kind = %form.kind, %value, "sign-up rule added");
    Ok(Redirect::to(&format!("{}/auth/signup?notice=added", state.base)).into_response())
}

#[derive(Deserialize)]
struct DeleteForm {
    #[serde(default, rename = "_csrf")]
    csrf: String,
}

async fn remove(
    State(state): Shared,
    session: Session,
    Path(id): Path<i32>,
    axum::Form(form): axum::Form<DeleteForm>,
) -> Result<Response, AdminError> {
    session.check_csrf(Some(&form.csrf))?;
    session.require_superuser()?;
    let db = database(&state)?;
    let rule = signup_rule::Entity::find_by_id(id)
        .one(db)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("sign-up rule {id}")))?;
    signup_rule::Entity::delete_by_id(id).exec(db).await?;
    tracing::info!(by = %session.username, value = %rule.value, "sign-up rule removed");
    Ok(Redirect::to(&format!("{}/auth/signup?notice=removed", state.base)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_checked_and_put_in_lower_case() {
        assert_eq!(checked_value("domain", " @Acme.COM ").unwrap(), "acme.com");
        assert_eq!(
            checked_value("domain", "eu.acme-corp.io").unwrap(),
            "eu.acme-corp.io"
        );
        for bad in [
            "",
            "acme",
            "acme..com",
            ".acme.com",
            "ada@acme.com",
            "acme com",
        ] {
            assert!(checked_value("domain", bad).is_err(), "{bad}");
        }
        assert_eq!(
            checked_value("address", "Ada.Lovelace@Example.com").unwrap(),
            "ada.lovelace@example.com"
        );
        for bad in ["", "ada", "@example.com", "ada@example", "a da@example.com"] {
            assert!(checked_value("address", bad).is_err(), "{bad}");
        }
        assert!(checked_value("other", "acme.com").is_err());
    }
}
