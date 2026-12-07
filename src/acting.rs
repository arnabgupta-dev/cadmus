//! Who is making a change, for code that runs during it without being handed the request:
//! SeaORM's `before_save` and `after_save` hooks, custom resources and bulk actions.
//!
//! Cadmus sets it around every save, delete and action it makes for the admin and the REST
//! API; [`acting_user`] reads it. Your own routes set it with [`act_as`].

use std::future::Future;

use crate::access::Access;
use crate::auth::{CurrentUser, Session};

tokio::task_local! {
    static ACTING: Actor;
}

/// The account a change is made for, as [`acting_user`] returns it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Actor {
    /// The account's login name.
    pub username: String,
    /// Everything the account may do.
    pub access: Access,
    /// Where the change came from.
    pub via: Via,
    /// The member of staff signed in as this account who made the change, if one did (see
    /// [`crate::App::impersonation`]). The audit log records them with it.
    pub impersonator: Option<String>,
}

/// Where a change came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Via {
    /// A page of the admin.
    Admin,
    /// The REST API, with a login token.
    Api,
    /// The REST API, with an API key.
    ApiKey,
    /// Your own code, through [`act_as`].
    App,
}

impl Actor {
    /// Whether the account is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.access.is_superuser()
    }

    /// The built-in account (`auth_user` row) of this user, for hooks that store who made
    /// a change. `None` if there is none, as with accounts kept elsewhere.
    ///
    /// # Errors
    /// [`crate::AdminError::Db`] if the database cannot be read.
    pub async fn account<C: sea_orm::ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Option<crate::users::user::Model>, crate::AdminError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        Ok(crate::users::user::Entity::find()
            .filter(crate::users::user::Column::Username.eq(self.username.as_str()))
            .one(db)
            .await?)
    }
}

/// Who the current save, delete or action is for: `None` outside one (a migration, a
/// command, a background task) unless the code was run with [`act_as`].
///
/// ```ignore
/// #[async_trait::async_trait]
/// impl ActiveModelBehavior for ActiveModel {
///     async fn before_save<C: ConnectionTrait>(mut self, db: &C, insert: bool) -> Result<Self, DbErr> {
///         if insert && let Some(actor) = cadmus::acting_user() {
///             self.created_by = Set(Some(actor.username));
///         }
///         Ok(self)
///     }
/// }
/// ```
///
/// It is kept for the task running the change: work moved to another task with
/// `tokio::spawn` does not see it unless that work calls [`act_as`] itself.
#[must_use]
pub fn acting_user() -> Option<Actor> {
    ACTING.try_with(Clone::clone).ok()
}

/// Runs `work` with `user` as the [`acting_user`], as Cadmus does for its own pages and API.
///
/// ```ignore
/// async fn refund(user: CurrentUser, State(db): State<DatabaseConnection>) -> ApiResult<()> {
///     cadmus::act_as(&user, async {
///         payment.into_active_model().save(&db).await // its hooks see `user`
///     }).await?;
///     Ok(())
/// }
/// ```
pub async fn act_as<F: Future>(user: &CurrentUser, work: F) -> F::Output {
    let actor = Actor {
        username: user.username().to_owned(),
        access: user.access().clone(),
        via: Via::App,
        impersonator: user.impersonator().map(str::to_owned),
    };
    ACTING.scope(actor, work).await
}

/// Runs `work` for the account of `session`.
pub(crate) async fn scope<F: Future>(session: &Session, via: Via, work: F) -> F::Output {
    let via = if via == Via::Api && session.is_api_key() {
        Via::ApiKey
    } else {
        via
    };
    let actor = Actor {
        username: session.username.clone(),
        access: session.access.clone(),
        via,
        impersonator: session.impersonator().map(str::to_owned),
    };
    ACTING.scope(actor, work).await
}
