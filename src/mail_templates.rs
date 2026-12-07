//! Messages written as templates: [`EmailTemplates`], and [`Mail`], the handle that renders
//! and sends them through the app's mailer.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use minijinja::{Environment, UndefinedBehavior};
use serde::Serialize;

use crate::error::AdminError;
use crate::mail::{Email, Mailer};

/// The messages your app sends, written as templates: each one a subject, a text and,
/// if you like, an HTML version, filled in from a context when sent. Templates use the same
/// language as the admin's pages (`{{ name }}`, `{% if %}`, `{% for %}`, filters), and can
/// extend or include shared ones, such as a layout every HTML message uses.
///
/// Usually loaded from a folder, where the message `welcome` is three files:
///
/// ```text
/// templates/email/welcome.subject.txt   Welcome to {{ site }}, {{ name }}
/// templates/email/welcome.txt           the text
/// templates/email/welcome.html          the HTML version (optional)
/// templates/email/base.html             a layout that welcome.html can extend
/// ```
///
/// HTML templates escape the values put into them; text and subjects do not. A value the
/// template names but the context lacks is an error, so a message is never sent with a
/// hole in it (`{% if x %}` may still test for one).
#[derive(Clone)]
pub struct EmailTemplates {
    env: Environment<'static>,
    names: BTreeSet<String>,
}

impl Default for EmailTemplates {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for EmailTemplates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailTemplates")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl EmailTemplates {
    /// No messages yet.
    #[must_use]
    pub fn new() -> Self {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::SemiStrict);
        Self {
            env,
            names: BTreeSet::new(),
        }
    }

    /// Every template in the folder `dir` and the folders below it, named by their path
    /// from `dir` (`welcome.txt`, `orders/shipped.html`, `base.html`). Each
    /// `<name>.subject.txt` makes a message `<name>`, which must also have `<name>.txt`.
    ///
    /// # Errors
    /// [`AdminError::Io`] if the folder cannot be read, [`AdminError::Template`] if a
    /// template is not valid, [`AdminError::Config`] if a message has no text.
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, AdminError> {
        let dir = dir.as_ref();
        let mut templates = Self::new();
        let mut folders = vec![dir.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    folders.push(path);
                    continue;
                }
                let Ok(relative) = path.strip_prefix(dir) else {
                    continue;
                };
                let name = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                // Editors' and systems' own files are not templates.
                if name.split('/').any(|part| part.starts_with('.')) || name.ends_with('~') {
                    continue;
                }
                let source = std::fs::read_to_string(&path)?;
                templates = templates.add_file(name, source)?;
            }
        }
        templates.check()?;
        Ok(templates)
    }

    /// Adds the message `name`: its subject, its text and, optionally, its HTML version.
    ///
    /// # Errors
    /// [`AdminError::Template`] if a template is not valid.
    pub fn add(
        self,
        name: &str,
        subject: &str,
        text: &str,
        html: Option<&str>,
    ) -> Result<Self, AdminError> {
        let mut templates = self
            .add_file(format!("{name}.subject.txt"), subject.to_owned())?
            .add_file(format!("{name}.txt"), text.to_owned())?;
        if let Some(html) = html {
            templates = templates.add_file(format!("{name}.html"), html.to_owned())?;
        }
        Ok(templates)
    }

    /// Adds one template file by its name, such as a layout (`base.html`) that messages
    /// extend, or a part they include. A name ending in `.subject.txt` makes a message.
    ///
    /// # Errors
    /// [`AdminError::Template`] if the template is not valid.
    pub fn add_file(
        mut self,
        name: impl Into<String>,
        source: impl Into<String>,
    ) -> Result<Self, AdminError> {
        let name = name.into();
        if let Some(message) = name.strip_suffix(".subject.txt") {
            self.names.insert(message.to_owned());
        }
        self.env.add_template_owned(name, source.into())?;
        Ok(self)
    }

    /// The names of the messages.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }

    fn check(&self) -> Result<(), AdminError> {
        for name in &self.names {
            if self.env.get_template(&format!("{name}.txt")).is_err() {
                return Err(AdminError::Config(format!(
                    "the e-mail `{name}` has a subject but no text: add `{name}.txt`"
                )));
            }
        }
        Ok(())
    }

    /// The message `name` to `to`, filled in from `context`.
    ///
    /// # Errors
    /// [`AdminError::NotFound`] if there is no such message, [`AdminError::Template`] if a
    /// template fails, as when it names a value `context` lacks.
    pub fn render(
        &self,
        name: &str,
        to: &str,
        context: impl Serialize,
    ) -> Result<Email, AdminError> {
        if !self.names.contains(name) {
            return Err(AdminError::NotFound(format!("e-mail template `{name}`")));
        }
        let context = minijinja::Value::from(minijinja::value::Serde(&context));
        let subject = self
            .env
            .get_template(&format!("{name}.subject.txt"))?
            .render(&context)?;
        let text = self
            .env
            .get_template(&format!("{name}.txt"))?
            .render(&context)?;
        let html = match self.env.get_template(&format!("{name}.html")) {
            Ok(template) => Some(template.render(&context)?),
            Err(error) if error.kind() == minijinja::ErrorKind::TemplateNotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(Email {
            to: to.to_owned(),
            // One line, whatever the template's line breaks: a header cannot hold more.
            subject: subject.split_whitespace().collect::<Vec<_>>().join(" "),
            text,
            html,
        })
    }
}

/// The app's mail: sends messages through its mailer (`mail.url`, or the one given to
/// [`crate::App::mailer`]), written out or from its [`EmailTemplates`]. Take it as an
/// argument in a handler, or get it from [`crate::App::mail`] for jobs, tasks and commands.
///
/// ```ignore
/// async fn order_shipped(mail: Mail, Json(order): Json<Order>) -> ApiResult<StatusCode> {
///     mail.send_template("orders/shipped", &order.email, json!({ "order": order }))
///         .await?;
///     Ok(StatusCode::NO_CONTENT)
/// }
/// ```
#[derive(Clone)]
pub struct Mail {
    mailer: Arc<dyn Mailer>,
    templates: Arc<EmailTemplates>,
}

impl std::fmt::Debug for Mail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mail")
            .field("templates", &self.templates)
            .finish_non_exhaustive()
    }
}

impl Mail {
    /// A handle over `mailer`, with `templates`.
    #[must_use]
    pub fn new(mailer: Arc<dyn Mailer>, templates: EmailTemplates) -> Self {
        Self {
            mailer,
            templates: Arc::new(templates),
        }
    }

    pub(crate) fn shared(mailer: Arc<dyn Mailer>, templates: Arc<EmailTemplates>) -> Self {
        Self { mailer, templates }
    }

    /// Sends `email` now.
    ///
    /// # Errors
    /// Whatever the mailer fails with.
    pub async fn send(&self, email: Email) -> Result<(), AdminError> {
        self.mailer.send(email).await
    }

    /// The message `name` to `to`, filled in from `context`, without sending it.
    ///
    /// # Errors
    /// As [`EmailTemplates::render`].
    pub fn render(
        &self,
        name: &str,
        to: &str,
        context: impl Serialize,
    ) -> Result<Email, AdminError> {
        self.templates.render(name, to, context)
    }

    /// Sends the message `name` to `to`, filled in from `context`, now.
    ///
    /// # Errors
    /// As [`EmailTemplates::render`], or whatever the mailer fails with.
    pub async fn send_template(
        &self,
        name: &str,
        to: &str,
        context: impl Serialize,
    ) -> Result<(), AdminError> {
        let email = self.render(name, to, context)?;
        self.send(email).await
    }

    /// Sends `email` in the background, so the request need not wait for the mail service;
    /// a failure is logged.
    pub fn send_later(&self, email: Email) {
        crate::mail::send_later(Arc::clone(&self.mailer), email);
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Mail {
    type Rejection = crate::ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        // Routes of the app's own already carry its state, for `CurrentUser`; one more
        // extension on every request would cost each of them, whether it sends mail or not.
        let state = parts
            .extensions
            .get::<crate::auth::Identify>()
            .map(|identify| &identify.0)
            .ok_or_else(|| {
                AdminError::Config(
                    "Mail only works in routes given to App::routes or App::api_routes".into(),
                )
            })?;
        Ok(Self::shared(
            Arc::clone(&state.mailer),
            Arc::clone(&state.email_templates),
        ))
    }
}

impl crate::routing::ApiInput for Mail {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn templates() -> EmailTemplates {
        EmailTemplates::new()
            .add_file(
                "base.html",
                "<html><body>{% block body %}{% endblock %}</body></html>",
            )
            .unwrap()
            .add(
                "welcome",
                "Welcome,\n  {{ name }}!\n",
                "Hello {{ name }}.{% if plan %} You are on {{ plan }}.{% endif %}",
                Some("{% extends 'base.html' %}{% block body %}<p>Hello {{ name }}</p>{% endblock %}"),
            )
            .unwrap()
            .add("plain", "Plain", "Just text", None)
            .unwrap()
    }

    #[test]
    fn messages_are_filled_in() {
        let email = templates()
            .render(
                "welcome",
                "ada@example.com",
                json!({"name": "Ada <3", "plan": "Pro"}),
            )
            .unwrap();
        assert_eq!(email.to, "ada@example.com");
        assert_eq!(email.subject, "Welcome, Ada <3!", "one line, not escaped");
        assert_eq!(email.text, "Hello Ada <3. You are on Pro.");
        assert_eq!(
            email.html.as_deref(),
            Some("<html><body><p>Hello Ada &lt;3</p></body></html>"),
            "escaped in HTML, through the layout"
        );
        let plain = templates().render("plain", "a@b.c", json!({})).unwrap();
        assert_eq!(plain.html, None);
    }

    #[test]
    fn mistakes_are_errors() {
        let templates = templates();
        // A value the message prints but the context lacks; an optional one may be missing.
        assert!(templates.render("welcome", "a@b.c", json!({})).is_err());
        assert!(
            templates
                .render("welcome", "a@b.c", json!({"name": "Bo"}))
                .is_ok()
        );
        assert!(matches!(
            templates.render("nope", "a@b.c", json!({})),
            Err(AdminError::NotFound(_))
        ));
        assert!(EmailTemplates::new().add("bad", "{{", "x", None).is_err());
    }

    #[test]
    fn a_folder_is_read_with_its_subfolders() {
        let dir = std::env::temp_dir().join(format!("cadmus-email-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("orders")).unwrap();
        std::fs::write(
            dir.join("base.html"),
            "<b>{% block body %}{% endblock %}</b>",
        )
        .unwrap();
        std::fs::write(
            dir.join("orders/shipped.subject.txt"),
            "Order {{ id }} shipped",
        )
        .unwrap();
        std::fs::write(
            dir.join("orders/shipped.txt"),
            "Your order {{ id }} is on its way.",
        )
        .unwrap();
        std::fs::write(
            dir.join("orders/shipped.html"),
            "{% extends 'base.html' %}{% block body %}{{ id }}{% endblock %}",
        )
        .unwrap();
        std::fs::write(dir.join(".DS_Store"), "{{").unwrap();
        let templates = EmailTemplates::from_dir(&dir).unwrap();
        assert_eq!(templates.names().collect::<Vec<_>>(), ["orders/shipped"]);
        let email = templates
            .render("orders/shipped", "a@b.c", json!({"id": 7}))
            .unwrap();
        assert_eq!(email.subject, "Order 7 shipped");
        assert_eq!(email.html.as_deref(), Some("<b>7</b>"));

        // A subject without a text.
        std::fs::write(dir.join("lonely.subject.txt"), "Hi").unwrap();
        let error = EmailTemplates::from_dir(&dir).unwrap_err().to_string();
        assert!(error.contains("lonely.txt"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
