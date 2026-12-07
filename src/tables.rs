//! Names of the built-in tables (`auth_user`, `storage_file`, ...), with an optional prefix
//! so that they do not collide with tables a database already has.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::error::AdminError;

static PREFIX: OnceLock<String> = OnceLock::new();

/// The built-in tables, without the prefix.
pub(crate) const BUILT_IN: [&str; 19] = [
    "auth_user",
    "auth_group",
    "auth_user_group",
    "auth_user_permission",
    "auth_group_permission",
    "auth_identity",
    "auth_recovery_code",
    "auth_api_key",
    "auth_refresh_token",
    "auth_signup_rule",
    "auth_login_attempt",
    "auth_impersonation",
    "storage_file",
    "storage_upload",
    "job_schedule",
    "job_run",
    "job_task",
    "job_task_key",
    "audit_entry",
];

/// Puts `prefix` in front of the names of Cadmus's built-in tables, for a database that
/// already has tables called `auth_user`, `auth_group` and so on: with `"cadmus_"` they are
/// `cadmus_auth_user`, `cadmus_auth_group`, ... It holds for the whole process and must be set
/// before the app touches the database, as [`crate::App::table_prefix`] does; a project
/// whose built-in tables already exist must keep the prefix they were made with.
///
/// # Errors
/// [`AdminError::Config`] if the prefix is not made of lowercase letters, digits and `_`, or
/// if the table names were already settled with another prefix.
pub fn set_table_prefix(prefix: &str) -> Result<(), AdminError> {
    if !prefix
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(AdminError::Config(format!(
            "table prefix `{prefix}`: use lowercase letters, digits and `_`"
        )));
    }
    let set = PREFIX.get_or_init(|| prefix.to_owned());
    if set != prefix {
        return Err(AdminError::Config(format!(
            "the built-in tables are already named with the prefix `{set}`; one process uses one \
             prefix"
        )));
    }
    Ok(())
}

/// The prefix in use; settling it to none if it was not set.
fn prefix() -> &'static str {
    PREFIX.get_or_init(String::new)
}

/// The name of built-in table `base`, such as `auth_user`.
pub(crate) fn name(base: &'static str) -> &'static str {
    let prefix = prefix();
    if prefix.is_empty() {
        return base;
    }
    static NAMES: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A handful of names, each made once for the life of the process.
    names
        .entry(base)
        .or_insert_with(|| Box::leak(format!("{prefix}{base}").into_boxed_str()))
}

/// The name the migrations give an index of built-in table `base`, as
/// `makemigrations` names indexes: `idx-<table>-<rest>`.
pub(crate) fn index(base: &'static str, rest: &str) -> String {
    format!("idx-{}-{rest}", name(base))
}
