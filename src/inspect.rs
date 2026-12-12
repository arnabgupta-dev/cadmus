//! `inspectdb`: model files for tables a database already has, so that a project can take
//! over an existing schema. The models are written as `cadmus generate model` writes them;
//! `makemigrations` then describes the tables and `migrate --fake` records that they exist.

use std::fmt::Write as _;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement};

use crate::error::AdminError;

/// One column of an existing table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ColumnInfo {
    pub(crate) name: String,
    /// The type as the database names it, lowercased: `integer`, `character varying(80)`...
    pub(crate) db_type: String,
    pub(crate) nullable: bool,
    pub(crate) primary_key: bool,
    /// A unique constraint covers this column alone.
    pub(crate) unique: bool,
    /// The value new rows get, as the model can say it.
    pub(crate) default: Option<ColumnDefault>,
}

/// A column's default, as a model field states it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnDefault {
    Text(String),
    /// A number as the database prints it: `0`, `-1`, `0.5`.
    Number(String),
    Bool(bool),
    /// The time of the insert.
    Now,
    /// Any other SQL, as the database prints it: `gen_random_uuid()`, `'{}'::jsonb`.
    Sql(String),
    /// A default the model cannot state, with the reason.
    Unsupported(String),
}

/// An index or unique constraint of an existing table, other than its primary key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IndexInfo {
    pub(crate) name: String,
    pub(crate) columns: Vec<String>,
    pub(crate) unique: bool,
    /// The SQL condition of a partial index.
    pub(crate) condition: Option<String>,
    /// Why models cannot describe it (an expression, another index type...), if they cannot.
    pub(crate) unsupported: Option<String>,
}

/// A foreign key: `column` points to `target_table`.`target_column`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ForeignKey {
    pub(crate) column: String,
    pub(crate) target_table: String,
    pub(crate) target_column: String,
}

/// An existing table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TableInfo {
    pub(crate) name: String,
    pub(crate) columns: Vec<ColumnInfo>,
    pub(crate) foreign_keys: Vec<ForeignKey>,
    /// Its check constraints: name and condition (SQL, as the database gives it back).
    pub(crate) checks: Vec<(String, String)>,
    /// Its indexes and unique constraints over several columns, or with a name of their own.
    pub(crate) indexes: Vec<IndexInfo>,
    /// What was found that the model cannot carry.
    pub(crate) notes: Vec<String>,
}

fn text(row: &QueryResult, column: &str) -> Result<String, AdminError> {
    Ok(row.try_get::<String>("", column)?)
}

async fn rows(db: &DatabaseConnection, sql: String) -> Result<Vec<QueryResult>, AdminError> {
    Ok(db
        .query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await?)
}

/// Quotes `value` as an SQL string literal.
fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The tables of the database (its current schema on PostgreSQL), sorted by name.
pub(crate) async fn tables(db: &DatabaseConnection) -> Result<Vec<TableInfo>, AdminError> {
    let names: Vec<String> = match db.get_database_backend() {
        DatabaseBackend::Sqlite => rows(
            db,
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' ORDER BY name"
                .into(),
        )
        .await?
        .iter()
        .map(|row| text(row, "name"))
        .collect::<Result<_, _>>()?,
        backend => {
            let schema = if backend == DatabaseBackend::Postgres {
                "current_schema()"
            } else {
                "DATABASE()"
            };
            rows(
                db,
                format!(
                    "SELECT table_name AS name FROM information_schema.tables \
                     WHERE table_schema = {schema} AND table_type = 'BASE TABLE' ORDER BY table_name"
                ),
            )
            .await?
            .iter()
            .map(|row| text(row, "name"))
            .collect::<Result<_, _>>()?
        }
    };
    let mut tables = Vec::new();
    for name in names {
        tables.push(table(db, &name).await?);
    }
    Ok(tables)
}

async fn table(db: &DatabaseConnection, name: &str) -> Result<TableInfo, AdminError> {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::Sqlite {
        return sqlite_table(db, name).await;
    }
    let postgres = backend == DatabaseBackend::Postgres;
    let mut columns = Vec::new();
    let mut foreign_keys = Vec::new();
    let mut notes = Vec::new();
    let schema = if postgres {
        "current_schema()"
    } else {
        "DATABASE()"
    };
    let table = literal(name);
    let type_column = if postgres {
        // `data_type` says `character varying`; `udt_name` adds nothing for lengths.
        "data_type"
    } else {
        "column_type"
    };
    let primary: Vec<String> = rows(
        db,
        format!(
            "SELECT k.column_name AS name FROM information_schema.table_constraints c \
             JOIN information_schema.key_column_usage k \
               ON k.constraint_name = c.constraint_name AND k.table_schema = c.table_schema \
              AND k.table_name = c.table_name \
             WHERE c.constraint_type = 'PRIMARY KEY' AND c.table_schema = {schema} \
               AND c.table_name = {table}"
        ),
    )
    .await?
    .iter()
    .map(|row| text(row, "name"))
    .collect::<Result<_, _>>()?;
    // (`CHAR` alone is one character on PostgreSQL.)
    let (default_column, extra) = if postgres {
        ("column_default", "'' AS extra")
    } else {
        (
            "CAST(column_default AS CHAR)",
            "CAST(extra AS CHAR) AS extra",
        )
    };
    for row in rows(
        db,
        format!(
            "SELECT column_name AS name, {type_column} AS db_type, is_nullable AS nullable, \
                    {default_column} AS dflt, {extra} \
             FROM information_schema.columns \
             WHERE table_schema = {schema} AND table_name = {table} ORDER BY ordinal_position"
        ),
    )
    .await?
    {
        let column = text(&row, "name")?;
        let db_type = text(&row, "db_type")?.to_lowercase();
        let nullable = text(&row, "nullable")?.eq_ignore_ascii_case("YES");
        let raw: Option<String> = row.try_get("", "dflt")?;
        let extra = text(&row, "extra")?.to_lowercase();
        let primary_key = primary.contains(&column);
        let default = match raw {
            // A serial column's sequence.
            Some(raw) if postgres && raw.starts_with("nextval(") => (!primary_key)
                .then(|| ColumnDefault::Unsupported("takes the next number of a sequence".into())),
            Some(raw) if postgres => parse_default(&raw, &db_type),
            Some(raw) => mysql_default(&raw, &extra, &db_type, nullable),
            None => None,
        };
        if extra.contains("on update") {
            notes.push(format!(
                "column `{column}` is set again on every update ({}), which models cannot say; \
                 a migration that changes the column drops that",
                extra.trim()
            ));
        }
        columns.push(ColumnInfo {
            primary_key,
            name: column,
            db_type,
            nullable,
            unique: false,
            default,
        });
    }
    let keys = if postgres {
        format!(
            "SELECT k.column_name AS from_column, u.table_name AS to_table, \
                    u.column_name AS to_column \
             FROM information_schema.table_constraints c \
             JOIN information_schema.key_column_usage k \
               ON k.constraint_name = c.constraint_name AND k.table_schema = c.table_schema \
             JOIN information_schema.constraint_column_usage u \
               ON u.constraint_name = c.constraint_name AND u.constraint_schema = c.table_schema \
             WHERE c.constraint_type = 'FOREIGN KEY' AND c.table_schema = {schema} \
               AND c.table_name = {table}"
        )
    } else {
        format!(
            "SELECT column_name AS from_column, referenced_table_name AS to_table, \
                    referenced_column_name AS to_column \
             FROM information_schema.key_column_usage \
             WHERE table_schema = {schema} AND table_name = {table} \
               AND referenced_table_name IS NOT NULL"
        )
    };
    for row in rows(db, keys).await? {
        foreign_keys.push(ForeignKey {
            column: text(&row, "from_column")?,
            target_table: text(&row, "to_table")?,
            target_column: text(&row, "to_column")?,
        });
    }
    let checks_sql = if postgres {
        format!(
            "SELECT c.conname::text AS name, pg_get_constraintdef(c.oid) AS def \
             FROM pg_constraint c JOIN pg_class t ON t.oid = c.conrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             WHERE c.contype = 'c' AND n.nspname = current_schema() AND t.relname = {table} \
             ORDER BY c.conname"
        )
    } else {
        format!(
            "SELECT CAST(t.constraint_name AS CHAR) AS name, CAST(c.check_clause AS CHAR) AS def \
             FROM information_schema.table_constraints t \
             JOIN information_schema.check_constraints c \
               ON c.constraint_schema = t.constraint_schema \
              AND c.constraint_name = t.constraint_name \
             WHERE t.constraint_type = 'CHECK' AND t.table_schema = {schema} \
               AND t.table_name = {table} ORDER BY t.constraint_name"
        )
    };
    let mut checks = Vec::new();
    for row in rows(db, checks_sql).await? {
        let definition = text(&row, "def")?;
        checks.push((text(&row, "name")?, check_condition(&definition)));
    }
    let found = if postgres {
        postgres_indexes(db, &table).await?
    } else {
        mysql_indexes(db, &table, &foreign_keys).await?
    };
    let indexes = sort_indexes(name, &mut columns, found);
    Ok(TableInfo {
        name: name.to_owned(),
        columns,
        foreign_keys,
        checks,
        indexes,
        notes,
    })
}

/// An index as the database describes it, before it is sorted into column and model options.
struct FoundIndex {
    name: String,
    columns: Vec<String>,
    unique: bool,
    condition: Option<String>,
    unsupported: Option<String>,
    /// A unique constraint, rather than an index made with `CREATE UNIQUE INDEX`.
    constraint: bool,
}

/// The indexes of a PostgreSQL table, but for its primary key.
async fn postgres_indexes(
    db: &DatabaseConnection,
    table: &str,
) -> Result<Vec<FoundIndex>, AdminError> {
    let sql = format!(
        "SELECT i.relname::text AS name, ix.indisunique AS is_unique, \
                COALESCE(pg_get_expr(ix.indpred, ix.indrelid), '') AS condition, \
                COALESCE((SELECT c.contype::text FROM pg_constraint c \
                          WHERE c.conindid = i.oid AND c.conrelid = ix.indrelid LIMIT 1), '') AS kind, \
                am.amname::text AS method, \
                ix.indexprs IS NOT NULL AS on_expression, \
                ix.indnatts > ix.indnkeyatts AS includes, \
                EXISTS (SELECT 1 FROM unnest(ix.indoption::int2[]) o WHERE o <> 0) AS ordered, \
                EXISTS (SELECT 1 FROM unnest(ix.indclass::oid[]) c \
                        JOIN pg_opclass oc ON oc.oid = c WHERE NOT oc.opcdefault) AS operators, \
                (SELECT COALESCE(json_agg(a.attname::text ORDER BY k.n), '[]')::text \
                   FROM unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, n) \
                   JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum \
                  WHERE k.n <= ix.indnkeyatts) AS columns \
         FROM pg_index ix \
         JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN pg_class t ON t.oid = ix.indrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_am am ON am.oid = i.relam \
         WHERE n.nspname = current_schema() AND t.relname = {table} AND NOT ix.indisprimary \
         ORDER BY i.relname"
    );
    let mut found = Vec::new();
    for row in rows(db, sql).await? {
        let kind = text(&row, "kind")?;
        let method = text(&row, "method")?;
        let unsupported = if kind == "x" {
            Some("is an exclusion constraint".to_owned())
        } else if method != "btree" {
            Some(format!("is a {method} index"))
        } else if row.try_get::<bool>("", "on_expression")? {
            Some("is on an expression".to_owned())
        } else if row.try_get::<bool>("", "includes")? {
            Some("includes columns it is not on (INCLUDE)".to_owned())
        } else if row.try_get::<bool>("", "ordered")? {
            Some("orders a column descending or puts NULLs first".to_owned())
        } else if row.try_get::<bool>("", "operators")? {
            Some("uses an operator class of its own".to_owned())
        } else {
            None
        };
        let condition = text(&row, "condition")?;
        found.push(FoundIndex {
            name: text(&row, "name")?,
            columns: serde_json::from_str(&text(&row, "columns")?).unwrap_or_default(),
            unique: row.try_get("", "is_unique")?,
            condition: (!condition.is_empty()).then(|| check_condition(&condition)),
            unsupported,
            constraint: kind == "u",
        });
    }
    Ok(found)
}

/// The indexes of a MySQL table, but for its primary key and those MySQL made itself for
/// its foreign keys.
async fn mysql_indexes(
    db: &DatabaseConnection,
    table: &str,
    foreign_keys: &[ForeignKey],
) -> Result<Vec<FoundIndex>, AdminError> {
    let sql = format!(
        "SELECT CAST(index_name AS CHAR) AS name, CAST(non_unique AS SIGNED) AS non_unique, \
                CAST(column_name AS CHAR) AS column_name, CAST(sub_part AS SIGNED) AS sub_part, \
                CAST(index_type AS CHAR) AS index_type, \
                CAST(COALESCE(collation, 'A') AS CHAR) AS ordering \
         FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = {table} AND index_name <> 'PRIMARY' \
         ORDER BY index_name, seq_in_index"
    );
    let mut found: Vec<FoundIndex> = Vec::new();
    for row in rows(db, sql).await? {
        let name = text(&row, "name")?;
        if found.last().is_none_or(|index| index.name != name) {
            let index_type = text(&row, "index_type")?;
            found.push(FoundIndex {
                name: name.clone(),
                columns: Vec::new(),
                unique: row.try_get::<i64>("", "non_unique")? == 0,
                condition: None,
                unsupported: (index_type != "BTREE")
                    .then(|| format!("is a {} index", index_type.to_lowercase())),
                constraint: false,
            });
        }
        let index = found.last_mut().expect("pushed above");
        match row.try_get::<Option<String>>("", "column_name")? {
            Some(column) => index.columns.push(column),
            None => index.unsupported = Some("is on an expression".into()),
        }
        if row.try_get::<Option<i64>>("", "sub_part")?.is_some() {
            index.unsupported = Some("is on the first characters of a column only".into());
        }
        if text(&row, "ordering")? == "D" {
            index.unsupported = Some("orders a column descending".into());
        }
    }
    for index in &mut found {
        // `UNIQUE` on a column, named after it, as migrations make it.
        index.constraint =
            index.unique && index.columns.len() == 1 && index.name == index.columns[0];
    }
    // MySQL indexes each foreign key that has no index of its own.
    found.retain(|index| {
        index.unique
            || !foreign_keys
                .iter()
                .any(|key| index.columns == [key.column.clone()])
    });
    Ok(found)
}

/// Sorts what was found: a unique constraint on one column marks the column `unique`, as a
/// migration would drop it the same way (by its column on PostgreSQL, by the column's name on
/// MySQL, by rebuilding the table on SQLite), and the rest are written as model options.
fn sort_indexes(table: &str, columns: &mut [ColumnInfo], found: Vec<FoundIndex>) -> Vec<IndexInfo> {
    let mut indexes = Vec::new();
    for mut index in found {
        let plain = index.unique && index.condition.is_none() && index.unsupported.is_none();
        if plain
            && index.constraint
            && let [column] = index.columns.as_slice()
            && let Some(info) = columns.iter_mut().find(|c| c.name == *column)
        {
            info.unique = true;
            continue;
        }
        // SQLite names a unique constraint in the table's statement itself; migrations drop
        // it by rebuilding the table, whatever the model calls it.
        if index.name.starts_with("sqlite_autoindex_") {
            index.name = format!("{table}_{}_key", index.columns.join("_"));
        }
        indexes.push(IndexInfo {
            name: index.name,
            columns: index.columns,
            unique: index.unique,
            condition: index.condition,
            unsupported: index.unsupported,
        });
    }
    indexes.sort_by(|a, b| a.name.cmp(&b.name));
    indexes
}

/// A SQLite table, read through its `PRAGMA`s and the statements that made it.
async fn sqlite_table(db: &DatabaseConnection, name: &str) -> Result<TableInfo, AdminError> {
    let quoted = quote_name(name);
    let mut columns = Vec::new();
    let mut foreign_keys = Vec::new();
    for row in rows(db, format!("PRAGMA table_info({quoted})")).await? {
        let db_type = text(&row, "type")?.to_lowercase();
        let default = row
            .try_get::<Option<String>>("", "dflt_value")?
            .and_then(|raw| parse_default(&raw, &db_type));
        columns.push(ColumnInfo {
            name: text(&row, "name")?,
            db_type,
            nullable: row.try_get::<i64>("", "notnull")? == 0,
            primary_key: row.try_get::<i64>("", "pk")? > 0,
            unique: false,
            default,
        });
    }
    for row in rows(db, format!("PRAGMA foreign_key_list({quoted})")).await? {
        foreign_keys.push(ForeignKey {
            column: text(&row, "from")?,
            target_table: text(&row, "table")?,
            target_column: text(&row, "to")?,
        });
    }
    let statement = |kind: &str, of: &str| {
        format!(
            "SELECT sql FROM sqlite_master WHERE type = '{kind}' AND name = {}",
            literal(of)
        )
    };
    let sql = rows(db, statement("table", name))
        .await?
        .first()
        .map(|row| text(row, "sql"))
        .transpose()?
        .unwrap_or_default();
    let mut found = Vec::new();
    for row in rows(db, format!("PRAGMA index_list({quoted})")).await? {
        let origin = text(&row, "origin")?;
        if origin == "pk" {
            continue;
        }
        let index_name = text(&row, "name")?;
        let mut index = FoundIndex {
            name: index_name.clone(),
            columns: Vec::new(),
            unique: row.try_get::<i64>("", "unique")? == 1,
            condition: None,
            unsupported: None,
            constraint: origin == "u",
        };
        for part in rows(
            db,
            format!("PRAGMA index_xinfo({})", quote_name(&index_name)),
        )
        .await?
        {
            if part.try_get::<i64>("", "key")? == 0 {
                continue;
            }
            match part.try_get::<Option<String>>("", "name")? {
                Some(column) => index.columns.push(column),
                None => index.unsupported = Some("is on an expression".into()),
            }
            if part.try_get::<i64>("", "desc")? == 1 {
                index.unsupported = Some("orders a column descending".into());
            }
            let collation = text(&part, "coll")?;
            if !collation.eq_ignore_ascii_case("BINARY") {
                index.unsupported = Some(format!("compares with the collation {collation}"));
            }
        }
        if row.try_get::<i64>("", "partial")? == 1 {
            let made = rows(db, statement("index", &index_name))
                .await?
                .first()
                .map(|row| text(row, "sql"))
                .transpose()?
                .unwrap_or_default();
            index.condition = index_condition(&made);
            if index.condition.is_none() {
                index.unsupported = Some("has a condition that could not be read".into());
            }
        }
        found.push(index);
    }
    let indexes = sort_indexes(name, &mut columns, found);
    Ok(TableInfo {
        name: name.to_owned(),
        columns,
        foreign_keys,
        checks: sqlite_checks(name, &sql),
        indexes,
        notes: Vec::new(),
    })
}

/// `name` quoted as an SQLite identifier.
fn quote_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The condition of a partial index, from the `CREATE INDEX` statement SQLite keeps.
fn index_condition(sql: &str) -> Option<String> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut word_start = None;
    for (i, c) in sql.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' | '`' | '[' => quote = Some(if c == '[' { ']' } else { c }),
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            },
        }
        let in_word = quote.is_none() && (c.is_alphanumeric() || c == '_');
        match (in_word, word_start) {
            (true, None) => word_start = Some(i),
            (false, Some(start)) => {
                if depth == 0 && sql[start..i].eq_ignore_ascii_case("where") {
                    return Some(check_condition(&sql[i..]));
                }
                word_start = None;
            }
            _ => {}
        }
    }
    None
}

/// A default as PostgreSQL or SQLite prints it (`'USD'::character varying`, `0`, `now()`,
/// `(datetime('now'))`), as the model for a column of `db_type` can state it.
fn parse_default(raw: &str, db_type: &str) -> Option<ColumnDefault> {
    let raw = raw.trim();
    let mut text = raw;
    while let Some(inner) = outer_parentheses(text) {
        text = inner.trim();
    }
    let lower = text.to_ascii_lowercase();
    if lower == "null" || lower.starts_with("null::") {
        return None;
    }
    // A literal, maybe cast: `'USD'::character varying`, `'-1'::integer`.
    if let Some((value, rest)) = quoted(text) {
        let value = (rest.is_empty() || rest.starts_with("::"))
            .then(|| literal_default(&value, db_type))
            .flatten();
        return Some(value.unwrap_or_else(|| ColumnDefault::Sql(raw.to_owned())));
    }
    let bare = lower.split("::").next().unwrap_or_default().trim();
    if is_number(bare) || matches!(bare, "true" | "false") {
        return Some(
            literal_default(bare, db_type).unwrap_or_else(|| ColumnDefault::Sql(raw.to_owned())),
        );
    }
    let timestamp = db_type.starts_with("timestamp") || db_type.starts_with("datetime");
    if timestamp && matches!(bare, "now()" | "current_timestamp" | "current_timestamp()") {
        return Some(ColumnDefault::Now);
    }
    Some(ColumnDefault::Sql(raw.to_owned()))
}

/// A default as MySQL lists it: literals as their bare value, expressions marked
/// `DEFAULT_GENERATED` in `extra`.
fn mysql_default(raw: &str, extra: &str, db_type: &str, nullable: bool) -> Option<ColumnDefault> {
    let timestamp = db_type.starts_with("timestamp") || db_type.starts_with("datetime");
    let now = timestamp && raw.to_ascii_lowercase().starts_with("current_timestamp");
    // MariaDB quotes literals and writes `NULL` for none.
    if extra.contains("default_generated") || raw.starts_with('\'') || now {
        return parse_default(raw, db_type);
    }
    if nullable && raw == "NULL" && db_type.contains("char") {
        return None;
    }
    Some(literal_default(raw, db_type).unwrap_or_else(|| ColumnDefault::Sql(literal(raw))))
}

/// The literal `value` as a default for a column of `db_type`, if the field takes it.
fn literal_default(value: &str, db_type: &str) -> Option<ColumnDefault> {
    let (ty, _) = rust_type(db_type)?;
    match ty {
        "String" => Some(ColumnDefault::Text(value.to_owned())),
        "bool" => match value.to_ascii_lowercase().as_str() {
            "true" | "t" | "1" => Some(ColumnDefault::Bool(true)),
            "false" | "f" | "0" => Some(ColumnDefault::Bool(false)),
            _ => None,
        },
        "i16" | "i32" | "i64" | "u32" | "u64" | "f32" | "f64" | "Decimal" if is_number(value) => {
            Some(ColumnDefault::Number(value.to_owned()))
        }
        _ => None,
    }
}

/// The text of the SQL string literal `text` starts with, and what follows it.
fn quoted(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('\'')?;
    let mut value = String::new();
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                chars.next();
                value.push('\'');
                continue;
            }
            return Some((value, rest[i + 1..].trim()));
        }
        value.push(c);
    }
    None
}

/// `0`, `-1`, `2.50`, `1e3`.
fn is_number(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match digits.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e.strip_prefix(['-', '+']).unwrap_or(e))),
        None => (digits, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(whole.is_empty() && fraction.is_empty())
        && whole.chars().all(|c| c.is_ascii_digit())
        && fraction.chars().all(|c| c.is_ascii_digit())
        && exponent.is_none_or(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_digit()))
}

/// The condition of a check as PostgreSQL prints it (`CHECK ((price > 0))`) or MySQL keeps it
/// (`(price > 0)`), without the keyword and the parentheses around the whole.
fn check_condition(definition: &str) -> String {
    let mut text = definition.trim();
    if text.len() >= 5 && text[..5].eq_ignore_ascii_case("check") {
        text = text[5..].trim_start();
    }
    // PostgreSQL may add `NOT VALID` after a check not yet checked against old rows.
    if let Some(stripped) = text.strip_suffix("NOT VALID") {
        text = stripped.trim_end();
    }
    while let Some(inner) = outer_parentheses(text) {
        text = inner.trim();
    }
    text.to_owned()
}

/// What is inside the parentheses around the whole of `text`, if they are around all of it.
fn outer_parentheses(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in inner.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' | '`' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    // The first `(` closes before the end: `(a) AND (b)`.
                    if depth < 0 {
                        return None;
                    }
                }
                _ => {}
            },
        }
    }
    (depth == 0).then_some(inner)
}

/// The checks in a table's `CREATE TABLE` statement, as SQLite keeps it: `CHECK (...)` on a
/// column or the table, named by `CONSTRAINT name` before it or else `<table>_check_<n>`.
fn sqlite_checks(table: &str, sql: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = sql.chars().collect();
    let mut checks = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '\'' | '"' | '`' | '[') {
            let close = if c == '[' { ']' } else { c };
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != close {
                i += 1;
            }
            words.push(chars[start..i.min(chars.len())].iter().collect());
            i += 1;
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word.eq_ignore_ascii_case("check") {
                // The condition: from the next `(` to the one that closes it.
                let Some(open) = (i..chars.len()).find(|&j| chars[j] == '(') else {
                    break;
                };
                let mut depth = 0;
                let mut quote: Option<char> = None;
                let mut end = open;
                for (j, &ch) in chars.iter().enumerate().skip(open) {
                    match quote {
                        Some(q) if ch == q => quote = None,
                        Some(_) => {}
                        None => match ch {
                            '\'' | '"' | '`' => quote = Some(ch),
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = j;
                                    break;
                                }
                            }
                            _ => {}
                        },
                    }
                }
                let condition: String = chars[open + 1..end].iter().collect();
                let n = words.len();
                let name = if n >= 2 && words[n - 2].eq_ignore_ascii_case("constraint") {
                    words[n - 1].clone()
                } else {
                    format!("{table}_check_{}", checks.len() + 1)
                };
                checks.push((name, check_condition(&condition)));
                words.clear();
                i = end + 1;
                continue;
            }
            words.push(word);
            continue;
        }
        if c == ',' {
            words.clear();
        }
        i += 1;
    }
    checks
}

/// What `ModelOptions::new()` is followed by on the line registering `table`'s model: its
/// label, checks and indexes. `kept` are the columns the model has.
fn options(table: &TableInfo, kept: &[&str], notes: &mut Vec<String>) -> String {
    let mut options = format!(".label({:?})", label(&table.name));
    for (name, condition) in &table.checks {
        let _ = write!(options, "\n            .check({name:?}, {condition:?})");
    }
    for index in &table.indexes {
        if let Some(reason) = &index.unsupported {
            notes.push(format!(
                "index `{}` {reason}, which models cannot describe; left out",
                index.name
            ));
            continue;
        }
        if let Some(missing) = index.columns.iter().find(|c| !kept.contains(&c.as_str())) {
            notes.push(format!(
                "index `{}` is on `{missing}`, which the model leaves out; left out too",
                index.name
            ));
            continue;
        }
        let method = match (index.unique, index.condition.is_some()) {
            (true, false) => "unique",
            (true, true) => "unique_where",
            (false, false) => "index",
            (false, true) => "index_where",
        };
        let _ = write!(
            options,
            "\n            .{method}({:?}, {:?}",
            index.name, index.columns
        );
        if let Some(condition) = &index.condition {
            let _ = write!(options, ", {condition:?}");
        }
        options.push(')');
    }
    options
}

/// The `#[sea_orm(...)]` attribute giving a field its default.
fn default_attribute(default: &ColumnDefault) -> Option<String> {
    let expression = |rust: String| Some(format!("#[sea_orm(default_expr = {rust:?})]"));
    match default {
        ColumnDefault::Text(text) => Some(format!("#[sea_orm(default_value = {text:?})]")),
        ColumnDefault::Bool(b) => Some(format!("#[sea_orm(default_value = {b})]")),
        ColumnDefault::Now => expression("Expr::current_timestamp()".into()),
        ColumnDefault::Number(n) if n.starts_with('-') => expression(format!("Expr::val({n})")),
        // Without a suffix, Rust takes an integer for an `i32`.
        ColumnDefault::Number(n) if n.parse::<i32>().is_ok() => {
            Some(format!("#[sea_orm(default_value = {n})]"))
        }
        ColumnDefault::Number(n) if n.parse::<i64>().is_ok() => {
            Some(format!("#[sea_orm(default_value = {n}i64)]"))
        }
        ColumnDefault::Number(n) if n.contains(['.', 'e', 'E']) => {
            Some(format!("#[sea_orm(default_value = {n})]"))
        }
        ColumnDefault::Number(n) | ColumnDefault::Sql(n) => {
            expression(format!("Expr::cust({n:?})"))
        }
        ColumnDefault::Unsupported(_) => None,
    }
}

/// The Rust type and `#[sea_orm(...)]` attribute for a database type, or `None` for a type
/// models cannot hold.
fn rust_type(db_type: &str) -> Option<(&'static str, Option<&'static str>)> {
    let base = db_type.split(['(', ' ']).next().unwrap_or_default().trim();
    let unsigned = db_type.contains("unsigned");
    Some(match base {
        "smallint" | "int2" | "smallserial" | "tinyint" if db_type.starts_with("tinyint(1)") => {
            ("bool", None)
        }
        "smallint" | "int2" | "smallserial" | "tinyint" => ("i16", None),
        "integer" | "int" | "int4" | "serial" | "mediumint" if unsigned => ("u32", None),
        "integer" | "int" | "int4" | "serial" | "mediumint" => ("i32", None),
        "bigint" | "int8" | "bigserial" if unsigned => ("u64", None),
        "bigint" | "int8" | "bigserial" => ("i64", None),
        "real" | "float4" => ("f32", None),
        "double" | "float8" | "float" => ("f64", None),
        "numeric" | "decimal" => ("Decimal", None),
        "boolean" | "bool" => ("bool", None),
        "character" | "char" | "varchar" | "nvarchar" | "nchar" => ("String", None),
        "text" | "longtext" | "mediumtext" | "tinytext" | "clob" | "citext" => {
            ("String", Some("#[sea_orm(column_type = \"Text\")]"))
        }
        "timestamp" if db_type.contains("with time zone") => ("DateTimeWithTimeZone", None),
        "timestamptz" => ("DateTimeWithTimeZone", None),
        "timestamp" | "datetime" => ("DateTime", None),
        "date" => ("Date", None),
        "time" if !db_type.contains("with time zone") => ("Time", None),
        "json" | "jsonb" => ("Json", None),
        "uuid" => ("Uuid", None),
        _ => return None,
    })
}

/// A column name as a Rust field, which may not be a keyword.
fn field_name(column: &str) -> Option<String> {
    let valid = column
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && column
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        return None;
    }
    const KEYWORDS: [&str; 38] = [
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true",
        "type", "unsafe", "use", "where", "while", "gen",
    ];
    Some(if KEYWORDS.contains(&column) {
        format!("r#{column}")
    } else {
        column.to_owned()
    })
}

fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

/// What `inspectdb` writes for a table.
pub(crate) struct Model {
    /// The model file.
    pub(crate) code: String,
    /// What follows `ModelOptions::new()` where the model is registered.
    pub(crate) options: String,
    /// What could not be carried over.
    pub(crate) notes: Vec<String>,
}

/// The model for `table`. `models` are the tables that have (or will have) a model, which
/// foreign keys may point to.
pub(crate) fn render(table: &TableInfo, models: &[String]) -> Model {
    let mut notes = Vec::new();
    let mut kept = Vec::new();
    let keys: Vec<&ColumnInfo> = table.columns.iter().filter(|c| c.primary_key).collect();
    if keys.len() != 1 {
        notes.push(format!(
            "has {} primary key columns; the admin and the API need exactly one",
            keys.len()
        ));
    }
    let mut body = String::new();
    let mut eq = true;
    for column in &table.columns {
        let Some(name) = field_name(&column.name) else {
            notes.push(format!(
                "column `{}` is not a valid field name; left out",
                column.name
            ));
            continue;
        };
        let Some((ty, attribute)) = rust_type(&column.db_type) else {
            notes.push(format!(
                "column `{}` has type `{}`, which models do not support; left out",
                column.name, column.db_type
            ));
            continue;
        };
        if matches!(ty, "f32" | "f64" | "Json") {
            eq = false;
        }
        kept.push(column.name.as_str());
        if column.unique && !column.primary_key {
            let _ = writeln!(body, "    #[sea_orm(unique)]");
        }
        match &column.default {
            Some(ColumnDefault::Unsupported(reason)) => notes.push(format!(
                "column `{}` {reason} by default, which models cannot say; left out",
                column.name
            )),
            Some(default) => {
                if let Some(attribute) = default_attribute(default) {
                    let _ = writeln!(body, "    {attribute}");
                }
            }
            None => {}
        }
        if column.primary_key && keys.len() == 1 {
            let auto = matches!(ty, "i16" | "i32" | "i64" | "u32" | "u64");
            let _ = writeln!(
                body,
                "    #[sea_orm(primary_key{})]",
                if auto { "" } else { ", auto_increment = false" }
            );
        } else if column.primary_key {
            let _ = writeln!(body, "    #[sea_orm(primary_key, auto_increment = false)]");
        }
        if let Some(attribute) = attribute {
            let _ = writeln!(body, "    {attribute}");
        }
        let ty = if column.nullable && !column.primary_key {
            format!("Option<{ty}>")
        } else {
            ty.to_owned()
        };
        let _ = writeln!(body, "    pub {name}: {ty},");
    }

    let mut relations = String::new();
    for key in &table.foreign_keys {
        if !models.contains(&key.target_table) {
            notes.push(format!(
                "`{}` points to `{}`, which has no model; no relation written",
                key.column, key.target_table
            ));
            continue;
        }
        let path = if key.target_table == table.name {
            String::new()
        } else {
            format!("super::{}::", key.target_table)
        };
        let variant = pascal_case(key.column.trim_end_matches("_id"));
        let _ = writeln!(
            relations,
            "    #[sea_orm(\n        belongs_to = \"{path}Entity\",\n        from = \"Column::{}\",\n        to = \"{path}Column::{}\"\n    )]\n    {variant},",
            pascal_case(&key.column),
            pascal_case(&key.target_column),
        );
    }
    let relations = if relations.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{\n{relations}}}")
    };
    let options = options(table, &kept, &mut notes);
    notes.extend(table.notes.iter().cloned());
    let eq = if eq { ", Eq" } else { "" };
    let header = if notes.is_empty() {
        String::new()
    } else {
        let mut header = String::from("// Written by `inspectdb`. To check:\n");
        for note in &notes {
            let _ = writeln!(header, "// - {note}");
        }
        header.push('\n');
        header
    };
    let code = format!(
        r#"{header}use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq{eq}, DeriveEntityModel)]
#[sea_orm(table_name = "{table}")]
pub struct Model {{
{body}}}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {relations}

// Checks and changes made on every save or delete (`before_save`, `before_delete`...) go
// here; see "Checks and hooks" in the Models guide.
impl ActiveModelBehavior for ActiveModel {{}}
"#,
        table = table.name,
    );
    Model {
        code,
        options,
        notes,
    }
}

/// `blog_posts` -> `Blog posts`.
pub(crate) fn label(table: &str) -> String {
    let words = table.replace('_', " ");
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, db_type: &str, nullable: bool, primary_key: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            db_type: db_type.into(),
            nullable,
            primary_key,
            unique: false,
            default: None,
        }
    }

    #[test]
    fn types_map_to_model_fields() {
        let table = TableInfo {
            name: "invoice".into(),
            columns: vec![
                column("id", "bigint", false, true),
                column("number", "character varying(20)", false, false),
                column("notes", "text", true, false),
                column("total", "numeric(12,2)", false, false),
                column("sent_at", "timestamp with time zone", true, false),
                column("paid", "boolean", false, false),
                column("customer_id", "integer", false, false),
                column("type", "varchar(10)", false, false),
                column("scan", "bytea", true, false),
            ],
            foreign_keys: vec![ForeignKey {
                column: "customer_id".into(),
                target_table: "customer".into(),
                target_column: "id".into(),
            }],
            checks: Vec::new(),
            indexes: Vec::new(),
            notes: Vec::new(),
        };
        let Model { code, notes, .. } = render(&table, &["invoice".into(), "customer".into()]);
        for line in [
            "#[sea_orm(table_name = \"invoice\")]",
            "    #[sea_orm(primary_key)]\n    pub id: i64,",
            "    pub number: String,",
            "    #[sea_orm(column_type = \"Text\")]\n    pub notes: Option<String>,",
            "    pub total: Decimal,",
            "    pub sent_at: Option<DateTimeWithTimeZone>,",
            "    pub paid: bool,",
            "    pub r#type: String,",
            "belongs_to = \"super::customer::Entity\"",
            "from = \"Column::CustomerId\"",
            "    Customer,",
        ] {
            assert!(code.contains(line), "missing {line:?} in\n{code}");
        }
        assert!(!code.contains("pub scan"), "{code}");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("bytea"));
        assert!(code.starts_with("// Written by `inspectdb`. To check:"));
    }

    #[test]
    fn keys_to_tables_without_models_and_odd_primary_keys_are_noted() {
        let table = TableInfo {
            name: "link".into(),
            columns: vec![
                column("a", "integer", false, true),
                column("b", "integer", false, true),
            ],
            foreign_keys: vec![ForeignKey {
                column: "a".into(),
                target_table: "elsewhere".into(),
                target_column: "id".into(),
            }],
            checks: Vec::new(),
            indexes: Vec::new(),
            notes: Vec::new(),
        };
        let Model { code, notes, .. } = render(&table, &["link".into()]);
        assert!(code.contains("pub enum Relation {}"), "{code}");
        assert_eq!(notes.len(), 2, "{notes:?}");
    }

    #[test]
    fn check_conditions_lose_the_keyword_and_outer_parentheses() {
        assert_eq!(check_condition("CHECK ((price > 0))"), "price > 0");
        assert_eq!(check_condition("(`price` > 0)"), "`price` > 0");
        assert_eq!(check_condition("CHECK ((a > 0)) NOT VALID"), "a > 0");
        // Parentheses that are not around the whole stay.
        assert_eq!(
            check_condition("(a > 0) AND (b > 0)"),
            "(a > 0) AND (b > 0)"
        );
        assert_eq!(
            check_condition("CHECK ((name <> ')'::text))"),
            "name <> ')'::text"
        );
    }

    #[test]
    fn sqlite_checks_are_read_from_the_table_statement() {
        let sql = "CREATE TABLE \"invoice\" (\n\
            id INTEGER PRIMARY KEY,\n\
            total INTEGER NOT NULL CHECK (total >= 0),\n\
            status VARCHAR(10) DEFAULT 'check' CONSTRAINT status_known CHECK (status IN ('open', 'paid')),\n\
            note TEXT,\n\
            CONSTRAINT \"note_or_total\" CHECK ((note IS NOT NULL) OR (total > 0)),\n\
            CHECK (length(note) < 500)\n\
        )";
        assert_eq!(
            sqlite_checks("invoice", sql),
            [
                ("invoice_check_1".to_owned(), "total >= 0".to_owned()),
                (
                    "status_known".to_owned(),
                    "status IN ('open', 'paid')".to_owned()
                ),
                (
                    "note_or_total".to_owned(),
                    "(note IS NOT NULL) OR (total > 0)".to_owned()
                ),
                (
                    "invoice_check_4".to_owned(),
                    "length(note) < 500".to_owned()
                ),
            ]
        );
        assert!(sqlite_checks("t", "CREATE TABLE t (id INTEGER)").is_empty());
    }

    #[test]
    fn checks_go_on_the_registration_line() {
        let table = TableInfo {
            name: "invoice".into(),
            columns: Vec::new(),
            foreign_keys: Vec::new(),
            checks: vec![(
                "total_positive".into(),
                "total > 0 AND note <> \"x\"".into(),
            )],
            indexes: Vec::new(),
            notes: Vec::new(),
        };
        assert_eq!(
            render(&table, &[]).options,
            ".label(\"Invoice\")\n            .check(\"total_positive\", \"total > 0 AND note <> \\\"x\\\"\")"
        );
    }

    fn index(name: &str, columns: &[&str], unique: bool, condition: Option<&str>) -> IndexInfo {
        IndexInfo {
            name: name.into(),
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            unique,
            condition: condition.map(Into::into),
            unsupported: None,
        }
    }

    #[test]
    fn indexes_unique_columns_and_defaults_are_carried_over() {
        let mut public_id = column("public_id", "uuid", false, false);
        public_id.unique = true;
        let mut currency = column("currency", "character varying", false, false);
        currency.default = parse_default("'USD'::character varying", "character varying");
        let mut balance = column("balance", "numeric", false, false);
        balance.default = parse_default("0", "numeric");
        let mut created = column("created_at", "timestamp with time zone", false, false);
        created.default = parse_default("now()", "timestamp with time zone");
        let mut tags = column("tags", "jsonb", false, false);
        tags.default = parse_default("'{}'::jsonb", "jsonb");
        let mut id = column("id", "integer", false, true);
        id.default = None;
        let table = TableInfo {
            name: "wallet".into(),
            columns: vec![
                id,
                public_id,
                column("owner_user_id", "integer", true, false),
                column("owner_org_id", "integer", true, false),
                currency,
                balance,
                created,
                tags,
                column("scan", "bytea", true, false),
            ],
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            indexes: vec![
                index("wallet_currency_idx", &["currency"], false, None),
                index(
                    "wallet_live_user",
                    &["owner_user_id"],
                    true,
                    Some("owner_user_id IS NOT NULL"),
                ),
                index("wallet_open", &["currency"], false, Some("balance > 0")),
                index(
                    "wallet_org_currency",
                    &["owner_org_id", "currency"],
                    true,
                    None,
                ),
                index("wallet_scan", &["scan"], false, None),
                IndexInfo {
                    unsupported: Some("is a gin index".into()),
                    ..index("wallet_tags", &["tags"], false, None)
                },
            ],
            notes: Vec::new(),
        };
        let model = render(&table, &[]);
        for line in [
            "    #[sea_orm(unique)]\n    pub public_id: Uuid,",
            "    #[sea_orm(default_value = \"USD\")]\n    pub currency: String,",
            "    #[sea_orm(default_value = 0)]\n    pub balance: Decimal,",
            "    #[sea_orm(default_expr = \"Expr::current_timestamp()\")]\n    pub created_at: DateTimeWithTimeZone,",
            "    #[sea_orm(default_expr = \"Expr::cust(\\\"'{}'::jsonb\\\")\")]\n    pub tags: Json,",
            "    #[sea_orm(primary_key)]\n    pub id: i32,",
        ] {
            assert!(
                model.code.contains(line),
                "missing {line:?} in\n{}",
                model.code
            );
        }
        assert_eq!(
            model.options,
            ".label(\"Wallet\")\n            \
             .index(\"wallet_currency_idx\", [\"currency\"])\n            \
             .unique_where(\"wallet_live_user\", [\"owner_user_id\"], \"owner_user_id IS NOT NULL\")\n            \
             .index_where(\"wallet_open\", [\"currency\"], \"balance > 0\")\n            \
             .unique(\"wallet_org_currency\", [\"owner_org_id\", \"currency\"])"
        );
        // What could not be carried over is said, in the file and to whoever ran it.
        let notes = model.notes.join("\n");
        assert!(notes.contains("`wallet_scan` is on `scan`"), "{notes}");
        assert!(notes.contains("`wallet_tags` is a gin index"), "{notes}");
        assert!(
            model
                .code
                .contains("// - index `wallet_tags` is a gin index")
        );
    }

    #[test]
    fn defaults_are_read_as_the_field_can_state_them() {
        use ColumnDefault::*;
        let text = "character varying(3)";
        assert_eq!(
            parse_default("'USD'::character varying", text),
            Some(Text("USD".into()))
        );
        assert_eq!(
            parse_default("'it''s'::text", "text"),
            Some(Text("it's".into()))
        );
        assert_eq!(parse_default("NULL::character varying", text), None);
        assert_eq!(
            parse_default("0", "numeric(20,6)"),
            Some(Number("0".into()))
        );
        assert_eq!(
            parse_default("'-1'::integer", "integer"),
            Some(Number("-1".into()))
        );
        assert_eq!(parse_default("(-1)", "integer"), Some(Number("-1".into())));
        assert_eq!(
            parse_default("0.5", "double precision"),
            Some(Number("0.5".into()))
        );
        assert_eq!(parse_default("true", "boolean"), Some(Bool(true)));
        assert_eq!(
            parse_default("now()", "timestamp with time zone"),
            Some(Now)
        );
        assert_eq!(parse_default("CURRENT_TIMESTAMP", "datetime"), Some(Now));
        assert_eq!(
            parse_default("gen_random_uuid()", "uuid"),
            Some(Sql("gen_random_uuid()".into()))
        );
        assert_eq!(
            parse_default("'2020-01-01'::date", "date"),
            Some(Sql("'2020-01-01'::date".into()))
        );
        assert_eq!(
            parse_default("(datetime('now'))", "datetime"),
            Some(Sql("(datetime('now'))".into()))
        );
        // MySQL gives literals bare, and marks expressions.
        assert_eq!(
            mysql_default("USD", "", "varchar(3)", false),
            Some(Text("USD".into()))
        );
        assert_eq!(
            mysql_default("0", "", "tinyint(1)", false),
            Some(Bool(false))
        );
        assert_eq!(
            mysql_default("CURRENT_TIMESTAMP", "default_generated", "timestamp", false),
            Some(Now)
        );
        assert_eq!(
            mysql_default("uuid()", "default_generated", "char(36)", false),
            Some(Sql("uuid()".into()))
        );
        assert_eq!(
            mysql_default("2020-01-01", "", "date", false),
            Some(Sql("'2020-01-01'".into()))
        );
    }

    #[test]
    fn defaults_become_attributes_that_compile() {
        use ColumnDefault::*;
        let attribute = |d| default_attribute(&d).unwrap();
        assert_eq!(
            attribute(Number("12".into())),
            "#[sea_orm(default_value = 12)]"
        );
        assert_eq!(
            attribute(Number("10000000000".into())),
            "#[sea_orm(default_value = 10000000000i64)]"
        );
        assert_eq!(
            attribute(Number("-1".into())),
            "#[sea_orm(default_expr = \"Expr::val(-1)\")]"
        );
        assert_eq!(
            attribute(Number("2.50".into())),
            "#[sea_orm(default_value = 2.50)]"
        );
        assert_eq!(
            attribute(Number("123456789012345678901234".into())),
            "#[sea_orm(default_expr = \"Expr::cust(\\\"123456789012345678901234\\\")\")]"
        );
        assert_eq!(attribute(Bool(true)), "#[sea_orm(default_value = true)]");
        assert!(default_attribute(&Unsupported("x".into())).is_none());
    }

    #[test]
    fn numbers() {
        for yes in ["0", "-1", "+2", "2.50", ".5", "1e3", "1.5E-3"] {
            assert!(is_number(yes), "{yes}");
        }
        for no in ["", "-", ".", "1e", "abc", "1.2.3", "0x10", "1 2"] {
            assert!(!is_number(no), "{no}");
        }
    }

    #[test]
    fn sqlite_index_conditions_are_read_from_the_statement() {
        assert_eq!(
            index_condition(
                "CREATE UNIQUE INDEX \"live\" ON \"wallet\" (\"owner_user_id\") WHERE owner_user_id IS NOT NULL"
            )
            .as_deref(),
            Some("owner_user_id IS NOT NULL")
        );
        assert_eq!(
            index_condition("CREATE INDEX \"where\" ON t (a) where (b > 'where')").as_deref(),
            Some("b > 'where'")
        );
        assert_eq!(index_condition("CREATE INDEX i ON t (a)"), None);
    }
}
