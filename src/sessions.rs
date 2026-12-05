//! Refresh tokens: an app's login, kept going after its short-lived access token expires.
//!
//! Each login starts a *family*. Using a refresh token spends it and gives the next one in the
//! family. Presenting a spent token again means it was copied, so the whole family is ended:
//! whoever holds the current token has to log in again too, and the copy is useless. Only
//! within a few seconds of its being spent is it taken for a client trying again (see
//! [`REUSE_GRACE`]).

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use sha2::Digest;

use crate::error::AdminError;
use crate::users::refresh_token;

/// Starts every refresh token, so a leaked one is easy to recognise in logs and scanners.
const PREFIX: &str = "cadmus_rt_";

/// A new random token, as the app receives it.
fn new_token() -> String {
    let random: String = rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{PREFIX}{random}")
}

/// What is stored for a token. It is long and random, so a plain hash is enough.
fn digest(token: &str) -> Option<String> {
    let random = token.strip_prefix(PREFIX)?;
    if random.len() != 64 || !random.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digest = sha2::Sha256::digest(format!("cadmus-refresh-token:{token}").as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// How long logins last.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lifetime {
    /// How long a refresh token lasts unused.
    pub(crate) ttl_secs: u64,
    /// The longest a login lasts from when it started; `0` for no limit.
    pub(crate) max_secs: u64,
}

fn seconds(secs: u64) -> chrono::Duration {
    chrono::Duration::seconds(
        i64::try_from(secs)
            .unwrap_or(i64::MAX)
            .min(100 * 365 * 24 * 3600),
    )
}

/// When a token made now for a login that started at `started` expires.
fn expiry(
    lifetime: Lifetime,
    started: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    let unused = now + seconds(lifetime.ttl_secs);
    if lifetime.max_secs == 0 {
        unused
    } else {
        unused.min(started + seconds(lifetime.max_secs))
    }
}

/// A new refresh token, and how many seconds it lasts.
#[derive(Debug)]
pub(crate) struct Issued {
    pub(crate) token: String,
    pub(crate) expires_in: u64,
}

async fn insert(
    db: &DatabaseConnection,
    user_id: i32,
    family: &str,
    password_print: &str,
    started: chrono::DateTime<chrono::Utc>,
    lifetime: Lifetime,
) -> Result<Option<Issued>, AdminError> {
    let now = chrono::Utc::now();
    let expires = expiry(lifetime, started, now);
    // A login past its longest lifetime gets no more tokens.
    let Ok(expires_in) = u64::try_from((expires - now).num_seconds()) else {
        return Ok(None);
    };
    if expires_in == 0 {
        return Ok(None);
    }
    let token = new_token();
    let digest = digest(&token).expect("a new token is well formed");
    refresh_token::ActiveModel {
        user_id: Set(user_id),
        family: Set(family.to_owned()),
        digest: Set(digest),
        password_print: Set(password_print.to_owned()),
        created: Set(now),
        started: Set(Some(started)),
        expires: Set(expires),
        used: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(Some(Issued { token, expires_in }))
}

/// Starts a login: the first refresh token of a new family. `password_print` is the
/// fingerprint of the account's password hash, so a password change ends the login.
pub(crate) async fn start(
    db: &DatabaseConnection,
    user_id: i32,
    password_print: &str,
    lifetime: Lifetime,
) -> Result<Issued, AdminError> {
    // Tidy up this account's expired tokens while we are here, and now and then everyone's,
    // for the logins nobody came back to.
    refresh_token::Entity::delete_many()
        .filter(refresh_token::Column::UserId.eq(user_id))
        .filter(refresh_token::Column::Expires.lt(chrono::Utc::now()))
        .exec(db)
        .await?;
    sweep(db).await;
    let family: String = rand::random::<[u8; 16]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let issued = insert(
        db,
        user_id,
        &family,
        password_print,
        chrono::Utc::now(),
        lifetime,
    )
    .await?;
    Ok(issued.expect("a login that starts now has time left"))
}

/// The current, unexpired token with this value. A spent token ends its whole family and
/// gives `None`, as does anything unknown or expired.
pub(crate) async fn find(
    db: &DatabaseConnection,
    token: &str,
) -> Result<Option<refresh_token::Model>, AdminError> {
    let Some(digest) = digest(token.trim()) else {
        return Ok(None);
    };
    let Some(found) = refresh_token::Entity::find()
        .filter(refresh_token::Column::Digest.eq(digest))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    if let Some(used) = found.used
        && chrono::Utc::now() - used < REUSE_GRACE
        && found.expires > chrono::Utc::now()
    {
        // The same token again moments after it was spent: a client trying again after an
        // answer that never reached it, or two tabs refreshing at once, rather than a thief.
        return Ok(Some(found));
    }
    if found.used.is_some() {
        tracing::warn!(
            user_id = found.user_id,
            "a spent refresh token was used again; ending that login"
        );
        end_family(db, &found.family).await?;
        return Ok(None);
    }
    if found.expires <= chrono::Utc::now() {
        return Ok(None);
    }
    Ok(Some(found))
}

/// Spends `current` and returns the next token of its family; `None`, ending the family,
/// once the login has lasted as long as it may.
///
/// A token spent moments ago ([`REUSE_GRACE`], see [`find`]), or meanwhile by a request
/// racing this one, is a client trying again: the token it was swapped for is replaced by
/// the new one, so that the login keeps a single token in use.
pub(crate) async fn rotate(
    db: &DatabaseConnection,
    current: &refresh_token::Model,
    lifetime: Lifetime,
) -> Result<Option<Issued>, AdminError> {
    let spent = current.used.is_none()
        && refresh_token::Entity::update_many()
            .col_expr(refresh_token::Column::Used, Expr::value(chrono::Utc::now()))
            .filter(refresh_token::Column::Id.eq(current.id))
            .filter(refresh_token::Column::Used.is_null())
            .exec(db)
            .await?
            .rows_affected
            == 1;
    if !spent {
        refresh_token::Entity::delete_many()
            .filter(refresh_token::Column::Family.eq(&current.family))
            .filter(refresh_token::Column::Used.is_null())
            .exec(db)
            .await?;
    }
    // Spent tokens are kept until they expire, to notice one used again; then they go.
    refresh_token::Entity::delete_many()
        .filter(refresh_token::Column::Family.eq(&current.family))
        .filter(refresh_token::Column::Expires.lt(chrono::Utc::now()))
        .exec(db)
        .await?;
    // Logins from before 0.5 did not record when they started: they count from now.
    let started = current.started.unwrap_or_else(chrono::Utc::now);
    let next = insert(
        db,
        current.user_id,
        &current.family,
        &current.password_print,
        started,
        lifetime,
    )
    .await?;
    if next.is_none() {
        end_family(db, &current.family).await?;
    }
    Ok(next)
}

/// How soon after a refresh token was spent it may be sent again as a retry.
pub(crate) const REUSE_GRACE: chrono::Duration = chrono::Duration::seconds(15);

/// How often expired refresh tokens of every account are deleted, at most.
const SWEEP_EVERY_SECS: i64 = 3600;

/// Deletes every account's expired refresh tokens, at most once in [`SWEEP_EVERY_SECS`] in
/// this process. A failure is logged.
async fn sweep(db: &DatabaseConnection) {
    static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let now = chrono::Utc::now();
    let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if now.timestamp() - last < SWEEP_EVERY_SECS
        || LAST
            .compare_exchange(
                last,
                now.timestamp(),
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
    {
        return;
    }
    if let Err(error) = refresh_token::Entity::delete_many()
        .filter(refresh_token::Column::Expires.lt(now))
        .exec(db)
        .await
    {
        tracing::warn!(%error, "could not delete expired refresh tokens");
    }
}

/// Ends every token of a family: a logout, or a login that can no longer continue.
pub(crate) async fn end_family(db: &DatabaseConnection, family: &str) -> Result<(), AdminError> {
    refresh_token::Entity::delete_many()
        .filter(refresh_token::Column::Family.eq(family))
        .exec(db)
        .await?;
    Ok(())
}

/// Ends the login this token belongs to, spent or not, and says whose it was. Unknown
/// tokens are ignored.
pub(crate) async fn end(db: &DatabaseConnection, token: &str) -> Result<Option<i32>, AdminError> {
    let Some(digest) = digest(token.trim()) else {
        return Ok(None);
    };
    let Some(found) = refresh_token::Entity::find()
        .filter(refresh_token::Column::Digest.eq(digest))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    end_family(db, &found.family).await?;
    Ok(Some(found.user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_never_outlives_its_login() {
        let started = chrono::Utc::now() - chrono::Duration::days(80);
        let now = chrono::Utc::now();
        let days = |n: u64| n * 24 * 3600;
        let unlimited = Lifetime {
            ttl_secs: days(30),
            max_secs: 0,
        };
        assert_eq!(
            expiry(unlimited, started, now),
            now + chrono::Duration::days(30)
        );
        let capped = Lifetime {
            ttl_secs: days(30),
            max_secs: days(90),
        };
        assert_eq!(
            expiry(capped, started, now),
            started + chrono::Duration::days(90)
        );
        let early = Lifetime {
            ttl_secs: days(30),
            max_secs: days(365),
        };
        assert_eq!(
            expiry(early, started, now),
            now + chrono::Duration::days(30)
        );
        let over = Lifetime {
            ttl_secs: days(30),
            max_secs: days(60),
        };
        assert!(expiry(over, started, now) < now);
    }

    #[test]
    fn only_well_formed_tokens_have_a_digest() {
        let token = new_token();
        assert!(token.starts_with(PREFIX));
        assert_eq!(digest(&token).unwrap().len(), 64);
        assert_ne!(digest(&token), digest(&new_token()));
        assert_eq!(digest("cadmus_rt_short"), None);
        assert_eq!(digest(&token.replacen(PREFIX, "other_", 1)), None);
        assert_eq!(digest(&format!("{PREFIX}{}", "z".repeat(64))), None);
    }
}
