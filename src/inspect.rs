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
    let mut columns = Vec::new();
    let mut foreign_keys = Vec::new();
    if backend == DatabaseBackend::Sqlite {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        for row in rows(db, format!("PRAGMA table_info({quoted})")).await? {
            columns.push(ColumnInfo {
                name: text(&row, "name")?,
                db_type: text(&row, "type")?.to_lowercase(),
                nullable: row.try_get::<i64>("", "notnull")? == 0,
                primary_key: row.try_get::<i64>("", "pk")? > 0,
            });
        }
        for row in rows(db, format!("PRAGMA foreign_key_list({quoted})")).await? {
            foreign_keys.push(ForeignKey {
                column: text(&row, "from")?,
                target_table: text(&row, "table")?,
                target_column: text(&row, "to")?,
            });
        }
        let sql = rows(
            db,
            format!(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = {}",
                literal(name)
            ),
        )
        .await?
        .first()
        .map(|row| text(row, "sql"))
        .transpose()?
        .unwrap_or_default();
        return Ok(TableInfo {
            name: name.to_owned(),
            columns,
            foreign_keys,
            checks: sqlite_checks(name, &sql),
        });
    }

    let schema = if backend == DatabaseBackend::Postgres {
        "current_schema()"
    } else {
        "DATABASE()"
    };
    let table = literal(name);
    let type_column = if backend == DatabaseBackend::Postgres {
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
    for row in rows(
        db,
        format!(
            "SELECT column_name AS name, {type_column} AS db_type, is_nullable AS nullable \
             FROM information_schema.columns \
             WHERE table_schema = {schema} AND table_name = {table} ORDER BY ordinal_position"
        ),
    )
    .await?
    {
        let column = text(&row, "name")?;
        columns.push(ColumnInfo {
            primary_key: primary.contains(&column),
            name: column,
            db_type: text(&row, "db_type")?.to_lowercase(),
            nullable: text(&row, "nullable")?.eq_ignore_ascii_case("YES"),
        });
    }
    let keys = if backend == DatabaseBackend::Postgres {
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
    let checks_sql = if backend == DatabaseBackend::Postgres {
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
    Ok(TableInfo {
        name: name.to_owned(),
        columns,
        foreign_keys,
        checks,
    })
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

/// What follows `ModelOptions::new()` on the line registering `table`'s model: its label and
/// its checks.
pub(crate) fn options(table: &TableInfo) -> String {
    let mut options = format!(".label({:?})", label(&table.name));
    for (name, condition) in &table.checks {
        let _ = write!(options, "\n            .check({name:?}, {condition:?})");
    }
    options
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

/// The model file for `table`, and notes on what could not be carried over. `models` are
/// the tables that have (or will have) a model, which foreign keys may point to.
pub(crate) fn render(table: &TableInfo, models: &[String]) -> (String, Vec<String>) {
    let mut notes = Vec::new();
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
    (code, notes)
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
        };
        let (code, notes) = render(&table, &["invoice".into(), "customer".into()]);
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
        };
        let (code, notes) = render(&table, &["link".into()]);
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
        };
        assert_eq!(
            options(&table),
            ".label(\"Invoice\")\n            .check(\"total_positive\", \"total > 0 AND note <> \\\"x\\\"\")"
        );
    }
}
