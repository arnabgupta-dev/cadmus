//! Sending e-mail: login links, password resets and other messages to account holders.
//!
//! [`Mailer`] is the seam: SMTP comes with the `smtp` feature (`SmtpMailer`); Azure
//! Communication Services, Amazon SES, SendGrid, Mailgun, Postmark and Resend with theirs
//! (`HttpMailer`); [`LogMailer`] writes messages to the log for development; anything else is
//! a few lines implementing the trait.

use async_trait::async_trait;

use crate::error::AdminError;

/// One message to one person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    /// The recipient's address.
    pub to: String,
    /// The subject line.
    pub subject: String,
    /// The message as plain text.
    pub text: String,
    /// The same message as HTML, for mail programs that show it.
    pub html: Option<String>,
}

/// Something that delivers [`Email`]s.
#[async_trait]
pub trait Mailer: Send + Sync {
    /// Sends one message.
    ///
    /// # Errors
    /// Whatever delivery fails with. The person who caused the message is not told, so that
    /// the answer cannot reveal whether an account exists; the failure is logged.
    async fn send(&self, email: Email) -> Result<(), AdminError>;
}

/// Writes each message to the log instead of sending it: for development, where the login
/// links can be copied from the terminal. This is what a site without `mail.url` uses.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogMailer;

#[async_trait]
impl Mailer for LogMailer {
    async fn send(&self, email: Email) -> Result<(), AdminError> {
        tracing::info!(
            to = %email.to,
            subject = %email.subject,
            "e-mail not sent (no mail.url set); its text:\n{}",
            email.text
        );
        Ok(())
    }
}

/// Sends `email` without making the request wait, logging a failure. The reply to whoever
/// asked must not depend on whether a message was sent, or it would tell them whether the
/// address has an account.
pub(crate) fn send_later(mailer: std::sync::Arc<dyn Mailer>, email: Email) {
    tokio::spawn(async move {
        let to = email.to.clone();
        if let Err(error) = mailer.send(email).await {
            tracing::error!(%to, %error, "e-mail could not be sent");
        }
    });
}

#[cfg(feature = "smtp")]
mod smtp;
#[cfg(feature = "smtp")]
pub use smtp::SmtpMailer;
#[cfg(any(
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
mod http;
#[cfg(any(
    feature = "acs",
    feature = "ses",
    feature = "sendgrid",
    feature = "mailgun",
    feature = "postmark",
    feature = "resend"
))]
pub use http::HttpMailer;

/// The Cargo feature that sends through `mail.url`, by its scheme.
fn feature_for(url: &str) -> Option<&'static str> {
    let trimmed = url.trim();
    if trimmed.len() > 9 && trimmed[..9].eq_ignore_ascii_case("endpoint=") {
        return Some("acs");
    }
    let scheme = trimmed.split_once("://")?.0.to_ascii_lowercase();
    Some(match scheme.as_str() {
        "smtp" | "smtps" => "smtp",
        "acs" => "acs",
        "ses" => "ses",
        "sendgrid" => "sendgrid",
        "mailgun" => "mailgun",
        "postmark" => "postmark",
        "resend" => "resend",
        _ => return None,
    })
}

/// The mailer `mail.url` asks for, sending as `from`.
pub(crate) fn from_url(url: &str, from: &str) -> Result<std::sync::Arc<dyn Mailer>, AdminError> {
    let _ = from;
    match feature_for(url) {
        #[cfg(feature = "smtp")]
        Some("smtp") => Ok(std::sync::Arc::new(SmtpMailer::new(url, from)?)),
        #[cfg(any(
            feature = "acs",
            feature = "ses",
            feature = "sendgrid",
            feature = "mailgun",
            feature = "postmark",
            feature = "resend"
        ))]
        Some(feature) if feature != "smtp" => Ok(std::sync::Arc::new(HttpMailer::new(url, from)?)),
        Some(feature) => Err(AdminError::Config(format!(
            "mail.url is set, but cadmus was built without its `{feature}` feature. In \
             Cargo.toml: cadmus = {{ ..., features = [\"{feature}\"] }} (or `cadmus add {feature}`)"
        ))),
        None => Err(AdminError::Config(
            "mail.url must start with smtps://, smtp://, acs://, ses://, sendgrid://, \
             mailgun://, postmark:// or resend:// (or be an Azure connection string)"
                .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_address_names_its_feature() {
        assert_eq!(feature_for("smtps://u:p@smtp.example.com"), Some("smtp"));
        assert_eq!(feature_for("SendGrid://SG.x"), Some("sendgrid"));
        assert_eq!(
            feature_for("endpoint=https://x.communication.azure.com/;accesskey=a2V5"),
            Some("acs")
        );
        for (url, feature) in [
            ("acs://k@x", "acs"),
            ("ses://eu-west-1", "ses"),
            ("mailgun://k@mg.example.com", "mailgun"),
            ("postmark://t", "postmark"),
            ("resend://k", "resend"),
        ] {
            assert_eq!(feature_for(url), Some(feature));
        }
        assert_eq!(feature_for("pigeon://coo"), None);
        assert_eq!(feature_for("not an address"), None);
    }

    #[test]
    fn a_service_without_its_feature_says_which_to_add() {
        #[cfg(not(feature = "postmark"))]
        {
            let error = from_url("postmark://t", "a@b.com")
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("`postmark` feature"), "{error}");
        }
        let error = from_url("pigeon://coo", "a@b.com")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("must start with"), "{error}");
    }
}
