//! Logins in the audit log: each login, failed attempt, lock-out and logout is an entry of
//! the model `auth_login`, whose record id is the account's username (or the name typed, for
//! a name that matches no account).
//!
//! An entry that cannot be written is logged as a warning; it never stops a login.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

use crate::AdminState;
use crate::audit::AuditEntry;

/// The model name of login entries.
pub(crate) const MODEL: &str = "auth_login";

tokio::task_local! {
    /// The client address of the request being answered, for the entries it writes.
    static CLIENT: Option<IpAddr>;
}

/// Remembers each request's client address while it is answered, so that entries can carry
/// it without every login path passing it along.
pub(crate) async fn remember_client(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let address = state.auth.client_ip(&parts);
    CLIENT
        .scope(address, next.run(Request::from_parts(parts, body)))
        .await
}

/// What happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A login completed.
    LoggedIn,
    /// A wrong password, or a name that matches no account.
    WrongPassword,
    /// A wrong or reused authenticator code, or recovery code.
    WrongCode,
    /// Refused for having used up its attempts.
    LockedOut,
    /// A logout.
    LoggedOut,
}

impl Event {
    fn action(self) -> &'static str {
        match self {
            Self::LoggedIn => "login",
            Self::WrongPassword | Self::WrongCode => "login_failed",
            Self::LockedOut => "locked_out",
            Self::LoggedOut => "logout",
        }
    }

    fn reason(self) -> Option<&'static str> {
        match self {
            Self::WrongPassword => Some("wrong password"),
            Self::WrongCode => Some("wrong code"),
            _ => None,
        }
    }
}

/// Where the login happened: `admin`, or `api` for the API's logins (those of apps).
pub(crate) type Place = &'static str;

/// Writes an entry for `event` on account `username`, if the audit log is on.
pub(crate) async fn note(state: &AdminState, event: Event, username: &str, place: Place) {
    let Some(db) = &state.audit else {
        return;
    };
    let address = CLIENT.try_with(|address| *address).ok().flatten();
    let mut entry = AuditEntry::new(MODEL, username, event.action()).label(username);
    if let Some(address) = address {
        entry = entry.change("address", serde_json::Value::Null, address.to_string());
    }
    if let Some(reason) = event.reason() {
        entry = entry.change("reason", serde_json::Value::Null, reason);
    }
    let written = crate::audit::record_as(db, entry, Some(username), place).await;
    if let Err(error) = written {
        tracing::warn!(%error, %username, action = event.action(), "could not write a login to the audit log");
    }
}

/// Writes an entry for a member of staff, `staff`, signing in as the account `username`, or
/// for the end of it (`action`), on the account's logins.
pub(crate) async fn impersonation(
    state: &AdminState,
    action: &str,
    staff: &str,
    username: &str,
    details: &[(&str, serde_json::Value)],
    place: Place,
) {
    let Some(db) = &state.audit else {
        return;
    };
    let address = CLIENT.try_with(|address| *address).ok().flatten();
    let mut entry = AuditEntry::new(MODEL, username, action).label(username);
    if let Some(address) = address {
        entry = entry.change("address", serde_json::Value::Null, address.to_string());
    }
    for (field, value) in details {
        entry = entry.change(*field, serde_json::Value::Null, value.clone());
    }
    if let Err(error) = crate::audit::record_as(db, entry, Some(staff), place).await {
        tracing::warn!(%error, %username, action, "could not write a sign-in as another account to the audit log");
    }
}

/// Writes an entry for a change to the credentials or powers of account `username` (an API
/// key made or revoked, made a superuser from the command line, ...), on the account's own
/// record so that its History page shows it. `by` made the change, through `via`.
pub(crate) async fn account_change(
    audit: &sea_orm::DatabaseConnection,
    username: &str,
    action: &str,
    details: &[(&str, serde_json::Value)],
    by: Option<&str>,
    via: &str,
) {
    let id = match crate::users::find_account(audit, username).await {
        Ok(Some(account)) => account.id.to_string(),
        _ => username.to_owned(),
    };
    let mut entry = AuditEntry::new("auth_user", id, action).label(username);
    for (field, value) in details {
        entry = entry.change(*field, serde_json::Value::Null, value.clone());
    }
    if let Err(error) = crate::audit::record_as(audit, entry, by, via).await {
        tracing::warn!(%error, %username, action, "could not write a change to the audit log");
    }
}
