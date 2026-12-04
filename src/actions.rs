//! Actions of the admin beyond saving a form: run your code on selected rows, on one record
//! or on the whole model, with a form of their own, a confirmation, a permission, and a
//! message or a page of results.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::acting::Actor;
use crate::error::AdminError;

type RunFn = Arc<
    dyn Fn(ActionContext) -> BoxFuture<'static, Result<ActionOutcome, AdminError>> + Send + Sync,
>;

/// An action of a model's admin pages, added with [`crate::ModelOptions::add_action`].
///
/// ```ignore
/// ModelOptions::new().add_action(
///     ModelAction::new("refund", "Refund", move |ctx| {
///         let db = db.clone();
///         async move {
///             let amount: i64 = ctx.parse("amount")?;
///             for id in ctx.ids() { /* refund `amount` cents on invoice `id` */ }
///             Ok(ActionOutcome::message(format!("Refunded {} invoices.", ctx.ids().len())))
///         }
///     })
///     .on_record()
///     .permission("refund")
///     .field(ActionField::integer("amount", "Amount in cents").required())
///     .field(ActionField::long_text("reason", "Reason"))
///     .confirm("Refund the customer? This cannot be undone.")
///     .danger(),
/// )
/// ```
#[derive(Clone)]
pub struct ModelAction {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) selected: bool,
    pub(crate) record: bool,
    pub(crate) list: bool,
    pub(crate) permission: String,
    pub(crate) confirm: Option<String>,
    pub(crate) fields: Vec<ActionField>,
    pub(crate) danger: bool,
    pub(crate) run: RunFn,
}

impl std::fmt::Debug for ModelAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelAction")
            .field("name", &self.name)
            .field("label", &self.label)
            .field("permission", &self.permission)
            .finish_non_exhaustive()
    }
}

impl ModelAction {
    /// An action named `name` (in URLs and forms), shown as `label`, that runs `run`. By
    /// default it is offered for the rows selected on the list page and needs the `change`
    /// permission; the methods below change where it is offered and what it asks first.
    pub fn new<F, Fut>(name: impl Into<String>, label: impl Into<String>, run: F) -> Self
    where
        F: Fn(ActionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ActionOutcome, AdminError>> + Send + 'static,
    {
        Self {
            name: name.into(),
            label: label.into(),
            selected: false,
            record: false,
            list: false,
            permission: "change".into(),
            confirm: None,
            fields: Vec::new(),
            danger: false,
            run: Arc::new(move |ctx| Box::pin(run(ctx))),
        }
    }

    /// Offers it for the rows selected on the list page. This is the default, unless
    /// [`ModelAction::on_record`] or [`ModelAction::on_list`] is used; call it as well to
    /// offer it there too.
    #[must_use]
    pub fn on_selected(mut self) -> Self {
        self.selected = true;
        self
    }

    /// Offers it as a button on each record's page, for that record.
    #[must_use]
    pub fn on_record(mut self) -> Self {
        self.record = true;
        self
    }

    /// Offers it as a button on the list page, for no record in particular: an import, a
    /// sweep, a report. [`ActionContext::ids`] is then empty.
    #[must_use]
    pub fn on_list(mut self) -> Self {
        self.list = true;
        self
    }

    /// The permission it needs on the model: `view`, `add`, `change` (the default) or
    /// `delete`, or one of the model's own ([`crate::ModelOptions::permission`]).
    #[must_use]
    pub fn permission(mut self, name: impl Into<String>) -> Self {
        self.permission = name.into();
        self
    }

    /// Asks this question on a page of its own before running, with the records it will
    /// run on. Actions with fields always get such a page.
    #[must_use]
    pub fn confirm(mut self, question: impl Into<String>) -> Self {
        self.confirm = Some(question.into());
        self
    }

    /// Asks for a value before running, on the action's page.
    #[must_use]
    pub fn field(mut self, field: ActionField) -> Self {
        self.fields.push(field);
        self
    }

    /// Shows its button in red: it deletes or undoes something.
    #[must_use]
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    /// Whether it is offered for selected rows.
    pub(crate) fn on_selected_rows(&self) -> bool {
        self.selected || (!self.record && !self.list)
    }

    /// Whether it needs a page before running: a question or fields.
    pub(crate) fn asks_first(&self) -> bool {
        self.confirm.is_some() || !self.fields.is_empty()
    }

    /// Checks the submitted values: required ones given, numbers and choices valid. The
    /// values of fields not on the form are dropped.
    pub(crate) fn check(
        &self,
        submitted: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>, AdminError> {
        let mut values = HashMap::new();
        for field in &self.fields {
            let bad = |message: &str| AdminError::BadInput {
                field: field.name.clone(),
                message: format!("{}: {message}", field.label),
            };
            let value = match field.kind {
                // Unticked boxes are not sent at all.
                ActionFieldKind::Boolean => {
                    if submitted.get(&field.name).is_some_and(|v| v == "true") {
                        "true"
                    } else {
                        "false"
                    }
                }
                _ => submitted.get(&field.name).map_or("", |v| v.trim()),
            };
            if value.is_empty() {
                if field.required {
                    return Err(bad("this field is required"));
                }
                continue;
            }
            match &field.kind {
                ActionFieldKind::Integer if value.parse::<i64>().is_err() => {
                    return Err(bad("must be a whole number"));
                }
                ActionFieldKind::Decimal if !is_decimal(value) => {
                    return Err(bad("must be a number, such as 12.50"));
                }
                ActionFieldKind::Choice(choices) if !choices.iter().any(|c| c == value) => {
                    return Err(bad(&format!("must be one of: {}", choices.join(", "))));
                }
                _ => {}
            }
            values.insert(field.name.clone(), value.to_owned());
        }
        Ok(values)
    }
}

fn is_decimal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let mut parts = digits.splitn(2, '.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next();
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    !whole.is_empty()
        && all_digits(whole)
        && fraction.is_none_or(|f| !f.is_empty() && all_digits(f))
}

/// What kind of value an [`ActionField`] takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActionFieldKind {
    Text,
    LongText,
    Integer,
    Decimal,
    Boolean,
    Choice(Vec<String>),
}

/// A value an action asks for before it runs, added with [`ModelAction::field`].
#[derive(Debug, Clone)]
pub struct ActionField {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) kind: ActionFieldKind,
    pub(crate) required: bool,
    pub(crate) hint: Option<String>,
    pub(crate) default: Option<String>,
}

impl ActionField {
    fn new(name: impl Into<String>, label: impl Into<String>, kind: ActionFieldKind) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            kind,
            required: false,
            hint: None,
            default: None,
        }
    }

    /// One line of text.
    #[must_use]
    pub fn text(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(name, label, ActionFieldKind::Text)
    }

    /// Several lines of text, such as a reason.
    #[must_use]
    pub fn long_text(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(name, label, ActionFieldKind::LongText)
    }

    /// A whole number.
    #[must_use]
    pub fn integer(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(name, label, ActionFieldKind::Integer)
    }

    /// A number with decimals, such as an amount, kept as exact text (`12.50`).
    #[must_use]
    pub fn decimal(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(name, label, ActionFieldKind::Decimal)
    }

    /// A tick box: `"true"` or `"false"`.
    #[must_use]
    pub fn boolean(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(name, label, ActionFieldKind::Boolean)
    }

    /// One of `choices`, from a dropdown.
    #[must_use]
    pub fn choice<I, S>(name: impl Into<String>, label: impl Into<String>, choices: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let choices = choices.into_iter().map(Into::into).collect();
        Self::new(name, label, ActionFieldKind::Choice(choices))
    }

    /// Refuses to run without a value.
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// A line of help under the input.
    #[must_use]
    pub fn hint(mut self, text: impl Into<String>) -> Self {
        self.hint = Some(text.into());
        self
    }

    /// The value the form starts with.
    #[must_use]
    pub fn default(mut self, value: impl Into<String>) -> Self {
        self.default = Some(value.into());
        self
    }
}

/// What an action runs with: the records, the values typed on its page, and who asked.
#[derive(Debug, Clone)]
pub struct ActionContext {
    pub(crate) ids: Vec<String>,
    pub(crate) values: HashMap<String, String>,
    pub(crate) actor: Actor,
}

impl ActionContext {
    /// The primary keys of the records it runs on: the selected rows, the one record, or
    /// none for an action on the list.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.ids
    }

    /// The value typed for field `name`; `None` if it was left empty.
    #[must_use]
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// The value of field `name` parsed as `T`, such as a number.
    ///
    /// # Errors
    /// [`AdminError::BadInput`] if it is empty or does not parse; the action's page is then
    /// shown again with the message.
    pub fn parse<T: std::str::FromStr>(&self, name: &str) -> Result<T, AdminError> {
        let bad = |message: &str| AdminError::BadInput {
            field: name.to_owned(),
            message: message.to_owned(),
        };
        self.value(name)
            .ok_or_else(|| bad("this field is required"))?
            .parse()
            .map_err(|_| bad("this value is not valid"))
    }

    /// The account that asked, with its permissions.
    #[must_use]
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// The login name of the account that asked.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.actor.username
    }
}

/// What an action did, shown to whoever ran it.
#[derive(Debug, Clone, Default)]
pub struct ActionOutcome {
    pub(crate) message: Option<String>,
    pub(crate) page: Option<ResultPage>,
}

/// A page of results, shown once.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ResultPage {
    pub(crate) title: String,
    pub(crate) paragraphs: Vec<String>,
    pub(crate) values: Vec<(String, String)>,
}

impl ActionOutcome {
    /// Done, with the usual message: the action's name and how many records it ran on.
    #[must_use]
    pub fn done() -> Self {
        Self::default()
    }

    /// Done, with this message shown above the page it returns to.
    #[must_use]
    pub fn message(text: impl Into<String>) -> Self {
        Self {
            message: Some(text.into()),
            page: None,
        }
    }

    /// Done, with a page of results titled `title` instead of a message: for what must be
    /// seen once and is not kept, such as a new API key. Add to it with
    /// [`ActionOutcome::text`] and [`ActionOutcome::value`]. The page is not stored:
    /// reloading or leaving it loses it.
    #[must_use]
    pub fn show(title: impl Into<String>) -> Self {
        Self {
            message: None,
            page: Some(ResultPage {
                title: title.into(),
                paragraphs: Vec::new(),
                values: Vec::new(),
            }),
        }
    }

    /// Adds a paragraph to the page of results (or makes the message, if there is no page).
    #[must_use]
    pub fn text(mut self, paragraph: impl Into<String>) -> Self {
        match &mut self.page {
            Some(page) => page.paragraphs.push(paragraph.into()),
            None => self.message = Some(paragraph.into()),
        }
        self
    }

    /// Adds a labelled value to the page of results, with a button to copy it.
    #[must_use]
    pub fn value(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        let page = self.page.get_or_insert_with(|| ResultPage {
            title: "Done".into(),
            paragraphs: Vec::new(),
            values: Vec::new(),
        });
        page.values.push((label.into(), value.into()));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action() -> ModelAction {
        ModelAction::new("refund", "Refund", |_ctx| async {
            Ok(ActionOutcome::done())
        })
        .field(ActionField::decimal("amount", "Amount").required())
        .field(ActionField::integer("days", "Days"))
        .field(ActionField::choice("why", "Why", ["late", "broken"]))
        .field(ActionField::boolean("notify", "Notify"))
    }

    fn submitted(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn values_are_checked_before_the_action_runs() {
        let ok = action()
            .check(&submitted(&[
                ("amount", " 12.50 "),
                ("why", "late"),
                ("extra", "x"),
            ]))
            .unwrap();
        assert_eq!(ok.get("amount").map(String::as_str), Some("12.50"));
        assert_eq!(ok.get("notify").map(String::as_str), Some("false"));
        assert!(!ok.contains_key("days") && !ok.contains_key("extra"));

        for (pairs, field) in [
            (vec![], "amount"),
            (vec![("amount", "12,5")], "amount"),
            (vec![("amount", "1."), ("days", "2")], "amount"),
            (vec![("amount", "1"), ("days", "two")], "days"),
            (vec![("amount", "1"), ("why", "bored")], "why"),
        ] {
            match action().check(&submitted(&pairs)) {
                Err(AdminError::BadInput { field: f, .. }) => assert_eq!(f, field),
                other => panic!("{pairs:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_action_is_offered_for_selected_rows_unless_placed_elsewhere() {
        let plain = ModelAction::new("a", "A", |_ctx| async { Ok(ActionOutcome::done()) });
        assert!(plain.on_selected_rows() && !plain.asks_first());
        let record = plain.clone().on_record();
        assert!(!record.on_selected_rows());
        assert!(record.clone().on_selected().on_selected_rows());
        assert!(plain.confirm("Sure?").asks_first());
    }
}
