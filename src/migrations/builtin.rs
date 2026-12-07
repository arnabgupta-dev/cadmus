//! Migrations for the built-in tables: accounts (`auth`) and uploads (`uploads`).
//!
//! These are frozen: when a built-in model changes, add a migration here rather than editing
//! one, because databases record the ones they have had. A test checks that each list builds
//! exactly the tables the models describe.

use super::*;

/// The account tables.
pub(crate) fn auth() -> Vec<Migration> {
    vec![
        Migration::new("0001_initial")
            .create_table(
                Table::new(crate::tables::name("auth_group"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("name", Type::String(None)).unique()),
            )
            .create_table(
                Table::new(crate::tables::name("auth_group_permission"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("group_id", Type::Integer))
                    .column(Column::new("model", Type::String(None)))
                    .column(Column::new("action", Type::String(None)))
                    .index(Index::new(
                        crate::tables::index("auth_group_permission", "group_id"),
                        ["group_id"],
                    )),
            )
            .create_table(
                Table::new(crate::tables::name("auth_identity"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("user_id", Type::Integer))
                    .column(Column::new("provider", Type::String(None)))
                    .column(Column::new("subject", Type::String(None)))
                    .column(Column::new("email", Type::String(None)).null())
                    .column(Column::new("date_linked", Type::TimestampTz))
                    .column(Column::new("last_used", Type::TimestampTz).null())
                    .index(Index::new(
                        crate::tables::index("auth_identity", "user_id"),
                        ["user_id"],
                    ))
                    .index(
                        Index::new(
                            crate::tables::index("auth_identity", "auth_identity_provider_subject"),
                            ["provider", "subject"],
                        )
                        .unique(),
                    ),
            )
            .create_table(
                Table::new(crate::tables::name("auth_recovery_code"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("user_id", Type::Integer))
                    .column(Column::new("digest", Type::String(None)))
                    .index(Index::new(
                        crate::tables::index("auth_recovery_code", "user_id"),
                        ["user_id"],
                    )),
            )
            .create_table(
                Table::new(crate::tables::name("auth_user"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("username", Type::String(None)).unique())
                    .column(Column::new("password_hash", Type::String(None)))
                    .column(Column::new("totp_secret", Type::String(None)).null())
                    .column(Column::new("is_active", Type::Boolean))
                    .column(Column::new("is_staff", Type::Boolean))
                    .column(Column::new("is_superuser", Type::Boolean).default(false))
                    .column(Column::new("totp_last_step", Type::BigInteger).null())
                    .column(Column::new("email", Type::String(None)).null())
                    .column(Column::new("first_name", Type::String(None)).null())
                    .column(Column::new("last_name", Type::String(None)).null())
                    .column(Column::new("phone", Type::String(None)).null())
                    .column(Column::new("last_login", Type::TimestampTz).null())
                    .column(Column::new("date_joined", Type::TimestampTz).null())
                    .index(
                        Index::new(
                            crate::tables::index("auth_user", "auth_user_email"),
                            ["email"],
                        )
                        .unique(),
                    ),
            )
            .create_table(
                Table::new(crate::tables::name("auth_user_group"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("user_id", Type::Integer))
                    .column(Column::new("group_id", Type::Integer))
                    .index(Index::new(
                        crate::tables::index("auth_user_group", "user_id"),
                        ["user_id"],
                    ))
                    .index(Index::new(
                        crate::tables::index("auth_user_group", "group_id"),
                        ["group_id"],
                    )),
            )
            .create_table(
                Table::new(crate::tables::name("auth_user_permission"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("user_id", Type::Integer))
                    .column(Column::new("model", Type::String(None)))
                    .column(Column::new("action", Type::String(None)))
                    .index(Index::new(
                        crate::tables::index("auth_user_permission", "user_id"),
                        ["user_id"],
                    )),
            ),
        // Added in 0.1: API keys.
        Migration::new("0002_api_keys").create_table(
            Table::new(crate::tables::name("auth_api_key"))
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("user_id", Type::Integer))
                .column(Column::new("name", Type::String(None)))
                .column(Column::new("prefix", Type::String(None)))
                .column(Column::new("digest", Type::String(None)).unique())
                .column(Column::new("read_only", Type::Boolean))
                .column(Column::new("created", Type::TimestampTz))
                .column(Column::new("last_used", Type::TimestampTz).null())
                .column(Column::new("expires", Type::TimestampTz).null())
                .index(Index::new(
                    crate::tables::index("auth_api_key", "user_id"),
                    ["user_id"],
                )),
        ),
        // Added in 0.2: refresh tokens, so apps stay logged in.
        Migration::new("0003_refresh_tokens").create_table(
            Table::new(crate::tables::name("auth_refresh_token"))
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("user_id", Type::Integer))
                .column(Column::new("family", Type::String(None)))
                .column(Column::new("digest", Type::String(None)).unique())
                .column(Column::new("password_print", Type::String(None)))
                .column(Column::new("created", Type::TimestampTz))
                .column(Column::new("expires", Type::TimestampTz))
                .column(Column::new("used", Type::TimestampTz).null())
                .index(Index::new(
                    crate::tables::index("auth_refresh_token", "user_id"),
                    ["user_id"],
                ))
                .index(Index::new(
                    crate::tables::index("auth_refresh_token", "family"),
                    ["family"],
                )),
        ),
        // Added in 0.5: when a login began, for `auth.login_max_lifetime`.
        Migration::new("0004_login_started").add_column(
            crate::tables::name("auth_refresh_token"),
            Column::new("started", Type::TimestampTz).null(),
        ),
        // Added in 0.6: who may sign up, edited on the admin's Sign-up page.
        Migration::new("0005_signup_rules").create_table(
            Table::new(crate::tables::name("auth_signup_rule"))
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("kind", Type::String(None)))
                .column(Column::new("value", Type::String(None)).unique())
                .column(Column::new("groups", Type::String(None)))
                .column(Column::new("note", Type::String(None)).null())
                .column(Column::new("expires", Type::TimestampTz).null())
                .column(Column::new("created", Type::TimestampTz))
                .column(Column::new("created_by", Type::String(None)).null())
                .column(Column::new("used", Type::TimestampTz).null()),
        ),
        // Added in 0.7: login attempts counted in the database (`DatabaseLoginStore`).
        Migration::new("0006_login_attempts").create_table(
            Table::new(crate::tables::name("auth_login_attempt"))
                .column(Column::new("subject", Type::String(None)).primary_key())
                .column(Column::new("attempts", Type::Integer))
                .column(Column::new("window_end", Type::BigInteger)),
        ),
        // Added in 0.7.1: staff signed in as other accounts (`App::impersonation`).
        Migration::new("0007_impersonation").create_table(
            Table::new(crate::tables::name("auth_impersonation"))
                .column(
                    Column::new("id", Type::Integer)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("grant_id", Type::String(None)).unique())
                .column(Column::new("staff", Type::String(None)))
                .column(Column::new("username", Type::String(None)))
                .column(Column::new("reason", Type::String(None)).null())
                .column(Column::new("via", Type::String(None)))
                .column(Column::new("started", Type::TimestampTz))
                .column(Column::new("expires", Type::TimestampTz))
                .column(Column::new("ended", Type::TimestampTz).null())
                .column(Column::new("ended_by", Type::String(None)).null())
                .column(Column::new("code_digest", Type::String(None)).null())
                .column(Column::new("code_expires", Type::TimestampTz).null()),
        ),
    ]
}

/// The upload tables, used when uploads are configured.
pub(crate) fn uploads() -> Vec<Migration> {
    vec![
        Migration::new("0001_initial")
            .create_table(
                Table::new(crate::tables::name("storage_file"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("key", Type::String(None)).unique())
                    .column(Column::new("filename", Type::String(None)))
                    .column(Column::new("content_type", Type::String(None)))
                    .column(Column::new("size", Type::BigInteger))
                    .column(Column::new("created_by", Type::String(None))),
            )
            .create_table(
                Table::new(crate::tables::name("storage_upload"))
                    .column(Column::new("id", Type::String(None)).primary_key())
                    .column(Column::new("key", Type::String(None)))
                    .column(Column::new("filename", Type::String(None)))
                    .column(Column::new("content_type", Type::String(None)))
                    .column(Column::new("size", Type::BigInteger))
                    .column(Column::new("received", Type::BigInteger))
                    .column(Column::new("parts", Type::Text))
                    .column(Column::new("created_by", Type::String(None))),
            ),
        // Resumable uploads expire, and a complete one names its file.
        Migration::new("0002_upload_expiry")
            .add_column(
                crate::tables::name("storage_upload"),
                Column::new("touched", Type::TimestampTz).null(),
            )
            .add_column(
                crate::tables::name("storage_upload"),
                Column::new("file_id", Type::Integer).null(),
            ),
    ]
}

/// The job tables, used when the project has jobs.
pub(crate) fn jobs() -> Vec<Migration> {
    vec![
        Migration::new("0001_initial")
            .create_table(
                Table::new(crate::tables::name("job_schedule"))
                    .column(Column::new("name", Type::String(None)).primary_key())
                    .column(Column::new("next_run", Type::TimestampTz))
                    .column(Column::new("lease_until", Type::TimestampTz).null())
                    .column(Column::new("lease_owner", Type::String(None)).null())
                    .column(Column::new("requested_by", Type::String(None)).null()),
            )
            .create_table(
                Table::new(crate::tables::name("job_run"))
                    .column(
                        Column::new("id", Type::Integer)
                            .primary_key()
                            .auto_increment(),
                    )
                    .column(Column::new("job", Type::String(None)))
                    .column(Column::new("started", Type::TimestampTz))
                    .column(Column::new("finished", Type::TimestampTz).null())
                    .column(Column::new("status", Type::String(None)))
                    .column(Column::new("error", Type::Text).null())
                    .column(Column::new("requested_by", Type::String(None)).null())
                    .column(Column::new("worker", Type::String(None)))
                    .index(Index::new(crate::tables::index("job_run", "job"), ["job"])),
            ),
        // Added in 0.7: one-off tasks.
        Migration::new("0002_tasks").create_table(
            Table::new(crate::tables::name("job_task"))
                .column(
                    Column::new("id", Type::BigInteger)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("task", Type::String(None)))
                .column(Column::new("payload", Type::Text))
                .column(Column::new("status", Type::String(None)))
                .column(Column::new("attempts", Type::Integer))
                .column(Column::new("run_at", Type::TimestampTz))
                .column(Column::new("lease_until", Type::TimestampTz).null())
                .column(Column::new("worker", Type::String(None)).null())
                .column(Column::new("error", Type::Text).null())
                .column(Column::new("created", Type::TimestampTz))
                .column(Column::new("finished", Type::TimestampTz).null())
                .index(Index::new(
                    crate::tables::index("job_task", "run_at"),
                    ["run_at"],
                )),
        ),
        // Added in 0.7.1: each server looks for due tasks every second, by status and time.
        Migration::new("0003_task_lookup")
            .add_index(crate::tables::name("job_task"), task_lookup()),
        // Added in 0.7.1: the keys of `tasks::queue_unique`.
        Migration::new("0004_task_keys").create_table(
            Table::new(crate::tables::name("job_task_key"))
                .column(Column::new("slot", Type::String(None)).primary_key())
                .column(Column::new("task_id", Type::BigInteger))
                .column(Column::new("created", Type::TimestampTz)),
        ),
    ]
}

/// The index due tasks are found with.
fn task_lookup() -> Index {
    Index::new(
        crate::tables::index("job_task", "status-run_at"),
        ["status", "run_at"],
    )
}

/// The audit log's table, used when the project turns it on.
pub(crate) fn audit() -> Vec<Migration> {
    vec![
        Migration::new("0001_initial").create_table(
            Table::new(crate::tables::name("audit_entry"))
                .column(
                    Column::new("id", Type::BigInteger)
                        .primary_key()
                        .auto_increment(),
                )
                .column(Column::new("at", Type::TimestampTz))
                .column(Column::new("username", Type::String(None)).null())
                .column(Column::new("via", Type::String(None)))
                .column(Column::new("model", Type::String(None)))
                .column(Column::new("object_id", Type::String(None)))
                .column(Column::new("action", Type::String(None)))
                .column(Column::new("label", Type::String(None)))
                .column(Column::new("changes", Type::Text))
                .index(Index::new(
                    crate::tables::index("audit_entry", "object_id"),
                    ["object_id"],
                ))
                .index(Index::new(
                    crate::tables::index("audit_entry", "at"),
                    ["at"],
                )),
        ),
        // Added in 0.7.1: the member of staff signed in as the account.
        Migration::new("0002_impersonator").add_column(
            crate::tables::name("audit_entry"),
            Column::new("impersonator", Type::String(None)).null(),
        ),
    ]
}

pub(crate) fn audit_tables() -> Result<Vec<EntityTable>, String> {
    Ok(vec![table_of::<crate::audit::stored::Entity>()?])
}

pub(crate) fn auth_tables() -> Result<Vec<EntityTable>, String> {
    use crate::users::{
        api_key, group, group_permission, identity, membership, recovery_code, refresh_token, user,
        user_permission,
    };
    Ok(vec![
        table_of::<identity::Entity>()?,
        table_of::<recovery_code::Entity>()?,
        table_of::<user::Entity>()?,
        table_of::<group::Entity>()?,
        table_of::<membership::Entity>()?,
        table_of::<user_permission::Entity>()?,
        table_of::<group_permission::Entity>()?,
        table_of::<api_key::Entity>()?,
        table_of::<refresh_token::Entity>()?,
        table_of::<crate::signup_rules::signup_rule::Entity>()?,
        table_of::<crate::login_store::login_attempt::Entity>()?,
        table_of::<crate::impersonation::grant::Entity>()?,
    ])
}

pub(crate) fn job_tables() -> Result<Vec<EntityTable>, String> {
    use crate::jobs::{run, schedule};
    Ok(vec![
        table_of::<schedule::Entity>()?,
        table_of::<run::Entity>()?,
        {
            // An index over two columns, which the model cannot declare.
            let mut tasks = table_of::<crate::tasks::task::Entity>()?;
            tasks.table.indexes.push(task_lookup());
            tasks
        },
        table_of::<crate::tasks::task_key::Entity>()?,
    ])
}

pub(crate) fn upload_tables() -> Result<Vec<EntityTable>, String> {
    use crate::uploads::{file, session};
    Ok(vec![
        table_of::<file::Entity>()?,
        table_of::<session::Entity>()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Never;

    impl Questions for Never {
        fn renamed_table(&mut self, _: &str, _: &str) -> bool {
            false
        }
        fn renamed_column(&mut self, _: &str, _: &str, _: &str) -> bool {
            false
        }
        fn fill(&mut self, table: &str, column: &Column) -> Result<Value, String> {
            Err(format!("{table}.{} needs a value", column.name))
        }
    }

    fn missing(migrations: &[Migration], tables: &[EntityTable]) -> Vec<String> {
        let state = State::after(migrations).unwrap();
        describe(&diff(&state, tables, &mut Never).unwrap())
    }

    #[test]
    fn built_in_migrations_build_the_built_in_models() {
        assert_eq!(
            missing(&auth(), &auth_tables().unwrap()),
            Vec::<String>::new()
        );
        assert_eq!(
            missing(&uploads(), &upload_tables().unwrap()),
            Vec::<String>::new()
        );
        assert_eq!(
            missing(&jobs(), &job_tables().unwrap()),
            Vec::<String>::new()
        );
        assert_eq!(
            missing(&audit(), &audit_tables().unwrap()),
            Vec::<String>::new()
        );
    }

    /// Prints a migration for whatever the built-in models have that the migrations lack:
    /// `cargo test --lib print_built_in -- --ignored --nocapture`.
    #[test]
    #[ignore = "a tool for writing built-in migrations"]
    fn print_built_in() {
        for (name, migrations, tables) in [
            ("auth", auth(), auth_tables().unwrap()),
            ("uploads", uploads(), upload_tables().unwrap()),
            ("jobs", jobs(), job_tables().unwrap()),
            ("audit", audit(), audit_tables().unwrap()),
        ] {
            let state = State::after(&migrations).unwrap();
            let ops = diff(&state, &tables, &mut Never).unwrap();
            println!("// {name}\n{}", render_migration("0001_initial", &ops));
        }
    }
}
