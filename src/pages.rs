//! Pages of the project's own inside the admin, in its layout and menu, and the dashboard
//! above the models on the admin's home page.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::Serialize;

use crate::access::Access;
use crate::acting::Actor;
use crate::actions::ActionField;
use crate::error::AdminError;

pub(crate) type PageFn =
    Arc<dyn Fn(PageRequest) -> BoxFuture<'static, Result<PageContent, AdminError>> + Send + Sync>;

/// A page of the project's own in the admin, added with [`crate::App::admin_page`]: at
/// `<admin>/pages/<slug>`, in the admin's layout, listed in its menu under *Pages*.
///
/// ```ignore
/// app.admin_page(
///     AdminPage::new("sweep", "Store sweep", move |req| {
///         let db = db.clone();
///         async move {
///             if req.is_post() {
///                 let moved = stores::sweep(&db, req.parse::<i64>("older_than_days")?).await?;
///                 return Ok(PageContent::redirect(req.url()).notice(format!("Swept {moved} stores.")));
///             }
///             Ok(PageContent::new()
///                 .text("Moves stores nobody used for a while to cold storage.")
///                 .form(PageForm::new("Sweep now")
///                     .field(ActionField::integer("older_than_days", "Unused for (days)").default("90"))))
///         }
///     })
///     .permission("store", "sweep"),
/// )
/// ```
#[derive(Clone)]
pub struct AdminPage {
    pub(crate) slug: String,
    pub(crate) title: String,
    pub(crate) permission: Option<(String, String)>,
    pub(crate) superuser: bool,
    pub(crate) in_menu: bool,
    pub(crate) run: PageFn,
}

impl std::fmt::Debug for AdminPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminPage")
            .field("slug", &self.slug)
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

impl AdminPage {
    /// A page at `<admin>/pages/<slug>`, titled `title`, made by `handler` for each visit (and for
    /// each form sent from it). Any staff account may open it unless
    /// [`AdminPage::permission`] or [`AdminPage::superuser`] says otherwise.
    pub fn new<F, Fut>(slug: impl Into<String>, title: impl Into<String>, handler: F) -> Self
    where
        F: Fn(PageRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<PageContent, AdminError>> + Send + 'static,
    {
        Self {
            slug: slug.into(),
            title: title.into(),
            permission: None,
            superuser: false,
            in_menu: true,
            run: Arc::new(move |req| Box::pin(handler(req))),
        }
    }

    /// Only accounts with this permission on `model` may open it: one of the four actions,
    /// or one of the model's own ([`crate::ModelOptions::permission`]).
    #[must_use]
    pub fn permission(mut self, model: impl Into<String>, name: impl Into<String>) -> Self {
        self.permission = Some((model.into(), name.into()));
        self
    }

    /// Only superusers may open it.
    #[must_use]
    pub fn superuser(mut self) -> Self {
        self.superuser = true;
        self
    }

    /// Leaves it out of the menu, for a page reached from a link or a button of your own.
    #[must_use]
    pub fn hidden(mut self) -> Self {
        self.in_menu = false;
        self
    }

    /// Whether an account with `access` may open it.
    pub(crate) fn allows(&self, access: &Access) -> bool {
        if self.superuser {
            return access.is_superuser();
        }
        match &self.permission {
            Some((model, name)) => access.has_permission(model, name),
            None => true,
        }
    }
}

/// A visit to a page of your own, or a form sent from it.
#[derive(Debug, Clone)]
pub struct PageRequest {
    pub(crate) post: bool,
    pub(crate) query: HashMap<String, String>,
    pub(crate) form: HashMap<String, String>,
    pub(crate) actor: Actor,
    pub(crate) url: String,
    pub(crate) base: String,
}

impl PageRequest {
    /// Whether a form was sent (its CSRF token is already checked).
    #[must_use]
    pub fn is_post(&self) -> bool {
        self.post
    }

    /// Which form was sent, when the page has several: the name given to
    /// [`PageForm::named`].
    #[must_use]
    pub fn form_name(&self) -> Option<&str> {
        self.form.get(FORM_FIELD).map(String::as_str)
    }

    /// A value of the form sent; `None` if it was left empty or the field is not there.
    #[must_use]
    pub fn value(&self, name: &str) -> Option<&str> {
        self.form
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// A value of the form sent, parsed as `T`.
    ///
    /// # Errors
    /// [`AdminError::BadInput`] if it is empty or does not parse: the page is then shown
    /// again with the message, and what was typed.
    pub fn parse<T: std::str::FromStr>(&self, name: &str) -> Result<T, AdminError> {
        let bad = |message: &str| AdminError::BadInput {
            field: name.to_owned(),
            message: message.to_owned(),
        };
        self.value(name)
            .ok_or_else(|| bad(&format!("{name}: this field is required")))?
            .parse()
            .map_err(|_| bad(&format!("{name}: this value is not valid")))
    }

    /// A parameter of the page's address: `?store=12`.
    #[must_use]
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }

    /// The account visiting, with its permissions.
    #[must_use]
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// The login name of the account visiting.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.actor.username
    }

    /// Whether the account has the permission `name` on `model`.
    #[must_use]
    pub fn has_permission(&self, model: &str, name: &str) -> bool {
        self.actor.access.has_permission(model, name)
    }

    /// The page's own address, to return to after a form.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// An address in the admin: `admin_url("store/12")` is `/admin/store/12`.
    #[must_use]
    pub fn admin_url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }
}

/// The hidden field naming which form of a page was sent.
pub(crate) const FORM_FIELD: &str = "_form";

/// What a page shows: blocks one under the other, or a redirect.
#[derive(Debug, Clone, Default)]
pub struct PageContent {
    pub(crate) blocks: Vec<Block>,
    pub(crate) redirect: Option<String>,
    pub(crate) notice: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Block {
    Heading { text: String },
    Text { text: String },
    Stats { stats: Vec<Stat> },
    Table { table: Table },
    Chart { title: String, svg: String },
    Form { form: PageFormView },
    Links { links: Vec<(String, String)> },
    Html { html: String },
}

impl PageContent {
    /// An empty page, to add blocks to.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends the browser to `url` instead of showing a page: after a form, back to the page
    /// itself ([`PageRequest::url`]) so reloading does not send it again. With
    /// [`PageContent::notice`], the message is shown there.
    #[must_use]
    pub fn redirect(url: impl Into<String>) -> Self {
        Self {
            redirect: Some(url.into()),
            ..Self::default()
        }
    }

    /// A message shown at the top: of this page, or of the one redirected to.
    #[must_use]
    pub fn notice(mut self, text: impl Into<String>) -> Self {
        self.notice = Some(text.into());
        self
    }

    /// A heading.
    #[must_use]
    pub fn heading(mut self, text: impl Into<String>) -> Self {
        self.blocks.push(Block::Heading { text: text.into() });
        self
    }

    /// A paragraph of text.
    #[must_use]
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.blocks.push(Block::Text { text: text.into() });
        self
    }

    /// A row of figures, such as this month's revenue and sign-ups.
    #[must_use]
    pub fn stats(mut self, stats: impl IntoIterator<Item = Stat>) -> Self {
        self.blocks.push(Block::Stats {
            stats: stats.into_iter().collect(),
        });
        self
    }

    /// A table.
    #[must_use]
    pub fn table(mut self, table: Table) -> Self {
        self.blocks.push(Block::Table { table });
        self
    }

    /// A chart, drawn on the server: no script needed.
    #[must_use]
    pub fn chart(mut self, chart: Chart) -> Self {
        let svg = chart.svg();
        self.blocks.push(Block::Chart {
            title: chart.title,
            svg,
        });
        self
    }

    /// A form that sends its values back to this page, with the CSRF token; the handler sees
    /// them with [`PageRequest::is_post`] and [`PageRequest::value`].
    #[must_use]
    pub fn form(mut self, form: PageForm) -> Self {
        self.blocks.push(Block::Form {
            form: form.view(&HashMap::new()),
        });
        self
    }

    /// A row of buttons linking elsewhere: label and address.
    #[must_use]
    pub fn links<I, L, U>(mut self, links: I) -> Self
    where
        I: IntoIterator<Item = (L, U)>,
        L: Into<String>,
        U: Into<String>,
    {
        self.blocks.push(Block::Links {
            links: links
                .into_iter()
                .map(|(label, url)| (label.into(), url.into()))
                .collect(),
        });
        self
    }

    /// HTML of your own, shown as it is. Escape anything that comes from people (with
    /// [`crate::clean_html`], or your template engine), as it is not escaped here.
    #[must_use]
    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.blocks.push(Block::Html { html: html.into() });
        self
    }

    /// Fills the forms with what was typed, after a refused form.
    pub(crate) fn refill(&mut self, typed: &HashMap<String, String>) {
        for block in &mut self.blocks {
            if let Block::Form { form } = block {
                for field in &mut form.fields {
                    if let Some(value) = typed.get(&field.name) {
                        field.value.clone_from(value);
                    }
                }
            }
        }
    }
}

/// A figure on a page: a label, a value and an optional note under it.
#[derive(Debug, Clone, Serialize)]
pub struct Stat {
    label: String,
    value: String,
    note: Option<String>,
}

impl Stat {
    /// `Stat::new("Revenue this month", "€12,400")`.
    #[must_use]
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            note: None,
        }
    }

    /// A line under the value, such as `+12% on last month`.
    #[must_use]
    pub fn note(mut self, text: impl Into<String>) -> Self {
        self.note = Some(text.into());
        self
    }
}

/// A table on a page.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Table {
    columns: Vec<String>,
    rows: Vec<TableRow>,
}

#[derive(Debug, Clone, Serialize)]
struct TableRow {
    cells: Vec<String>,
    link: Option<String>,
}

impl Table {
    /// A table with these column headings.
    #[must_use]
    pub fn new<I, S>(columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            columns: columns.into_iter().map(Into::into).collect(),
            rows: Vec::new(),
        }
    }

    /// Adds a row.
    #[must_use]
    pub fn row<I, S>(mut self, cells: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rows.push(TableRow {
            cells: cells.into_iter().map(Into::into).collect(),
            link: None,
        });
        self
    }

    /// Adds a row whose first cell links to `url`.
    #[must_use]
    pub fn link_row<I, S>(mut self, cells: I, url: impl Into<String>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rows.push(TableRow {
            cells: cells.into_iter().map(Into::into).collect(),
            link: Some(url.into()),
        });
        self
    }
}

/// A bar or line chart on a page, drawn as SVG on the server.
#[derive(Debug, Clone)]
pub struct Chart {
    title: String,
    line: bool,
    labels: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
}

impl Chart {
    /// Bars, side by side for each label when there are several series.
    #[must_use]
    pub fn bar(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            line: false,
            labels: Vec::new(),
            series: Vec::new(),
        }
    }

    /// Lines, one per series.
    #[must_use]
    pub fn line(title: impl Into<String>) -> Self {
        Self {
            line: true,
            ..Self::bar(title)
        }
    }

    /// The labels along the bottom, such as days or months.
    #[must_use]
    pub fn labels<I, S>(mut self, labels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.labels = labels.into_iter().map(Into::into).collect();
        self
    }

    /// A series of values, one per label.
    #[must_use]
    pub fn series(
        mut self,
        name: impl Into<String>,
        values: impl IntoIterator<Item = f64>,
    ) -> Self {
        self.series
            .push((name.into(), values.into_iter().collect()));
        self
    }

    /// The chart as an SVG document; every text in it escaped.
    fn svg(&self) -> String {
        const W: f64 = 640.0;
        const H: f64 = 240.0;
        const LEFT: f64 = 48.0;
        const BOTTOM: f64 = 28.0;
        const TOP: f64 = 12.0;
        let plot_w = W - LEFT - 8.0;
        let plot_h = H - BOTTOM - TOP;
        let max = self
            .series
            .iter()
            .flat_map(|(_, values)| values.iter().copied())
            .filter(|v| v.is_finite())
            .fold(0.0_f64, f64::max);
        let top = nice_ceiling(max);
        let n = self
            .labels
            .len()
            .max(self.series.iter().map(|(_, v)| v.len()).max().unwrap_or(0))
            .max(1);
        let slot = plot_w / n as f64;
        let y = |v: f64| TOP + plot_h - (v.max(0.0) / top) * plot_h;
        let mut svg = format!(
            r#"<svg viewBox="0 0 {W} {H}" role="img" aria-label="{}" class="chart-svg" preserveAspectRatio="xMidYMid meet">"#,
            escape(&self.title)
        );
        // Grid lines and their values.
        for step in 0..=4 {
            let value = top * f64::from(step) / 4.0;
            let gy = y(value);
            svg.push_str(&format!(
                r#"<line x1="{LEFT}" x2="{}" y1="{gy:.1}" y2="{gy:.1}" class="grid"/><text x="{}" y="{:.1}" class="axis" text-anchor="end">{}</text>"#,
                W - 8.0,
                LEFT - 6.0,
                gy + 4.0,
                escape(&short_number(value))
            ));
        }
        let every = (n / 12).max(1);
        for (i, label) in self.labels.iter().enumerate() {
            if i % every != 0 {
                continue;
            }
            let x = LEFT + slot * (i as f64 + 0.5);
            svg.push_str(&format!(
                r#"<text x="{x:.1}" y="{}" class="axis" text-anchor="middle">{}</text>"#,
                H - 8.0,
                escape(label)
            ));
        }
        let count = self.series.len().max(1);
        for (s, (name, values)) in self.series.iter().enumerate() {
            let class = format!("series s{}", s % 6);
            if self.line {
                let points: Vec<String> = values
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.is_finite())
                    .map(|(i, v)| format!("{:.1},{:.1}", LEFT + slot * (i as f64 + 0.5), y(*v)))
                    .collect();
                svg.push_str(&format!(
                    r#"<polyline points="{}" class="{class} line"><title>{}</title></polyline>"#,
                    points.join(" "),
                    escape(name)
                ));
            } else {
                let width = (slot * 0.8) / count as f64;
                for (i, v) in values.iter().enumerate().filter(|(_, v)| v.is_finite()) {
                    let x = LEFT + slot * i as f64 + slot * 0.1 + width * s as f64;
                    let top_y = y(*v);
                    svg.push_str(&format!(
                        r#"<rect x="{x:.1}" y="{top_y:.1}" width="{:.1}" height="{:.1}" class="{class}"><title>{}: {}</title></rect>"#,
                        (width - 1.0).max(1.0),
                        (TOP + plot_h - top_y).max(0.0),
                        escape(name),
                        escape(&short_number(*v))
                    ));
                }
            }
        }
        svg.push_str("</svg>");
        if self.series.len() > 1 {
            svg.push_str(r#"<div class="legend">"#);
            for (s, (name, _)) in self.series.iter().enumerate() {
                svg.push_str(&format!(
                    r#"<span><i class="swatch s{}"></i>{}</span>"#,
                    s % 6,
                    escape(name)
                ));
            }
            svg.push_str("</div>");
        }
        svg
    }
}

/// The smallest of 1, 2 or 5 times a power of ten at or above `value`, so grid lines fall
/// on round numbers.
fn nice_ceiling(value: f64) -> f64 {
    if value <= 0.0 || !value.is_finite() {
        return 1.0;
    }
    let power = 10_f64.powf(value.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * power)
        .find(|candidate| *candidate >= value)
        .unwrap_or(10.0 * power)
}

/// `12500` as `12.5k`, `3` as `3`.
fn short_number(value: f64) -> String {
    let trim = |text: String| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text
        }
    };
    match value.abs() {
        v if v >= 1e9 => format!("{}B", trim(format!("{:.1}", value / 1e9))),
        v if v >= 1e6 => format!("{}M", trim(format!("{:.1}", value / 1e6))),
        v if v >= 1e3 => format!("{}k", trim(format!("{:.1}", value / 1e3))),
        _ => trim(format!("{value:.2}")),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// A form on a page, sent back to it.
#[derive(Debug, Clone)]
pub struct PageForm {
    name: Option<String>,
    title: Option<String>,
    submit: String,
    danger: bool,
    fields: Vec<ActionField>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PageFormView {
    name: Option<String>,
    title: Option<String>,
    submit: String,
    danger: bool,
    fields: Vec<PageFieldView>,
}

#[derive(Debug, Clone, Serialize)]
struct PageFieldView {
    name: String,
    label: String,
    kind: &'static str,
    required: bool,
    hint: Option<String>,
    value: String,
    choices: Vec<String>,
}

impl PageForm {
    /// A form whose button reads `submit`.
    #[must_use]
    pub fn new(submit: impl Into<String>) -> Self {
        Self {
            name: None,
            title: None,
            submit: submit.into(),
            danger: false,
            fields: Vec::new(),
        }
    }

    /// Names the form, for a page with several: [`PageRequest::form_name`] says which was
    /// sent.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// A heading above the form.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Adds a field: the same kinds actions ask for.
    #[must_use]
    pub fn field(mut self, field: ActionField) -> Self {
        self.fields.push(field);
        self
    }

    /// Shows its button in red.
    #[must_use]
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    fn view(&self, typed: &HashMap<String, String>) -> PageFormView {
        use crate::actions::ActionFieldKind as Kind;
        PageFormView {
            name: self.name.clone(),
            title: self.title.clone(),
            submit: self.submit.clone(),
            danger: self.danger,
            fields: self
                .fields
                .iter()
                .map(|f| PageFieldView {
                    name: f.name.clone(),
                    label: f.label.clone(),
                    kind: match f.kind {
                        Kind::Text => "text",
                        Kind::LongText => "long_text",
                        Kind::Integer => "integer",
                        Kind::Decimal => "decimal",
                        Kind::Boolean => "boolean",
                        Kind::Choice(_) => "choice",
                    },
                    required: f.required,
                    hint: f.hint.clone(),
                    value: typed
                        .get(&f.name)
                        .cloned()
                        .or_else(|| f.default.clone())
                        .unwrap_or_default(),
                    choices: match &f.kind {
                        Kind::Choice(choices) => choices.clone(),
                        _ => Vec::new(),
                    },
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_grid_lines_and_short_numbers() {
        assert_eq!(nice_ceiling(0.0), 1.0);
        assert_eq!(nice_ceiling(7.0), 10.0);
        assert_eq!(nice_ceiling(12.0), 20.0);
        assert_eq!(nice_ceiling(480.0), 500.0);
        assert_eq!(short_number(12_500.0), "12.5k");
        assert_eq!(short_number(3.0), "3");
        assert_eq!(short_number(2_000_000.0), "2M");
        assert_eq!(short_number(0.25), "0.25");
    }

    #[test]
    fn charts_escape_what_they_are_given() {
        let svg = Chart::bar("<script>")
            .labels(["Mon", "<b>Tue</b>"])
            .series("A&B", [1.0, 2.0])
            .series("C", [3.0, f64::NAN])
            .svg();
        assert!(!svg.contains("<script>") && !svg.contains("<b>"), "{svg}");
        assert!(svg.contains("&lt;b&gt;Tue&lt;/b&gt;") && svg.contains("A&amp;B"));
        assert_eq!(svg.matches("<rect").count(), 3, "NaN is left out");
        let line = Chart::line("Sign-ups")
            .labels(["a", "b"])
            .series("x", [1.0, 4.0])
            .svg();
        assert!(line.contains("<polyline"));
    }

    #[test]
    fn pages_check_who_may_open_them() {
        let page = AdminPage::new("p", "P", |_req| async { Ok(PageContent::new()) });
        assert!(page.allows(&Access::none()));
        let guarded = page.clone().permission("store", "sweep");
        assert!(!guarded.allows(&Access::none()));
        assert!(guarded.allows(&Access::none().grant_permission("store", "sweep")));
        assert!(
            !page
                .clone()
                .superuser()
                .allows(&Access::none().grant_permission("store", "sweep"))
        );
        assert!(page.superuser().allows(&Access::superuser()));
    }
}
