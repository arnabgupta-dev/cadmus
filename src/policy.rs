//! A permission policy of the project's own: code that decides who may do what to which
//! record, on top of (or instead of) the permissions given to accounts and groups. Set it
//! with [`crate::App::policy`].

use std::sync::Arc;

use async_trait::async_trait;

use crate::access::Action;
use crate::auth::CurrentUser;
use crate::error::AdminError;
use crate::resource::{Filter, Row};

/// Decides who may do what to which record, for the admin and the REST API (and your own
/// routes, through [`CurrentUser::can`]). Every method has a default that keeps today's
/// behaviour, so implement only what you need.
///
/// ```ignore
/// use cadmus::{Action, CurrentUser, Filter, FilterOp, Policy, Row};
///
/// /// Editors may change only the posts of their own desk, and nobody deletes a published one.
/// struct Desks;
///
/// #[async_trait::async_trait]
/// impl Policy for Desks {
///     async fn allows_record(&self, user: &CurrentUser, model: &str, action: Action, row: &Row)
///         -> Result<bool, cadmus::AdminError>
///     {
///         if model != "post" || user.is_superuser() {
///             return Ok(true);
///         }
///         let desk = row.get("desk").and_then(|v| v.as_str()).unwrap_or_default();
///         let published = row.get("published").and_then(|v| v.as_bool()).unwrap_or(false);
///         Ok(match action {
///             Action::Delete => !published,
///             // Asked of a new post as it would be saved, and of a changed post both as it
///             // is and as it would be: nobody moves a post to another desk either.
///             Action::Add | Action::Change => desk == desk_of(user.username()),
///             Action::View => true,
///         })
///     }
/// }
///
/// app.policy(Desks)
/// ```
#[async_trait]
pub trait Policy: Send + Sync + 'static {
    /// Whether `user` may do `action` on `model` at all: whether its list, its Add button and
    /// its pages are there. `allowed` is what the account's permissions say (always `true`
    /// for a superuser); returning it keeps them. A read-only API key may only view, whatever
    /// this says.
    ///
    /// This runs often (for every model on each admin page), so keep it quick: no database
    /// calls here.
    fn allows(&self, user: &CurrentUser, model: &str, action: Action, allowed: bool) -> bool {
        let _ = (user, model, action);
        allowed
    }

    /// Whether `user` may do `action` to this record of `model`, asked only when
    /// [`Policy::allows`] said yes. A record that may not be viewed is answered as not found,
    /// so its id is not confirmed. Default: yes.
    ///
    /// - [`Action::Add`]: asked of the new record as it would be saved (without the id the
    ///   database gives it).
    /// - [`Action::Change`]: asked of the record as it is; the change itself is then asked of
    ///   [`Policy::allows_change`], which by default asks this again of the record as it
    ///   would be saved.
    /// - [`Action::View`] and [`Action::Delete`]: asked of the record as it is.
    ///
    /// # Errors
    /// Any error of yours stops the request with it.
    async fn allows_record(
        &self,
        user: &CurrentUser,
        model: &str,
        action: Action,
        record: &Row,
    ) -> Result<bool, AdminError> {
        let _ = (user, model, action, record);
        Ok(true)
    }

    /// Whether `user` may make this change to a record of `model`: `before` is the record as
    /// it is, which [`Policy::allows_record`] already let them change, and `after` the record
    /// as it would be saved. Default: [`Policy::allows_record`] with [`Action::Change`] asked
    /// of `after`, so that a change cannot take a record where the account could not change
    /// it (to another desk, to another owner).
    ///
    /// Override it for rules about the change itself, such as "a draft may be published, but
    /// a published post not edited", which would otherwise refuse publishing: look at
    /// `before` for what may be changed and at `after` for where it may go.
    ///
    /// # Errors
    /// Any error of yours stops the request with it.
    async fn allows_change(
        &self,
        user: &CurrentUser,
        model: &str,
        before: &Row,
        after: &Row,
    ) -> Result<bool, AdminError> {
        let _ = before;
        self.allows_record(user, model, Action::Change, after).await
    }

    /// Conditions added to every list of `model` that `user` sees (the admin's list, the REST
    /// API's, search boxes and counts), so that lists show only the records
    /// [`Policy::allows_record`] lets them view. Default: none.
    ///
    /// # Errors
    /// Any error of yours stops the request with it.
    async fn scope(&self, user: &CurrentUser, model: &str) -> Result<Vec<Filter>, AdminError> {
        let _ = (user, model);
        Ok(Vec::new())
    }
}

/// The app's policy, as sessions carry it.
#[derive(Clone)]
pub(crate) struct Shared(pub(crate) Arc<dyn Policy>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Policy")
    }
}
