//! Slows password guessing: a bounded number of login attempts per account and per client
//! address in a time window.
//!
//! The counters live in this process's memory unless a [`LoginAttemptStore`] is set
//! ([`crate::App::login_attempt_store`]): then every copy of the server counts together, and
//! this process's memory is used only while the store cannot be reached.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::login_store::LoginAttemptStore;

/// One address may try this many times as many logins as one account, so that people behind
/// a shared address are not locked out by each other's typos.
const ADDRESS_FACTOR: u32 = 4;

/// Beyond this many tracked keys, expired ones are dropped; if that is not enough, the oldest
/// keys that are not locked are dropped too. Locked keys are never dropped, so if they alone
/// fill the map, attempts that would add a key are refused until some lock runs out. It
/// bounds memory when someone sprays made-up usernames.
const MAX_TRACKED: usize = 100_000;

/// The address a client is counted under: an IPv4 address as it is, an IPv6 address by its
/// /64 network.
///
/// One home, phone or server is usually given a whole /64 network, from which it can take
/// as many addresses as it likes; counted one by one, each would come with a fresh allowance.
/// IPv4 addresses written in IPv6 form (`::ffff:192.0.2.1`) count as the IPv4 address.
pub(crate) fn counted_as(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from(
            u128::from(v6) & !u128::from(u64::MAX),
        )),
        v4 => v4,
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Account(String),
    Address(IpAddr),
}

struct Window {
    attempts: u32,
    started: Instant,
    /// Whether a refusal in this window was reported as the first.
    refused: bool,
}

/// An attempt refused for having used up the attempts of an account or an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused {
    /// Seconds to wait.
    pub(crate) retry_after: u64,
    /// The first refusal of the window, as far as this server can tell: the one to record.
    pub(crate) first: bool,
}

/// Counts login attempts; see the module documentation.
pub(crate) struct LoginLimiter {
    /// Attempts allowed per account in one window; `0` turns the limiter off.
    max_attempts: u32,
    window: Duration,
    windows: Mutex<HashMap<Key, Window>>,
    shared: Option<Arc<dyn LoginAttemptStore>>,
    store_down: crate::StoreDown,
}

impl LoginLimiter {
    pub(crate) fn new(max_attempts: u32, window_secs: u64) -> Self {
        Self {
            max_attempts,
            window: Duration::from_secs(window_secs),
            windows: Mutex::new(HashMap::new()),
            shared: None,
            store_down: crate::StoreDown::Memory,
        }
    }

    /// Counts in `store`, shared by every copy of the server; `store_down` says what to do
    /// while it fails.
    pub(crate) fn with_store(
        mut self,
        store: Option<Arc<dyn LoginAttemptStore>>,
        store_down: crate::StoreDown,
    ) -> Self {
        self.shared = store;
        self.store_down = store_down;
        self
    }

    /// Registers a login attempt.
    ///
    /// The attempt is counted here, before the password is checked, so that many requests
    /// sent at once cannot all slip under the limit.
    ///
    /// # Errors
    /// The number of seconds to wait, if the account or the address has used up its attempts.
    pub(crate) async fn attempt(&self, username: &str, address: Option<IpAddr>) -> Result<(), u64> {
        self.attempt_noting(username, address)
            .await
            .map_err(|refused| refused.retry_after)
    }

    /// [`LoginLimiter::attempt`], telling the first refusal of a window from the rest, so that
    /// a lock-out is recorded once rather than at every attempt made while it lasts.
    ///
    /// # Errors
    /// The refusal, if the account or the address has used up its attempts.
    pub(crate) async fn attempt_noting(
        &self,
        username: &str,
        address: Option<IpAddr>,
    ) -> Result<(), Refused> {
        if self.max_attempts == 0 {
            return Ok(());
        }
        if let Some(store) = &self.shared {
            match self.attempt_shared(store.as_ref(), username, address).await {
                Ok(decision) => return decision,
                Err(error) => match self.store_down {
                    crate::StoreDown::Memory => tracing::warn!(
                        %error,
                        "the login attempt store failed; counting in this process until it answers"
                    ),
                    crate::StoreDown::Refuse => {
                        tracing::warn!(%error, "the login attempt store failed; refusing logins");
                        return Err(Refused {
                            retry_after: 30,
                            first: false,
                        });
                    }
                    crate::StoreDown::Allow => {
                        tracing::warn!(%error, "the login attempt store failed; not counting");
                        return Ok(());
                    }
                },
            }
        }
        self.attempt_here(username, address, Instant::now())
    }

    /// The store's names for the account and the address, with their limits.
    fn shared_keys(&self, username: &str, address: Option<IpAddr>) -> Vec<(String, u32)> {
        let mut keys = vec![(format!("account:{username}"), self.max_attempts)];
        if let Some(address) = address {
            keys.push((
                format!("address:{}", counted_as(address)),
                self.max_attempts.saturating_mul(ADDRESS_FACTOR),
            ));
        }
        keys
    }

    async fn attempt_shared(
        &self,
        store: &dyn LoginAttemptStore,
        username: &str,
        address: Option<IpAddr>,
    ) -> Result<Result<(), Refused>, crate::error::AdminError> {
        let mut refused: Option<Refused> = None;
        for (key, limit) in self.shared_keys(username, address) {
            let (attempts, left) = store.add(&key, self.window).await?;
            if attempts > limit {
                let wait = refused.map_or(0, |r| r.retry_after).max(left.max(1));
                refused = Some(Refused {
                    retry_after: wait,
                    // Every attempt is counted, refused or not: the first over the limit.
                    first: refused.is_some_and(|r| r.first) || attempts == limit + 1,
                });
            }
        }
        Ok(refused.map_or(Ok(()), Err))
    }

    #[cfg(test)]
    fn attempt_at(&self, username: &str, address: Option<IpAddr>, now: Instant) -> Result<(), u64> {
        self.attempt_here(username, address, now)
            .map_err(|refused| refused.retry_after)
    }

    fn attempt_here(
        &self,
        username: &str,
        address: Option<IpAddr>,
        now: Instant,
    ) -> Result<(), Refused> {
        if self.max_attempts == 0 {
            return Ok(());
        }
        let mut windows = self.lock();
        if windows.len() >= MAX_TRACKED {
            windows.retain(|_, w| now.duration_since(w.started) < self.window);
            if windows.len() >= MAX_TRACKED {
                self.evict_unlocked(&mut windows);
            }
        }
        let keys = [
            Some(Key::Account(username.to_owned())),
            address.map(|a| Key::Address(counted_as(a))),
        ];
        // Refuse before counting, so that a locked-out caller does not extend the lock.
        for key in keys.iter().flatten() {
            let limit = self.limit(key);
            if let Some(window) = windows.get_mut(key) {
                let age = now.duration_since(window.started);
                if age < self.window && window.attempts >= limit {
                    let first = !window.refused;
                    window.refused = true;
                    return Err(Refused {
                        retry_after: (self.window - age).as_secs().max(1),
                        first,
                    });
                }
            }
        }
        // Locked keys are never evicted, so they could fill the map on their own. Rather than
        // grow past the cap or forget a lock, refuse until the soonest window ends.
        let new_keys = keys
            .iter()
            .flatten()
            .filter(|key| !windows.contains_key(key))
            .count();
        if windows.len() + new_keys > MAX_TRACKED {
            let wait = windows
                .values()
                .map(|w| self.window.saturating_sub(now.duration_since(w.started)))
                .min()
                .unwrap_or_default();
            return Err(Refused {
                retry_after: wait.as_secs().max(1),
                first: false,
            });
        }
        for key in keys.into_iter().flatten() {
            let window = windows.entry(key).or_insert(Window {
                attempts: 0,
                started: now,
                refused: false,
            });
            if now.duration_since(window.started) >= self.window {
                *window = Window {
                    attempts: 0,
                    started: now,
                    refused: false,
                };
            }
            window.attempts += 1;
        }
        Ok(())
    }

    /// Forgets the attempts of an account that has just logged in, and takes this attempt off
    /// its address's count.
    pub(crate) async fn succeeded(&self, username: &str, address: Option<IpAddr>) {
        if let Some(store) = &self.shared {
            for (n, (key, _)) in self.shared_keys(username, address).into_iter().enumerate() {
                let done = if n == 0 {
                    store.forget(&key).await
                } else {
                    store.take_back(&key).await
                };
                if let Err(error) = done {
                    tracing::warn!(%error, "the login attempt store failed");
                }
            }
        }
        self.succeeded_here(username, address);
    }

    fn succeeded_here(&self, username: &str, address: Option<IpAddr>) {
        let mut windows = self.lock();
        windows.remove(&Key::Account(username.to_owned()));
        if let Some(window) = address.and_then(|a| windows.get_mut(&Key::Address(counted_as(a)))) {
            window.attempts = window.attempts.saturating_sub(1);
        }
    }

    /// Attempts allowed for a key in one window.
    fn limit(&self, key: &Key) -> u32 {
        match key {
            Key::Account(_) => self.max_attempts,
            Key::Address(_) => self.max_attempts.saturating_mul(ADDRESS_FACTOR),
        }
    }

    /// Drops up to half of [`MAX_TRACKED`] keys, oldest first, keeping every locked one.
    fn evict_unlocked(&self, windows: &mut HashMap<Key, Window>) {
        let mut unlocked: Vec<(&Key, Instant)> = windows
            .iter()
            .filter(|(key, window)| window.attempts < self.limit(key))
            .map(|(key, window)| (key, window.started))
            .collect();
        let target = MAX_TRACKED / 2;
        if unlocked.len() > target {
            // Only which keys are oldest matters, not their order: O(n) rather than a sort.
            unlocked.select_nth_unstable_by_key(target, |&(_, started)| started);
            unlocked.truncate(target);
        }
        let evict: Vec<Key> = unlocked.into_iter().map(|(key, _)| key.clone()).collect();
        for key in evict {
            windows.remove(&key);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Window>> {
        // The map is always left consistent, so a panic elsewhere while it was held is no
        // reason to stop limiting.
        self.windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_refusal_of_a_window_is_the_first() {
        let limiter = LoginLimiter::new(2, 60);
        let start = Instant::now();
        for _ in 0..2 {
            limiter.attempt_here("ann", None, start).unwrap();
        }
        let refusals: Vec<bool> = (0..3)
            .map(|_| limiter.attempt_here("ann", None, start).unwrap_err().first)
            .collect();
        assert_eq!(refusals, [true, false, false]);
        // A new window: its first refusal is reported again.
        let later = start + Duration::from_secs(61);
        for _ in 0..2 {
            limiter.attempt_here("ann", None, later).unwrap();
        }
        assert!(limiter.attempt_here("ann", None, later).unwrap_err().first);
    }

    fn address(last: u8) -> Option<IpAddr> {
        Some(IpAddr::from([10, 0, 0, last]))
    }

    #[test]
    fn an_account_is_locked_after_too_many_attempts_and_released_when_the_window_ends() {
        let limiter = LoginLimiter::new(3, 60);
        let start = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.attempt_at("ann", None, start), Ok(()));
        }
        assert_eq!(limiter.attempt_at("ann", None, start), Err(60));
        // Trying while locked does not push the release further away.
        let later = start + Duration::from_secs(45);
        assert_eq!(limiter.attempt_at("ann", None, later), Err(15));
        // Other accounts are unaffected.
        assert_eq!(limiter.attempt_at("bob", None, later), Ok(()));
        let after = start + Duration::from_secs(60);
        assert_eq!(limiter.attempt_at("ann", None, after), Ok(()));
    }

    #[test]
    fn logging_in_clears_the_count() {
        let limiter = LoginLimiter::new(3, 60);
        let now = Instant::now();
        for _ in 0..2 {
            limiter.attempt_at("ann", address(1), now).unwrap();
        }
        limiter.attempt_at("ann", address(1), now).unwrap();
        limiter.succeeded_here("ann", address(1));
        for _ in 0..3 {
            assert_eq!(limiter.attempt_at("ann", address(1), now), Ok(()));
        }
        assert!(limiter.attempt_at("ann", address(1), now).is_err());
    }

    #[test]
    fn an_address_is_limited_across_accounts() {
        let limiter = LoginLimiter::new(2, 60);
        let now = Instant::now();
        // Eight attempts (2 x 4) on eight different names from one address.
        for i in 0..8 {
            assert_eq!(
                limiter.attempt_at(&format!("user{i}"), address(1), now),
                Ok(())
            );
        }
        assert!(limiter.attempt_at("fresh", address(1), now).is_err());
        // The refused attempt did not count against the name, and other addresses are fine.
        assert_eq!(limiter.attempt_at("fresh", address(2), now), Ok(()));
    }

    #[test]
    fn a_full_map_drops_unlocked_keys_but_keeps_locks() {
        let limiter = LoginLimiter::new(2, 60);
        let start = Instant::now();
        for _ in 0..2 {
            limiter.attempt_at("ann", None, start).unwrap();
        }
        let later = start + Duration::from_secs(1);
        for i in 1..MAX_TRACKED {
            limiter
                .attempt_at(&format!("user{i}"), None, later)
                .unwrap();
        }
        // Ann is the oldest key, but locked, so the eviction this triggers spares her.
        assert_eq!(limiter.attempt_at("fresh", None, later), Ok(()));
        assert!(limiter.lock().len() <= MAX_TRACKED / 2 + 1);
        assert_eq!(limiter.attempt_at("ann", None, later), Err(59));
    }

    #[test]
    fn a_map_full_of_locks_refuses_new_keys() {
        let limiter = LoginLimiter::new(1, 60);
        let start = Instant::now();
        for i in 0..MAX_TRACKED {
            limiter
                .attempt_at(&format!("user{i}"), None, start)
                .unwrap();
        }
        let later = start + Duration::from_secs(10);
        assert_eq!(limiter.attempt_at("fresh", None, later), Err(50));
        assert_eq!(limiter.lock().len(), MAX_TRACKED);
        // Once the locks run out, they are dropped and new keys are welcome again.
        let after = start + Duration::from_secs(60);
        assert_eq!(limiter.attempt_at("fresh", None, after), Ok(()));
    }

    #[test]
    fn ipv6_addresses_count_by_their_64_network() {
        let limiter = LoginLimiter::new(1, 60);
        let now = Instant::now();
        let v6 = |text: &str| Some(text.parse::<IpAddr>().unwrap());
        // Four attempts (1 x 4) from four addresses of one network use up its allowance.
        for i in 1..=4 {
            let from = v6(&format!("2001:db8:1:2::{i}"));
            assert_eq!(limiter.attempt_at(&format!("user{i}"), from, now), Ok(()));
        }
        assert!(
            limiter
                .attempt_at("fresh", v6("2001:db8:1:2:ffff::9"), now)
                .is_err()
        );
        // The next network along is another client.
        assert_eq!(
            limiter.attempt_at("fresh", v6("2001:db8:1:3::1"), now),
            Ok(())
        );

        // An IPv4 address in IPv6 form is the IPv4 address.
        let limiter = LoginLimiter::new(1, 60);
        for i in 0..4 {
            limiter
                .attempt_at(&format!("user{i}"), address(7), now)
                .unwrap();
        }
        assert!(
            limiter
                .attempt_at("fresh", v6("::ffff:10.0.0.7"), now)
                .is_err()
        );
        assert_eq!(limiter.attempt_at("fresh", address(8), now), Ok(()));
    }

    #[tokio::test]
    async fn zero_attempts_turns_it_off() {
        let limiter = LoginLimiter::new(0, 60);
        for _ in 0..1000 {
            assert_eq!(limiter.attempt("ann", address(1)).await, Ok(()));
        }
    }
}
