---
title: E-mail
section: Guides
order: 120
summary: Sending login links, password resets, invitations and your own messages from templates, over SMTP or through Azure Communication Services, Amazon SES, SendGrid, Mailgun, Postmark or Resend.
---

Login links, password resets and invitations are sent by e-mail. Until `mail.url` is set,
messages are written to the server's log instead, so on your own machine you copy the link
from the terminal.

## Setting it up

Sending over SMTP is the `smtp` feature: `cadmus add smtp` (or `features = ["smtp"]` on the
`cadmus` dependency). Without it, messages always go to the log, and setting `mail.url`
stops the server at startup with the line to add.

```rust
mail: MailSettings {
    url: env_opt("MAIL_URL"),   // smtps://user:password@smtp.example.com
    from: Some("Acme <noreply@acme.com>".into()),
},
```

| `MAIL_URL` | Connection |
|---|---|
| `smtps://user:password@host` | TLS from the start, port 465 |
| `smtp://user:password@host:587?tls=required` | STARTTLS, port 587 |
| `smtp://localhost:1025` | unencrypted, accepted only to this machine (a test inbox such as Mailpit) |

Any provider with an SMTP service works.

## Through an e-mail service

Some services have no SMTP, or work better through their HTTP API. `mail.url` names the
service, and each one is its own feature, so a project compiles only the service it uses:

| Service | Feature | `MAIL_URL` |
|---|---|---|
| Azure Communication Services | `acs` | the resource's connection string, `endpoint=https://NAME.communication.azure.com/;accesskey=KEY`, or `acs://KEY@NAME.communication.azure.com` |
| Amazon SES | `ses` | `ses://eu-west-1` (your region) with `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`) set, or `ses://KEY_ID:SECRET@eu-west-1` |
| SendGrid | `sendgrid` | `sendgrid://API_KEY`; add `?region=eu` for an EU account |
| Mailgun | `mailgun` | `mailgun://API_KEY@mg.example.com` (your sending domain); add `?region=eu` for an EU account |
| Postmark | `postmark` | `postmark://SERVER_TOKEN`; add `?stream=NAME` for a message stream other than `outbound` |
| Resend | `resend` | `resend://API_KEY` |

`cadmus add sendgrid` (or the service you use) turns the feature on. Keys go in as the
service shows them, `+`, `/` and `=` included. `mail.from` must be an address the service
lets you send from: on Communication Services an address of the domain connected to the
resource (its display name is set there, not by `mail.from`), elsewhere a verified sender
or an address of a verified domain.

A message the service refuses (a wrong key, a sender it does not know) is logged with the
service's own words. When the service is busy (`429`) or failing (`5xx`), or cannot be
reached, the message is tried again up to four times in all, waiting 1, 2 and 4 seconds, or
as long as the service asks, up to a minute. This happens in the background, so nobody
waits for it. Communication Services and Resend are told it is the same message each time
and drop a repeat; the others have no way to, so in the rare case where a service failed
after accepting a message, it may arrive twice.

Built in code rather than from settings, the same mailer is `HttpMailer::new(url, from)`,
and `.attempts(n, first_wait)` changes how often it tries:

```rust
let mailer = cadmus::HttpMailer::new(&env("MAIL_URL")?, "Acme <noreply@acme.com>")?
    .attempts(6, std::time::Duration::from_secs(2));
let app = app.mailer(mailer);
```

`?endpoint=https://...` on `MAIL_URL` sends to another address of the service's API (a
proxy, or a test server: `http://` is accepted only to this machine).

Amazon SES takes keys only, from `MAIL_URL` or the `AWS_*` variables: not yet the roles of
EC2, ECS or EKS. Communication Services takes its access key: not yet a managed identity.

## Messages of your own

Your app's own messages (an order shipped, a weekly report) are sent through the same
mailer. Write them as templates, each one a subject, a text and, if you like, an HTML
version, in a folder such as `templates/email`:

```text
templates/email/base.html                    a layout the HTML messages share
templates/email/orders/shipped.subject.txt   Order {{ order.id }} is on its way
templates/email/orders/shipped.txt           Hello {{ name }}, your order ...
templates/email/orders/shipped.html          {% extends "base.html" %} ...
```

Load them in `src/main.rs`:

```rust
let app = App::from_settings(settings::settings()?)
    .await?
    .email_templates(cadmus::EmailTemplates::from_dir("templates/email")?);
```

and send one from a handler by taking `Mail` as an argument, with a context of any value
that serializes:

```rust
use cadmus::{ApiResult, Mail};

async fn ship(mail: Mail, Json(order): Json<Order>) -> ApiResult<StatusCode> {
    mail.send_template("orders/shipped", &order.email, json!({ "order": order, "name": order.name }))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
```

Jobs, tasks and commands get the same from `app.mail()`. `mail.render(name, to, context)`
fills a message in without sending it, `mail.send(email)` sends one written out, and
`mail.send_later(email)` sends it in the background so the request does not wait.

Templates use the language of the admin's pages (`{{ value }}`, `{% if %}`, `{% for %}`,
filters such as `join` and `default`), and can extend or include each other. HTML templates
escape the values put into them; texts and subjects do not, and a subject is made one line.
A value a template prints but the context lacks is an error rather than a gap in the
message; `{% if value %}` may still test for one. Templates are read and checked when the
app starts, so a mistake in one stops it there, and a subject without a text is refused.
They can also be added in code, as with `include_str!`:
`EmailTemplates::new().add("welcome", subject, text, Some(html))?`.

## Another service

For anything else, implement `cadmus::Mailer` (one `send` method) and pass it to
`App::mailer`.

## What is sent

- **Login links** (`AuthMethod::MagicLink`, the `magic-link` feature): the login page asks for an address and mails a
  link that works once, within 15 minutes. Opening it shows a button rather than logging in
  straight away, because mail scanners open links to check them.
- **Forgot your password?** appears under the password field when passwords are on and
  `server.public_url` is set. The link works for an hour.
- **Invitations:** on the new-account form, "Send an invitation instead" e-mails a link,
  valid once for 7 days, where the person chooses their password (on sites without
  passwords, the link just logs them in). The account's page can send it again.

The answer to "send me a link" is the same whether or not the address has an account, and
mail is sent in the background, so nobody can find out who is registered. Requests are
limited like login attempts.

"Works once" holds even if the link is sent many times at the same moment, as someone who
copied it might while its owner clicks: one request gets in, the others are told the link
was used. A login link is used up when its button is pressed, before the authenticator code
of an account with two-factor login; leave the code page and you need a new link. A link
that signs someone up makes their account and logs them in once. A reset link and an
invitation are used up when the password is set.
