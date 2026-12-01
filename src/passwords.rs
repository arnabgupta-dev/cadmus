//! Checking stored password hashes: Cadmus's own Argon2 PHC strings, and the common
//! `algorithm$...` formats of imported accounts, so that they keep their passwords. A password
//! that matches a hash in another format is hashed again with Argon2 at login.

use argon2::Argon2;
use argon2::password_hash::PasswordVerifier;
use argon2::password_hash::phc::PasswordHash;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::sync::Semaphore;

use crate::auth::constant_time_eq;
use crate::error::AdminError;

/// How long hashing or checking a password may wait for its turn before the request is
/// refused with `503`.
const TURN_WAIT: Duration = Duration::from_secs(10);

/// Runs `work`, hashing or checking a password, on the blocking thread pool, at most as many
/// at once as the machine has processors.
///
/// An Argon2 hash takes about 19 MiB of memory while it runs, and the blocking pool has up to
/// 512 threads, so a flood of logins from many addresses (which the per-address login limit
/// does not stop) could otherwise take gigabytes. Waiting costs next to nothing; a password
/// that has waited `TURN_WAIT` without a turn is refused with `503`.
///
/// # Errors
/// [`AdminError::Custom`] `503` (`busy`) when no turn came in time; [`AdminError::Config`] if
/// the work panicked.
pub(crate) async fn in_turn<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AdminError> {
    static TURNS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let turns = TURNS.get_or_init(|| {
        let processors = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
        Arc::new(Semaphore::new(processors))
    });
    in_turn_of(turns, TURN_WAIT, work).await
}

async fn in_turn_of<T: Send + 'static>(
    turns: &Arc<Semaphore>,
    wait: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AdminError> {
    let Ok(Ok(turn)) = tokio::time::timeout(wait, Arc::clone(turns).acquire_owned()).await else {
        tracing::warn!("too many passwords being checked at once: request refused");
        return Err(AdminError::custom(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "too many logins at once; try again in a moment",
        ));
    };
    // The turn goes with the work, not with this future: if the request is abandoned (its
    // time limit, or the client leaving), the work still runs to the end, and still counts.
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        work()
    })
    .await
    .map_err(|e| AdminError::Config(format!("password task failed: {e}")))
}

/// Whether a password matches a stored hash.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Verdict {
    /// It does not match, or the hash is in a format Cadmus does not know.
    No,
    /// It matches an Argon2 hash in Cadmus's format.
    Yes,
    /// It matches a hash in another format, which should be replaced by an Argon2 one.
    Outdated,
}

impl Verdict {
    pub(crate) fn matches(self) -> bool {
        self != Self::No
    }
}

/// No real hash uses more rounds than this; a larger number would only slow logins down.
const MAX_ROUNDS: u32 = 100_000_000;

/// Checks `password` against `stored`: an Argon2 PHC string (`$argon2id$...`) or an imported
/// hash (`pbkdf2_sha256$...`, `pbkdf2_sha1$...`, `argon2$argon2id$...`).
pub(crate) fn verify(password: &str, stored: &str) -> Verdict {
    if stored.starts_with('$') {
        return if argon2_matches(password, stored) {
            Verdict::Yes
        } else {
            Verdict::No
        };
    }
    let Some((algorithm, rest)) = stored.split_once('$') else {
        return Verdict::No;
    };
    let matches = match algorithm {
        // A PHC string behind an `argon2` prefix.
        "argon2" => argon2_matches(password, &format!("${rest}")),
        "pbkdf2_sha256" => pbkdf2_matches::<sha2::Sha256>(password, rest),
        "pbkdf2_sha1" => pbkdf2_matches::<sha1::Sha1>(password, rest),
        _ => false,
    };
    if matches {
        Verdict::Outdated
    } else {
        Verdict::No
    }
}

/// Whether `stored` is in a format [`verify`] knows, so that an account with it can log in.
pub(crate) fn is_known(stored: &str) -> bool {
    if stored.starts_with('$') {
        return PasswordHash::new(stored).is_ok();
    }
    matches!(
        stored.split_once('$'),
        Some(("argon2" | "pbkdf2_sha256" | "pbkdf2_sha1", _))
    )
}

fn argon2_matches(password: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}

/// `<rounds>$<salt>$<base64 of the derived key>`.
fn pbkdf2_matches<D: pbkdf2::hmac::EagerHash>(password: &str, rest: &str) -> bool {
    let mut parts = rest.splitn(3, '$');
    let (Some(rounds), Some(salt), Some(expected)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some(rounds) = rounds
        .parse::<u32>()
        .ok()
        .filter(|r| (1..=MAX_ROUNDS).contains(r))
    else {
        return false;
    };
    let Ok(expected) = STANDARD.decode(expected) else {
        return false;
    };
    if expected.is_empty() || expected.len() > 64 {
        return false;
    }
    let mut derived = vec![0_u8; expected.len()];
    pbkdf2::pbkdf2_hmac::<D>(password.as_bytes(), salt.as_bytes(), rounds, &mut derived);
    constant_time_eq(&derived, &expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn no_more_passwords_are_checked_at_once_than_there_are_turns() {
        let turns = Arc::new(Semaphore::new(2));
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let checks: Vec<_> = (0..8)
            .map(|_| {
                let (turns, running, most) = (turns.clone(), running.clone(), most.clone());
                tokio::spawn(async move {
                    in_turn_of(&turns, Duration::from_secs(10), move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(30));
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                })
            })
            .collect();
        for check in checks {
            check.await.unwrap().unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_password_that_waits_too_long_is_refused_as_busy() {
        let turns = Arc::new(Semaphore::new(1));
        let busy = tokio::spawn({
            let turns = turns.clone();
            async move {
                in_turn_of(&turns, Duration::from_secs(10), || {
                    std::thread::sleep(Duration::from_millis(500));
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let refused = in_turn_of(&turns, Duration::from_millis(50), || ())
            .await
            .unwrap_err();
        assert!(matches!(
            refused,
            AdminError::Custom { status: StatusCode::SERVICE_UNAVAILABLE, ref code, .. } if code == "busy"
        ));
        busy.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_abandoned_request_keeps_its_turn_until_the_work_is_done() {
        let turns = Arc::new(Semaphore::new(1));
        let abandoned = tokio::spawn({
            let turns = turns.clone();
            async move {
                in_turn_of(&turns, Duration::from_secs(10), || {
                    std::thread::sleep(Duration::from_millis(300));
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        abandoned.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The work is still running, so the turn is still taken.
        assert_eq!(turns.available_permits(), 0);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(turns.available_permits(), 1);
    }

    // Computed independently with Python's `hashlib.pbkdf2_hmac`, in the
    // `algorithm$rounds$salt$base64` layout.
    const PBKDF2_SHA256: &str =
        "pbkdf2_sha256$1000$saltsaltsalt$F7o7+5VTVzFAO998X6s3AHrDsJVdMiIlgndIMe19NvY=";
    const PBKDF2_SHA1: &str = "pbkdf2_sha1$500$pepper$OPX2bFmlbPQQmfSMbQHnVdlghnM=";

    #[test]
    fn pbkdf2_hashes_match_and_are_outdated() {
        assert_eq!(verify("correct horse", PBKDF2_SHA256), Verdict::Outdated);
        assert_eq!(verify("wrong horse", PBKDF2_SHA256), Verdict::No);
        assert_eq!(verify("hunter2", PBKDF2_SHA1), Verdict::Outdated);
        assert_eq!(verify("hunter3", PBKDF2_SHA1), Verdict::No);
    }

    #[test]
    fn argon2_hashes_match_in_either_format() {
        let phc = crate::auth::hash_password("correct horse").unwrap();
        assert_eq!(verify("correct horse", &phc), Verdict::Yes);
        assert_eq!(verify("wrong", &phc), Verdict::No);
        let prefixed = format!("argon2{phc}");
        assert_eq!(verify("correct horse", &prefixed), Verdict::Outdated);
        assert!(is_known(&phc) && is_known(&prefixed) && is_known(PBKDF2_SHA256));
    }

    #[test]
    fn malformed_and_unknown_hashes_never_match() {
        for stored in [
            "",
            "!unusable",
            "md5$salt$abc",
            "pbkdf2_sha256$x$salt$abc",
            "pbkdf2_sha256$0$salt$abc",
            "pbkdf2_sha256$1000$salt$not base64!",
            "pbkdf2_sha256$1000$salt$",
            "pbkdf2_sha256$1000",
        ] {
            assert_eq!(verify("", stored), Verdict::No, "{stored}");
            assert_eq!(verify("x", stored), Verdict::No, "{stored}");
        }
        assert!(!is_known("md5$salt$abc") && !is_known("!unusable"));
    }
}
