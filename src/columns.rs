//! List columns computed from each row, and list filters of the project's own.

use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use sea_orm::Condition;
use sea_orm::sea_query::IntoCondition;

use crate::error::AdminError;
use crate::resource::Row;

type RowFn = Arc<dyn Fn(&Row) -> String + Send + Sync>;
type PageFn =
    Arc<dyn Fn(Vec<Row>) -> BoxFuture<'static, Result<Vec<String>, AdminError>> + Send + Sync>;

#[derive(Clone)]
pub(crate) enum Compute {
    Row(RowFn),
    Page(PageFn),
}

/// A column of the admin's list that is not a column of the table: worked out from each row,
/// such as a full name from two columns, or for the whole page at once, such as how many
/// orders each customer has. Add it with [`crate::ModelOptions::list_column`], and name it in
/// [`crate::ModelOptions::list_display`] to place it.
///
/// ```ignore
/// ModelOptions::new()
///     .list_display(["id", "full_name", "orders", "created_at"])
///     .list_column(ListColumn::new("full_name", "Name", |row| {
///         format!("{} {}", row["first_name"].as_str().unwrap_or(""), row["last_name"].as_str().unwrap_or(""))
///     }).sort_by("last_name"))
///     .list_column(ListColumn::batch("orders", "Orders", move |rows| {
///         let db = db.clone();
///         async move { orders::count_per_customer(&db, &rows).await }
///     }))
/// ```
#[derive(Clone)]
pub struct ListColumn {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) sort_by: Option<String>,
    pub(crate) compute: Compute,
}

impl std::fmt::Debug for ListColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListColumn")
            .field("name", &self.name)
            .field("label", &self.label)
            .field("sort_by", &self.sort_by)
            .finish_non_exhaustive()
    }
}

impl ListColumn {
    /// A column worked out from each row: `compute` gets the row's values by column name
    /// and returns the text to show.
    pub fn new<F>(name: impl Into<String>, label: impl Into<String>, compute: F) -> Self
    where
        F: Fn(&Row) -> String + Send + Sync + 'static,
    {
        Self {
            name: name.into(),
            label: label.into(),
            sort_by: None,
            compute: Compute::Row(Arc::new(compute)),
        }
    }

    /// A column worked out for the whole page at once: `compute` gets the page's rows and
    /// returns one text per row, in the same order. One query for the page instead of one
    /// per row, for counts and other lookups.
    pub fn batch<F, Fut>(name: impl Into<String>, label: impl Into<String>, compute: F) -> Self
    where
        F: Fn(Vec<Row>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<String>, AdminError>> + Send + 'static,
    {
        Self {
            name: name.into(),
            label: label.into(),
            sort_by: None,
            compute: Compute::Page(Arc::new(move |rows| Box::pin(compute(rows)))),
        }
    }

    /// Clicking the heading orders the list by `column`, a column of the table: a full name
    /// by the last name, say.
    #[must_use]
    pub fn sort_by(mut self, column: impl Into<String>) -> Self {
        self.sort_by = Some(column.into());
        self
    }

    /// The column's text for each row.
    pub(crate) async fn compute(&self, rows: &[Row]) -> Result<Vec<String>, AdminError> {
        match &self.compute {
            Compute::Row(compute) => Ok(rows.iter().map(|row| compute(row)).collect()),
            Compute::Page(compute) => {
                let texts = compute(rows.to_vec()).await?;
                if texts.len() != rows.len() {
                    return Err(AdminError::Config(format!(
                        "list column `{}` gave {} texts for {} rows",
                        self.name,
                        texts.len(),
                        rows.len()
                    )));
                }
                Ok(texts)
            }
        }
    }
}

type ConditionFn = Arc<dyn Fn() -> Condition + Send + Sync>;

/// A filter of the project's own above the admin's list: a dropdown whose choices each stand
/// for a condition, such as "Over €100" or "Unpaid for a week". Add it with
/// [`crate::ModelOptions::custom_filter`]. The REST API takes it too, as `?<name>=<choice>`.
///
/// ```ignore
/// ModelOptions::new().custom_filter(
///     ListFilter::new("size", "Order size")
///         .choice("large", "Over €100", || order::Column::Total.gte(100))
///         .choice("stale", "Unpaid for a week", || {
///             Condition::all()
///                 .add(order::Column::PaidAt.is_null())
///                 .add(order::Column::CreatedAt.lt(Utc::now() - Duration::days(7)))
///         }),
/// )
/// ```
///
/// Each condition is built for each request, so "a week ago" is always a week ago. Conditions
/// are SeaORM's, so they work with models registered with [`crate::App::model`]; a
/// [`crate::Resource`] of your own sees a [`crate::Filter`] whose field is the filter's name
/// and whose value is the choice.
#[derive(Clone)]
pub struct ListFilter {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) choices: Vec<(String, String, ConditionFn)>,
}

impl std::fmt::Debug for ListFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListFilter")
            .field("name", &self.name)
            .field("label", &self.label)
            .field(
                "choices",
                &self.choices.iter().map(|(v, _, _)| v).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ListFilter {
    /// A filter set with `?<name>=<choice>`, shown as a dropdown labelled `label`.
    #[must_use]
    pub fn new(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            choices: Vec::new(),
        }
    }

    /// Adds a choice: its value in the address, its label in the dropdown, and the condition
    /// rows must meet when it is chosen.
    #[must_use]
    pub fn choice<F, C>(
        mut self,
        value: impl Into<String>,
        label: impl Into<String>,
        condition: F,
    ) -> Self
    where
        F: Fn() -> C + Send + Sync + 'static,
        C: IntoCondition,
    {
        self.choices.push((
            value.into(),
            label.into(),
            Arc::new(move || condition().into_condition()),
        ));
        self
    }

    /// The condition of the choice `value`, if there is one.
    pub(crate) fn condition(&self, value: &str) -> Option<Condition> {
        self.choices
            .iter()
            .find(|(v, _, _)| v == value)
            .map(|(_, _, condition)| condition())
    }

    pub(crate) fn has_choice(&self, value: &str) -> bool {
        self.choices.iter().any(|(v, _, _)| v == value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{Expr, ExprTrait, PostgresQueryBuilder, Query};

    #[tokio::test]
    async fn columns_give_one_text_per_row() {
        let rows: Vec<Row> = (1..=3)
            .map(|n| {
                let mut row = Row::new();
                row.insert("n".into(), n.into());
                row
            })
            .collect();
        let doubled = ListColumn::new("d", "D", |row| (row["n"].as_i64().unwrap() * 2).to_string());
        assert_eq!(doubled.compute(&rows).await.unwrap(), ["2", "4", "6"]);
        let batch = ListColumn::batch("b", "B", |rows| async move {
            Ok(rows.iter().map(|r| format!("#{}", r["n"])).collect())
        });
        assert_eq!(batch.compute(&rows).await.unwrap(), ["#1", "#2", "#3"]);
        let short = ListColumn::batch("s", "S", |_rows| async { Ok(vec!["x".to_owned()]) });
        let error = short.compute(&rows).await.unwrap_err().to_string();
        assert!(error.contains("gave 1 texts for 3 rows"), "{error}");
    }

    #[test]
    fn filters_build_their_condition_when_asked() {
        let filter = ListFilter::new("size", "Size")
            .choice("big", "Big", || Expr::col("total").gte(100))
            .choice("odd", "Odd", || {
                Condition::any()
                    .add(Expr::col("a").eq(1))
                    .add(Expr::col("b").eq(2))
            });
        assert!(filter.has_choice("big") && !filter.has_choice("huge"));
        assert!(filter.condition("huge").is_none());
        let sql = Query::select()
            .column("id")
            .from("t")
            .cond_where(filter.condition("odd").unwrap())
            .to_string(PostgresQueryBuilder);
        assert!(sql.contains(r#""a" = 1 OR "b" = 2"#), "{sql}");
    }
}
