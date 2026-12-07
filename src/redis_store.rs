//! Counters in Redis (or Valkey), shared by every copy of the server: request rate limits
//! ([`RedisRateLimitStore`]) and login attempts ([`RedisLoginStore`]). Each count is one
//! Lua script, so copies counting at the same moment never step on each other, and time is
//! the Redis server's own, so copies whose clocks differ still agree.

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use fred::clients::Client;
use fred::interfaces::LuaInterface;
use fred::types::FromValue;

use crate::cache::{redis_client, redis_error};
use crate::error::AdminError;
use crate::rate_limit::{Decision, Rate, RateLimitStore};

/// A Lua script, run by its digest once Redis knows it, and sent again when Redis has
/// forgotten it (after a restart or `SCRIPT FLUSH`).
struct Script {
    source: &'static str,
    sha: Mutex<Option<String>>,
}

impl Script {
    const fn new(source: &'static str) -> Self {
        Self {
            source,
            sha: Mutex::new(None),
        }
    }

    fn known(&self) -> Option<String> {
        self.sha
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn run<R: FromValue>(
        &self,
        client: &Client,
        keys: Vec<String>,
        args: Vec<String>,
    ) -> Result<R, AdminError> {
        crate::client_spans::redis("EVALSHA", self.run_once(client, keys, args)).await
    }

    async fn run_once<R: FromValue>(
        &self,
        client: &Client,
        keys: Vec<String>,
        args: Vec<String>,
    ) -> Result<R, AdminError> {
        for _ in 0..2 {
            let sha = match self.known() {
                Some(sha) => sha,
                None => {
                    let sha: String = client.script_load(self.source).await.map_err(redis_error)?;
                    *self
                        .sha
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sha.clone());
                    sha
                }
            };
            match client
                .evalsha::<R, _, _, _>(sha, keys.clone(), args.clone())
                .await
            {
                Ok(value) => return Ok(value),
                Err(error) if error.details().contains("NOSCRIPT") => {
                    *self
                        .sha
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                }
                Err(error) => return Err(redis_error(error)),
            }
        }
        Err(AdminError::custom(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "redis: the script could not be loaded",
        ))
    }
}

/// One request against a rate, with the cell rate algorithm of [`crate::MemoryStore`]:
/// the key holds when the caller's allowance will be full again, in microseconds of the
/// server's clock. Answers `{allowed, a, b}`: for an allowed request, `a` is the time now
/// used up; for a refused one, `a` is the time until the allowance is full and `b` the wait
/// until one more request.
const HIT: &str = r"
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000000 + tonumber(t[2])
local interval = tonumber(ARGV[1])
local period = tonumber(ARGV[2])
local full_at = tonumber(redis.call('GET', KEYS[1]))
if full_at == nil or full_at < now then full_at = now end
local used = full_at + interval - now
if used > period then
  return {0, full_at - now, used - period}
end
redis.call('SET', KEYS[1], string.format('%d', full_at + interval), 'PX', math.ceil(used / 1000))
return {1, used, 0}
";

/// Takes a place among `ARGV[1]` for requests in flight: the key is a sorted set of the
/// places taken, each scored with when its lease ends, so places of a server that stopped
/// come free by themselves.
const ENTER: &str = r"
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local limit = tonumber(ARGV[1])
local lease = tonumber(ARGV[2])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
if redis.call('ZCARD', KEYS[1]) >= limit then
  return 0
end
redis.call('ZADD', KEYS[1], now + lease, ARGV[3])
redis.call('PEXPIRE', KEYS[1], lease)
return 1
";

/// Moves a place's lease on, if it is still held.
const RENEW: &str = r"
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local lease = tonumber(ARGV[1])
if redis.call('ZSCORE', KEYS[1], ARGV[2]) then
  redis.call('ZADD', KEYS[1], now + lease, ARGV[2])
  if redis.call('PTTL', KEYS[1]) < lease then
    redis.call('PEXPIRE', KEYS[1], lease)
  end
end
return 0
";

/// One more login attempt: the window starts with the first and lasts `ARGV[1]`
/// milliseconds. Answers `{attempts, milliseconds left}`.
const ADD: &str = r"
local n = redis.call('INCR', KEYS[1])
local left = redis.call('PTTL', KEYS[1])
if n == 1 or left < 0 then
  redis.call('PEXPIRE', KEYS[1], ARGV[1])
  left = tonumber(ARGV[1])
end
return {n, left}
";

/// One attempt fewer, never below none, keeping the window's end.
const TAKE_BACK: &str = r"
local n = tonumber(redis.call('GET', KEYS[1]))
if n ~= nil and n > 0 then
  redis.call('DECR', KEYS[1])
end
return 0
";

static HIT_SCRIPT: Script = Script::new(HIT);
static ENTER_SCRIPT: Script = Script::new(ENTER);
static RENEW_SCRIPT: Script = Script::new(RENEW);
static ADD_SCRIPT: Script = Script::new(ADD);
static TAKE_BACK_SCRIPT: Script = Script::new(TAKE_BACK);

fn micros(duration: Duration) -> i64 {
    i64::try_from(duration.as_micros()).unwrap_or(i64::MAX)
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis())
        .unwrap_or(i64::MAX)
        .max(1)
}

/// Whole seconds in `micros`, rounded up.
fn ceil_secs(micros: i64) -> u64 {
    u64::try_from(micros.max(0))
        .unwrap_or(0)
        .div_ceil(1_000_000)
}

/// Request counters in Redis, shared by every copy of the server: pass one to
/// [`crate::App::rate_limit_store`]. Allowances behave exactly as with the default
/// [`crate::MemoryStore`], and requests in flight ([`crate::RateKey::concurrent`]) are
/// counted here too.
///
/// It connects in the background and reconnects by itself; while Redis cannot be reached,
/// each count gives up after `timeout` and [`crate::App::rate_limit_store_down`] decides
/// what happens to the request.
pub struct RedisRateLimitStore {
    client: Client,
    prefix: String,
}

impl std::fmt::Debug for RedisRateLimitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisRateLimitStore")
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl RedisRateLimitStore {
    /// Connects to the server at `url` (`redis://[user:password@]host[:port][/db]`, or
    /// `rediss://` for TLS), giving up on each count after `timeout`. Keys start with
    /// `cadmus:rate:`.
    ///
    /// Must be called within a Tokio runtime.
    ///
    /// # Errors
    /// [`AdminError::Config`] if the address does not read.
    pub fn new(url: &str, timeout: Duration) -> Result<Self, AdminError> {
        Ok(Self {
            client: redis_client(url, timeout, "the rate limit store's address")?,
            prefix: "cadmus:rate:".to_owned(),
        })
    }

    /// Keys start with `prefix` instead of `cadmus:rate:`, so several apps can share one
    /// Redis.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
}

#[async_trait]
impl RateLimitStore for RedisRateLimitStore {
    async fn hit(&self, key: &str, rate: Rate) -> Result<Decision, AdminError> {
        if rate.count() == 0 || rate.period().is_zero() {
            return Ok(Decision {
                allowed: false,
                limit: 0,
                remaining: 0,
                reset_secs: 0,
                retry_after_secs: rate.period().as_secs().max(1),
            });
        }
        let interval = micros(rate.period() / rate.count()).max(1);
        let period = micros(rate.period());
        let (allowed, a, b): (i64, i64, i64) = HIT_SCRIPT
            .run(
                &self.client,
                vec![self.key(key)],
                vec![interval.to_string(), period.to_string()],
            )
            .await?;
        Ok(if allowed == 1 {
            Decision {
                allowed: true,
                limit: rate.count(),
                remaining: u32::try_from((period - a).max(0) / interval).unwrap_or(u32::MAX),
                reset_secs: ceil_secs(a),
                retry_after_secs: 0,
            }
        } else {
            Decision {
                allowed: false,
                limit: rate.count(),
                remaining: 0,
                reset_secs: ceil_secs(a),
                retry_after_secs: ceil_secs(b).max(1),
            }
        })
    }

    async fn enter(
        &self,
        key: &str,
        id: &str,
        limit: u32,
        lease: Duration,
    ) -> Result<bool, AdminError> {
        let entered: i64 = ENTER_SCRIPT
            .run(
                &self.client,
                vec![self.key(key)],
                vec![
                    i64::from(limit).to_string(),
                    millis(lease).to_string(),
                    id.to_owned(),
                ],
            )
            .await?;
        Ok(entered == 1)
    }

    async fn renew(&self, key: &str, id: &str, lease: Duration) -> Result<(), AdminError> {
        let _: i64 = RENEW_SCRIPT
            .run(
                &self.client,
                vec![self.key(key)],
                vec![millis(lease).to_string(), id.to_owned()],
            )
            .await?;
        Ok(())
    }

    async fn leave(&self, key: &str, id: &str) -> Result<(), AdminError> {
        use fred::interfaces::SortedSetsInterface;
        crate::client_spans::redis("ZREM", self.client.zrem::<i64, _, _>(self.key(key), id))
            .await
            .map(|_| ())
            .map_err(redis_error)
    }
}

/// Login attempts counted in Redis, shared by every copy of the server: pass one to
/// [`crate::App::login_attempt_store`]. Like [`crate::DatabaseLoginStore`], without a
/// write to the database for each attempt.
///
/// While Redis cannot be reached, each count gives up after `timeout` and
/// [`crate::App::login_attempt_store_down`] decides (by default, counting in memory).
pub struct RedisLoginStore {
    client: Client,
    prefix: String,
}

impl std::fmt::Debug for RedisLoginStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisLoginStore")
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl RedisLoginStore {
    /// Connects to the server at `url` (`redis://...`, or `rediss://` for TLS), giving up on
    /// each count after `timeout`. Keys start with `cadmus:login:`.
    ///
    /// Must be called within a Tokio runtime.
    ///
    /// # Errors
    /// [`AdminError::Config`] if the address does not read.
    pub fn new(url: &str, timeout: Duration) -> Result<Self, AdminError> {
        Ok(Self {
            client: redis_client(url, timeout, "the login attempt store's address")?,
            prefix: "cadmus:login:".to_owned(),
        })
    }

    /// Keys start with `prefix` instead of `cadmus:login:`.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
}

#[async_trait]
impl crate::LoginAttemptStore for RedisLoginStore {
    async fn add(&self, key: &str, window: Duration) -> Result<(u32, u64), AdminError> {
        let window = millis(window.max(Duration::from_secs(1)));
        let (attempts, left): (i64, i64) = ADD_SCRIPT
            .run(&self.client, vec![self.key(key)], vec![window.to_string()])
            .await?;
        let left = u64::try_from(left.max(1)).unwrap_or(1);
        Ok((
            u32::try_from(attempts).unwrap_or(u32::MAX),
            left.div_ceil(1000),
        ))
    }

    async fn forget(&self, key: &str) -> Result<(), AdminError> {
        use fred::interfaces::KeysInterface;
        crate::client_spans::redis("DEL", self.client.del::<i64, _>(self.key(key)))
            .await
            .map(|_| ())
            .map_err(redis_error)
    }

    async fn take_back(&self, key: &str) -> Result<(), AdminError> {
        let _: i64 = TAKE_BACK_SCRIPT
            .run(&self.client, vec![self.key(key)], Vec::new())
            .await?;
        Ok(())
    }
}
