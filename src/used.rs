//! What this process remembers having used up: authenticator codes and logins that were
//! logged out.
//!
//! Both are kept whatever the [`crate::UserStore`], so a store of the app's own is covered
//! without writing anything. They live in memory, so they hold for one process, until it
//! restarts: several processes behind one address need the store to make codes single-use
//! too ([`crate::UserStore::accept_totp_step`]).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many entries are kept before the stale ones are swept out.
const SWEEP_AT: usize = 1024;

/// The time step of the last authenticator code accepted for each account and key.
#[derive(Default)]
pub(crate) struct UsedSteps(Mutex<HashMap<String, u64>>);

impl UsedSteps {
    /// Records that `username` logged in with the code of time step `step` from the key
    /// `secret`, and says whether that is allowed: `false` if this step or a later one was
    /// used before. A new key starts afresh, as it does in the built-in accounts.
    pub(crate) fn accept(&self, username: &str, secret: &str, step: u64) -> bool {
        // The fingerprint has a fixed length, so no two pairs make the same name.
        let key = format!("{}{username}", crate::auth::fingerprint(secret));
        let mut last = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.len() >= SWEEP_AT {
            // A code is accepted one step either side of now, so a step this far behind can
            // no longer turn anything away.
            last.retain(|_, used| used.saturating_add(3) > step);
        }
        match last.get_mut(&key) {
            Some(used) if *used >= step => false,
            Some(used) => {
                *used = step;
                true
            }
            None => {
                last.insert(key, step);
                true
            }
        }
    }
}

/// Logins that were logged out, by the id of their token, with when the token expires.
#[derive(Default)]
pub(crate) struct EndedLogins(Mutex<HashMap<String, u64>>);

impl EndedLogins {
    /// Ends the login whose token has id `id` and expires at `expires` (seconds since 1970).
    pub(crate) fn end(&self, id: &str, expires: u64) {
        let mut ended = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ended.len() >= SWEEP_AT {
            // An expired token is refused anyway.
            let now = unix_now();
            ended.retain(|_, until| *until > now);
        }
        ended.insert(id.to_owned(), expires);
    }

    /// Whether the login whose token has id `id` was logged out.
    pub(crate) fn is_ended(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id)
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_accepted_once_and_never_after_a_later_one() {
        let used = UsedSteps::default();
        assert!(used.accept("root", "KEY", 10));
        assert!(!used.accept("root", "KEY", 10));
        assert!(!used.accept("root", "KEY", 9));
        assert!(used.accept("other", "KEY", 10));
        assert!(used.accept("root", "KEY", 11));
        // Two-factor set up again, with a new key.
        assert!(used.accept("root", "NEW", 11));
    }

    #[test]
    fn stale_steps_are_swept_and_current_ones_kept() {
        let used = UsedSteps::default();
        for n in 0..SWEEP_AT {
            assert!(used.accept(&format!("old{n}"), "KEY", 10));
        }
        assert!(used.accept("recent", "KEY", 99));
        assert!(used.accept("new", "KEY", 100));
        let map = used.0.lock().unwrap();
        assert_eq!(
            map.len(),
            2,
            "only the steps that can still turn a code away"
        );
    }

    #[test]
    fn ended_logins_are_remembered_until_they_expire() {
        let ended = EndedLogins::default();
        ended.end("a", unix_now() + 60);
        assert!(ended.is_ended("a"));
        assert!(!ended.is_ended("b"));
        for n in 0..SWEEP_AT {
            ended.end(&format!("gone{n}"), 1);
        }
        ended.end("c", unix_now() + 60);
        assert!(ended.is_ended("a") && ended.is_ended("c"));
        assert!(!ended.is_ended("gone0"));
    }
}
