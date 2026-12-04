use std::fmt;

use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::error::EmailError;

/// What every send takes, whatever its form.
#[derive(Debug, Clone, Default)]
pub(crate) struct SendOptions {
    pub(crate) distinct_id: Option<String>,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) max_retries: Option<u32>,
    pub(crate) scheduled_at: Option<DateTime<Utc>>,
}

/// One email from an email template made transactional in PostHog, sent by
/// the template's ID.
///
/// The template sets its own sender, subject and content. Only
/// [`new`](Self::new) is required. Needs `posthog` 1.0.0 or later, or
/// `posthog-rs` 0.31.0 or later.
/// Use 1.1.2 or later of either: earlier releases call the
/// `/api/projects/@current/messaging/` routes, which PostHog is removing.
///
/// ```
/// use posthog::TemplateEmail;
/// use serde_json::json;
///
/// let email = TemplateEmail::new("jane@example.com", "0190f6d2-7c1e-7b3a-9f5e-1c2d3e4f5a6b")
///     .template_data(json!({ "name": "Jane" }))
///     .distinct_id("user_123")
///     .idempotency_key("welcome:user_123");
/// ```
#[derive(Debug, Clone)]
pub struct TemplateEmail {
    pub(crate) to: String,
    pub(crate) template_id: String,
    pub(crate) template_data: Option<Value>,
    pub(crate) options: SendOptions,
}

impl TemplateEmail {
    /// An email to one recipient address from the template with this UUID.
    pub fn new(to: impl Into<String>, template_id: impl Into<String>) -> Self {
        Self {
            to: to.into(),
            template_id: template_id.into(),
            template_data: None,
            options: SendOptions::default(),
        }
    }

    /// Values for the template's `{{ variables.* }}` placeholders, as a JSON
    /// object. Sent as `message_data`.
    pub fn template_data(mut self, data: Value) -> Self {
        self.template_data = Some(data);
        self
    }

    /// The recipient's distinct ID in your product. The email's events go to
    /// this person. Without it, they go to a person whose distinct ID is the
    /// email address.
    pub fn distinct_id(mut self, distinct_id: impl Into<String>) -> Self {
        self.options.distinct_id = Some(distinct_id.into());
        self
    }

    /// 1 to 255 visible ASCII characters. See [`CodeEmail::idempotency_key`].
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.options.idempotency_key = Some(key.into());
        self
    }

    /// Overrides the client's `email_request_max_retries` for this send. `0`
    /// turns retries off.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.options.max_retries = Some(max_retries);
        self
    }

    /// When to send the email, at most 7 days ahead. See
    /// [`CodeEmail::scheduled_at`].
    pub fn scheduled_at<Tz: TimeZone>(mut self, at: DateTime<Tz>) -> Self {
        self.options.scheduled_at = Some(at.with_timezone(&Utc));
        self
    }
}

/// One email whose content your code rendered, such as React Email output,
/// named by a key. PostHog sends it as is.
///
/// It needs [`new`](Self::new), and [`html`](Self::html), [`text`](Self::text)
/// or both. Every other method is optional. Without `text`, PostHog derives
/// it from the `html`. To send a React email, render it to HTML in your app
/// and pass the HTML.
///
/// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.31.0 or later.
/// Use 1.1.2 or later of either: earlier releases call the
/// `/api/projects/@current/messaging/` routes, which PostHog is removing. On
/// `posthog-rs`, [`sensitive`](Self::sensitive) and
/// [`tracking`](Self::tracking) need 0.32.0, and [`cc`](Self::cc),
/// [`bcc`](Self::bcc) and [`attachment`](Self::attachment) need 0.33.0.
///
/// ```
/// use posthog::CodeEmail;
///
/// # let rendered_html = String::new();
/// let email = CodeEmail::new("jane@example.com", "password-reset", "Reset your password")
///     .html(rendered_html)
///     .from("Acme <security@example.com>")
///     .distinct_id("user_123");
/// ```
#[derive(Debug, Clone)]
pub struct CodeEmail {
    pub(crate) to: String,
    pub(crate) content: CodeContent,
    pub(crate) cc: Vec<String>,
    pub(crate) bcc: Vec<String>,
    pub(crate) attachments: Vec<EmailAttachment>,
    pub(crate) headers: Map<String, Value>,
    pub(crate) tags: Map<String, Value>,
    pub(crate) capture_engagement: Option<bool>,
    pub(crate) category: Option<String>,
    pub(crate) options: SendOptions,
}

/// What a [`CodeEmail`] and a [`CodeBatch`] both send.
#[derive(Debug, Clone)]
pub(crate) struct CodeContent {
    pub(crate) template_key: String,
    pub(crate) subject: String,
    pub(crate) html: Option<String>,
    pub(crate) text: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) reply_to: Vec<String>,
    pub(crate) sensitive: Option<bool>,
    pub(crate) tracking: Option<EmailTracking>,
}

impl CodeContent {
    fn new(template_key: String, subject: String) -> Self {
        Self {
            template_key,
            subject,
            html: None,
            text: None,
            from: None,
            reply_to: Vec::new(),
            sensitive: None,
            tracking: None,
        }
    }
}

impl CodeEmail {
    /// An email to one recipient address, with a subject.
    ///
    /// `template_key` names the email, such as `"password-reset"`, so its
    /// metrics, logs and status group under it in PostHog. It takes letters,
    /// digits, hyphens and underscores, at most 400.
    pub fn new(
        to: impl Into<String>,
        template_key: impl Into<String>,
        subject: impl Into<String>,
    ) -> Self {
        Self {
            to: to.into(),
            content: CodeContent::new(template_key.into(), subject.into()),
            cc: Vec::new(),
            bcc: Vec::new(),
            attachments: Vec::new(),
            headers: Map::new(),
            tags: Map::new(),
            capture_engagement: None,
            category: None,
            options: SendOptions::default(),
        }
    }

    /// The HTML body.
    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.content.html = Some(html.into());
        self
    }

    /// The plain-text body.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.content.text = Some(text.into());
        self
    }

    /// A verified sender, such as `"Acme <security@example.com>"`. Without
    /// it, PostHog uses the project's default sender.
    pub fn from(mut self, from: impl Into<String>) -> Self {
        self.content.from = Some(from.into());
        self
    }

    /// Adds a reply-to address. Call it again to add more.
    pub fn reply_to(mut self, address: impl Into<String>) -> Self {
        self.content.reply_to.push(address.into());
        self
    }

    /// Adds an address that gets a visible copy. Call it again to add more,
    /// at most 10. Each is a bare address, such as `"finance@example.com"`,
    /// with no name.
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.33.0 or later.
    pub fn cc(mut self, address: impl Into<String>) -> Self {
        self.cc.push(address.into());
        self
    }

    /// Adds an address that gets a copy the other recipients never see. Call
    /// it again to add more, at most 10. Each is a bare address, with no name.
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.33.0 or later.
    pub fn bcc(mut self, address: impl Into<String>) -> Self {
        self.bcc.push(address.into());
        self
    }

    /// Adds a file to the email. Call it again to add more, at most 10 files
    /// and 40 MB for the whole email after Base64 encoding, which leaves about
    /// 29 MB for the files. The 40 MB counts the bodies too, and the HTML twice
    /// without text, because PostHog derives the text from it. PostHog refuses a file type that mailbox providers
    /// block, such as `.exe`.
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.33.0 or later.
    pub fn attachment(mut self, attachment: EmailAttachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// Adds a header to the email itself, not to the request to PostHog. Call
    /// it again to add more. A name you set twice, with the same
    /// capitalization, keeps the last value. Names that differ only in case,
    /// such as `X-Note` and `x-note`, are two headers, and PostHog refuses the
    /// send with `invalid_header`.
    ///
    /// PostHog takes at most 8 headers: `In-Reply-To`, `References`,
    /// `List-Unsubscribe`, `List-Unsubscribe-Post`, `List-Id` and any `X-`
    /// header, except `X-PostHog-` and `X-SES-` headers. A value is at most 870
    /// ASCII characters with no line breaks. Only an `X-` header takes
    /// non-ASCII text, up to 200 UTF-8 bytes. A header PostHog sets itself,
    /// such as `List-Unsubscribe` on marketing email, keeps PostHog's value.
    /// PostHog checks the headers, not the client, and refuses the send with
    /// `invalid_header`.
    ///
    /// A [`TemplateEmail`] takes no headers. PostHog's test sender refuses a
    /// send with headers with `sandbox_fields_unsupported`.
    ///
    /// Needs `posthog` or `posthog-rs` 1.15.0 or later.
    ///
    /// ```
    /// use posthog::CodeEmail;
    ///
    /// let email = CodeEmail::new("jane@example.com", "order-shipped", "Your order shipped")
    ///     .html("<p>Your order is on its way.</p>")
    ///     .header("X-Entity-Ref-ID", "order-1234");
    /// ```
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into(), Value::String(value.into()));
        self
    }

    /// Adds a tag that PostHog puts on the email's events as `$email_tags`, so
    /// you can break them down by it, such as by `properties.$email_tags.plan`.
    /// Call it again to add more. A name you set twice keeps the last value.
    ///
    /// The `$workflows_email_sent`, delivered, opened, clicked and bounced
    /// events carry the tags. PostHog takes at most 10 tags. A name is 1 to 64
    /// letters, digits, `_` and `-`, and starts with a letter or digit. A value
    /// is 1 to 256 of the same characters. PostHog checks the tags, not the
    /// client, and refuses the send with `invalid_tag`.
    ///
    /// A [`TemplateEmail`] takes no tags. PostHog's test sender refuses a send
    /// with tags with `sandbox_fields_unsupported`.
    ///
    /// Needs `posthog` or `posthog-rs` 1.15.0 or later.
    ///
    /// ```
    /// use posthog::CodeEmail;
    ///
    /// let email = CodeEmail::new("jane@example.com", "order-shipped", "Your order shipped")
    ///     .html("<p>Your order is on its way.</p>")
    ///     .tag("plan", "pro")
    ///     .tag("flow", "order-shipped");
    /// ```
    pub fn tag(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.tags.insert(name.into(), Value::String(value.into()));
        self
    }

    /// Whether the email carries a login link, a reset token or a code.
    /// PostHog keeps a sensitive email's links unchanged, leaves its subject
    /// off engagement events and keeps its content out of logs.
    ///
    /// Without it, the email takes the setting of the saved template whose
    /// key is the email's `template_key`, or is sensitive when no template has
    /// that key.
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.32.0 or later.
    ///
    /// ```
    /// use posthog::CodeEmail;
    ///
    /// // The digest carries no login link, reset token or code, so PostHog
    /// // counts its clicks too.
    /// let email = CodeEmail::new("jane@example.com", "weekly-digest", "Your weekly digest")
    ///     .html(r#"<p><a href="https://example.com/blog">Read this week's posts</a></p>"#)
    ///     .sensitive(false);
    /// ```
    pub fn sensitive(mut self, sensitive: bool) -> Self {
        self.content.sensitive = Some(sensitive);
        self
    }

    /// What PostHog tracks for this email: [`EmailTracking::On`],
    /// [`EmailTracking::Off`], or [`EmailTrackingOptions`] to set each kind on
    /// its own. Takes a `bool` too.
    ///
    /// Without it, PostHog counts opens, captures engagement events, and
    /// rewrites links to count clicks only when the email isn't
    /// [`sensitive`](Self::sensitive).
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.32.0 or later.
    ///
    /// ```
    /// use posthog::{CodeEmail, EmailTrackingOptions};
    ///
    /// // Count the digest's clicks, but capture no engagement events.
    /// let email = CodeEmail::new("jane@example.com", "weekly-digest", "Your weekly digest")
    ///     .html(r#"<p><a href="https://example.com/blog">Read this week's posts</a></p>"#)
    ///     .tracking(EmailTrackingOptions::new().clicks(true).engagement(false));
    /// ```
    pub fn tracking(mut self, tracking: impl Into<EmailTracking>) -> Self {
        self.content.tracking = Some(tracking.into());
        self
    }

    /// Whether PostHog captures the email's engagement events (sent,
    /// delivered, opened, clicked, bounced) as events of the recipient.
    /// Defaults to `true`. A project whose admin turned engagement capture off
    /// captures nothing, whatever the send asks. PostHog refuses a send that
    /// sets both this and [`tracking`](Self::tracking).
    #[deprecated(note = "use `tracking` with `EmailTrackingOptions::engagement` instead")]
    pub fn capture_engagement(mut self, capture: bool) -> Self {
        self.capture_engagement = Some(capture);
        self
    }

    /// Deprecated: email sent from code is transactional only. A send that
    /// sets a category fails before any request with an
    /// [`EmailErrorKind::ValidationError`](crate::EmailErrorKind::ValidationError)
    /// whose code is `invalid_form` and whose field is `category`, and sends
    /// nothing. The SDK never sends the category to PostHog. Send marketing
    /// email through a PostHog workflow, where opt-outs apply.
    #[deprecated(
        note = "Code-sent emails are transactional only; send marketing email through a PostHog workflow."
    )]
    pub fn category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    /// The recipient's distinct ID in your product. The email's events go to
    /// this person. Without it, they go to a person whose distinct ID is the
    /// email address.
    pub fn distinct_id(mut self, distinct_id: impl Into<String>) -> Self {
        self.options.distinct_id = Some(distinct_id.into());
        self
    }

    /// 1 to 255 visible ASCII characters.
    ///
    /// A send with a key that PostHog already accepted queues nothing and
    /// returns the first send's message ID. The same key for another email returns
    /// `idempotency_key_reused`. Without a key, the client makes a UUID that
    /// covers its own retries of this call. Pass a key derived from what the
    /// email is for, such as `password-reset:user_123:<request id>`, to cover
    /// retries outside this call too. PostHog keeps a key for 7 days after it
    /// queues the email, so a retry after that can send the email twice.
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.options.idempotency_key = Some(key.into());
        self
    }

    /// Overrides the client's `email_request_max_retries` for this send. `0`
    /// turns retries off.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.options.max_retries = Some(max_retries);
        self
    }

    /// When to send the email, at most 7 days ahead, in any time zone. A time
    /// that has passed sends the email now.
    ///
    /// PostHog keeps the time to the millisecond, so the client rounds a finer
    /// time up to the next millisecond, and a confirmed time is never early.
    /// A send that PostHog sends at once returns `Queued` when the rounded
    /// time is at most a minute ahead. Every retry sends that same time. Work out a
    /// relative time, such as an hour from now, once, and send the same time
    /// when you send again with the same idempotency key: a new time never
    /// moves the email. A time in another millisecond with that key is
    /// `idempotency_key_reused`, or, when PostHog can't look the key up in
    /// time, an answer with the new time while the email keeps the first
    /// send's time.
    ///
    /// Only PostHog Cloud schedules emails. With any other app host, such as a
    /// self-hosted PostHog, a reverse proxy or a custom domain, the send fails
    /// with `scheduling_requires_cloud` before any request.
    ///
    /// A time read as text needs its offset: parse it with
    /// [`DateTime::parse_from_rfc3339`], which refuses a time without one. A
    /// [`NaiveDateTime`](chrono::NaiveDateTime) has no time zone, so it can't
    /// be passed:
    ///
    /// ```compile_fail
    /// use posthog::CodeEmail;
    ///
    /// let naive = chrono::NaiveDate::from_ymd_opt(2026, 12, 1)
    ///     .unwrap()
    ///     .and_hms_opt(9, 0, 0)
    ///     .unwrap();
    /// CodeEmail::new("jane@example.com", "reminder", "Your reminder").scheduled_at(naive);
    /// ```
    ///
    /// ```
    /// use chrono::{DateTime, Duration, Utc};
    /// use posthog::CodeEmail;
    ///
    /// let in_an_hour = Utc::now() + Duration::hours(1);
    /// let email = CodeEmail::new("jane@example.com", "reminder", "Your reminder")
    ///     .text("Your trial ends tomorrow.")
    ///     .scheduled_at(in_an_hour);
    ///
    /// let at = DateTime::parse_from_rfc3339("2026-12-01T10:00:00+01:00").unwrap();
    /// let email = email.scheduled_at(at);
    /// ```
    pub fn scheduled_at<Tz: TimeZone>(mut self, at: DateTime<Tz>) -> Self {
        self.options.scheduled_at = Some(at.with_timezone(&Utc));
        self
    }
}

/// A file sent with a [`CodeEmail`].
///
/// PostHog can't fetch a file from a path or URL: read the file and pass its
/// bytes. Before the send, the client uploads each file PostHog doesn't have
/// yet straight to PostHog's file store, then sends the email naming each file
/// by its SHA-256. Its `Debug` output never shows the content.
///
/// ```
/// use posthog::{CodeEmail, EmailAttachment};
///
/// # let invoice_pdf: Vec<u8> = Vec::new();
/// # let logo_png: Vec<u8> = Vec::new();
/// let email = CodeEmail::new("jane@example.com", "invoice", "Your invoice")
///     .html(r#"<img src="cid:logo"><p>Your invoice is attached.</p>"#)
///     .attachment(EmailAttachment::new("invoice.pdf", invoice_pdf))
///     .attachment(EmailAttachment::new("logo.png", logo_png).content_id("logo"));
/// ```
#[derive(Clone)]
pub struct EmailAttachment {
    pub(crate) filename: String,
    pub(crate) content: Bytes,
    pub(crate) sha256: String,
    content_type: Option<String>,
    content_id: Option<String>,
}

impl EmailAttachment {
    /// A file from its bytes, with the name the recipient sees, such as
    /// `"invoice.pdf"`. The client hashes the bytes here, once.
    pub fn new(filename: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        let content = Bytes::from(content.into());
        let sha256 = format!("{:x}", Sha256::digest(&content));
        Self {
            filename: filename.into(),
            content,
            sha256,
            content_type: None,
            content_id: None,
        }
    }

    /// The MIME type, such as `"application/pdf"`. Without it, the type
    /// follows from the file name.
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Shows the file inline: the HTML references it as `cid:<content_id>`,
    /// such as `<img src="cid:logo">` for `"logo"`.
    pub fn content_id(mut self, content_id: impl Into<String>) -> Self {
        self.content_id = Some(content_id.into());
        self
    }

    /// The file as the upload request names it.
    pub(crate) fn to_upload_json(&self) -> Value {
        json!({"sha256": self.sha256, "size": self.content.len()})
    }

    /// The file as the send request references it.
    pub(crate) fn to_reference_json(&self) -> Value {
        let mut reference = json!({"sha256": self.sha256, "filename": self.filename});
        if let Some(content_type) = &self.content_type {
            reference["content_type"] = json!(content_type);
        }
        if let Some(content_id) = &self.content_id {
            reference["content_id"] = json!(content_id);
        }
        reference
    }
}

impl fmt::Debug for EmailAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailAttachment")
            .field("filename", &self.filename)
            .field("content", &format_args!("<{} bytes>", self.content.len()))
            .field("sha256", &self.sha256)
            .field("content_type", &self.content_type)
            .field("content_id", &self.content_id)
            .finish()
    }
}

/// What PostHog tracks for a [`CodeEmail`]. A `bool` or an
/// [`EmailTrackingOptions`] converts into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailTracking {
    /// Tracks opens and clicks and captures engagement events. Use it only
    /// when the email's links are safe to send through a redirect.
    On,
    /// Turns off every kind of tracking, including kinds PostHog adds later.
    /// PostHog then can't count the email's opens and clicks, and captures no
    /// engagement events.
    Off,
    /// Sets each kind of tracking on its own.
    Custom(EmailTrackingOptions),
}

impl EmailTracking {
    pub(crate) fn to_json(self) -> Value {
        match self {
            EmailTracking::On => Value::Bool(true),
            EmailTracking::Off => Value::Bool(false),
            EmailTracking::Custom(options) => options.to_json(),
        }
    }
}

impl From<bool> for EmailTracking {
    fn from(track: bool) -> Self {
        if track {
            EmailTracking::On
        } else {
            EmailTracking::Off
        }
    }
}

impl From<EmailTrackingOptions> for EmailTracking {
    fn from(options: EmailTrackingOptions) -> Self {
        EmailTracking::Custom(options)
    }
}

/// Each kind of tracking of a [`CodeEmail`], on or off. A kind you don't set
/// keeps its default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmailTrackingOptions {
    opens: Option<bool>,
    clicks: Option<bool>,
    engagement: Option<bool>,
}

impl EmailTrackingOptions {
    /// Every kind at its default.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether PostHog adds its open pixel to count opens. Defaults to `true`.
    /// With opens off, PostHog counts no clicks, and refuses clicks on.
    pub fn opens(mut self, track: bool) -> Self {
        self.opens = Some(track);
        self
    }

    /// Whether PostHog rewrites the email's links to count clicks. Defaults to
    /// `true` when the email isn't [`sensitive`](CodeEmail::sensitive) and
    /// `false` when it is. Turn it on only when the links are safe to send
    /// through a redirect, so not for a login or password reset link. A link with a
    /// `data-ph-no-track` attribute is never rewritten.
    pub fn clicks(mut self, track: bool) -> Self {
        self.clicks = Some(track);
        self
    }

    /// Whether PostHog captures the email's engagement events, such as opens
    /// and clicks, as events of the recipient. Defaults to `true`.
    pub fn engagement(mut self, capture: bool) -> Self {
        self.engagement = Some(capture);
        self
    }

    fn to_json(self) -> Value {
        let mut object = Map::new();
        for (key, value) in [
            ("opens", self.opens),
            ("clicks", self.clicks),
            ("engagement", self.engagement),
        ] {
            if let Some(value) = value {
                object.insert(key.into(), Value::Bool(value));
            }
        }
        Value::Object(object)
    }
}

/// An email for [`Emails::send`](crate::Emails::send): a template made in
/// PostHog, or content your code rendered.
#[derive(Debug, Clone)]
#[non_exhaustive]
// Boxing `Code` would change the public variant; one email per send makes the size moot.
#[allow(clippy::large_enum_variant)]
pub enum SendEmail {
    /// A template made transactional in PostHog.
    Template(TemplateEmail),
    /// Content your code rendered.
    Code(CodeEmail),
}

impl From<TemplateEmail> for SendEmail {
    fn from(email: TemplateEmail) -> Self {
        SendEmail::Template(email)
    }
}

impl From<CodeEmail> for SendEmail {
    fn from(email: CodeEmail) -> Self {
        SendEmail::Code(email)
    }
}

/// A warning PostHog returned with a queued email.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EmailWarning {
    /// The warning's stable code.
    pub code: String,
    /// What the warning is about, in words.
    pub message: String,
    /// How to fix it, when PostHog said.
    pub fix: Option<String>,
}

/// The accepted email.
///
/// A result means PostHog queued or scheduled the email, not that it was
/// delivered: [`status`](Self::status) says which. Read its delivery status
/// with [`Emails::get`](crate::Emails::get).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendEmailResult {
    /// The accepted email's message ID.
    pub id: String,
    /// True when PostHog had already accepted this idempotency key and
    /// returned the first send's message ID. The status can differ from the
    /// first send's: see [`SendEmailStatus`].
    pub replayed: bool,
    /// Warnings PostHog returned with the email. The client also logs each one.
    pub warnings: Vec<EmailWarning>,
    /// When a scheduled email goes out, as PostHog confirmed it. `None` for an
    /// email that goes out now, also when its scheduled time had passed when
    /// PostHog accepted it.
    pub scheduled_at: Option<DateTime<Utc>>,
}

impl SendEmailResult {
    /// Whether the email goes out now or waits for its
    /// [`scheduled_at`](Self::scheduled_at).
    pub fn status(&self) -> SendEmailStatus {
        if self.scheduled_at.is_some() {
            SendEmailStatus::Scheduled
        } else {
            SendEmailStatus::Queued
        }
    }
}

/// Whether PostHog took the email to go out now or later. A replay with the
/// same idempotency key returns the same message ID, but its status can
/// differ from the first send's, such as `Queued` for a replay around the due
/// time: read [`Emails::get`](crate::Emails::get) for where the email is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SendEmailStatus {
    /// The email goes out now.
    Queued,
    /// The email is due at its [`scheduled_at`](SendEmailResult::scheduled_at),
    /// and PostHog sends it once that time has come.
    Scheduled,
}

/// What happened to an email. Later SDK versions can know statuses that this
/// one passes through as [`Other`](Self::Other).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EmailDeliveryStatus {
    /// The email waits for the time it was scheduled for.
    Scheduled,
    /// The email waits to go out.
    Queued,
    /// PostHog handed the email to the email provider.
    Sent,
    /// The email was not sent, and the status's `reason` says why.
    Failed,
    /// The recipient's mail server accepted the email.
    Delivered,
    /// The recipient's mail provider reported a bounce after delivery.
    Bounced,
    /// The recipient marked the email as spam.
    Complained,
    /// A status this SDK version doesn't know, as PostHog sent it.
    Other(String),
}

impl EmailDeliveryStatus {
    pub(crate) fn parse(status: &str) -> Self {
        match status {
            "scheduled" => EmailDeliveryStatus::Scheduled,
            "queued" => EmailDeliveryStatus::Queued,
            "sent" => EmailDeliveryStatus::Sent,
            "failed" => EmailDeliveryStatus::Failed,
            "delivered" => EmailDeliveryStatus::Delivered,
            "bounced" => EmailDeliveryStatus::Bounced,
            "complained" => EmailDeliveryStatus::Complained,
            other => EmailDeliveryStatus::Other(other.to_string()),
        }
    }

    /// The status as PostHog sends it, such as `"delivered"`.
    pub fn as_str(&self) -> &str {
        match self {
            EmailDeliveryStatus::Scheduled => "scheduled",
            EmailDeliveryStatus::Queued => "queued",
            EmailDeliveryStatus::Sent => "sent",
            EmailDeliveryStatus::Failed => "failed",
            EmailDeliveryStatus::Delivered => "delivered",
            EmailDeliveryStatus::Bounced => "bounced",
            EmailDeliveryStatus::Complained => "complained",
            EmailDeliveryStatus::Other(status) => status,
        }
    }
}

/// The status of an email that [`Emails::send`](crate::Emails::send) accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EmailStatus {
    /// The message ID that `send` returned.
    pub id: String,
    /// What happened to the email.
    pub status: EmailDeliveryStatus,
    /// When PostHog accepted the email.
    pub created_at: DateTime<Utc>,
    /// When the email reached its current status.
    pub status_at: DateTime<Utc>,
    /// Why a failed email was not sent, such as `provider_error` or
    /// `recipient_suppressed`, or the bounce type of a bounced email: `hard`,
    /// `soft` or `unknown`. `None` otherwise.
    pub reason: Option<String>,
}

/// One recipient of [`Emails::batch`](crate::Emails::batch). Each gets their
/// own email.
///
/// ```
/// use posthog::BatchRecipient;
/// use serde_json::json;
///
/// let recipient = BatchRecipient::new("ada@example.com")
///     .distinct_id("user_123")
///     .idempotency_key("launch:user_123")
///     .template_data(json!({ "name": "Ada" }));
/// ```
#[derive(Debug, Clone)]
pub struct BatchRecipient {
    pub(crate) to: String,
    pub(crate) distinct_id: Option<String>,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) template_data: Option<Value>,
}

impl BatchRecipient {
    /// A recipient by their email address.
    pub fn new(to: impl Into<String>) -> Self {
        Self {
            to: to.into(),
            distinct_id: None,
            idempotency_key: None,
            template_data: None,
        }
    }

    /// The recipient's distinct ID in your product. The email's events go to
    /// this person. Without it, they go to a person whose distinct ID is the
    /// email address.
    pub fn distinct_id(mut self, distinct_id: impl Into<String>) -> Self {
        self.distinct_id = Some(distinct_id.into());
        self
    }

    /// 1 to 255 visible ASCII characters, a different one for each recipient
    /// of the batch.
    ///
    /// Without it, the client makes a UUID that covers its own retries but not
    /// a second call, so pass keys you store when a batch may be cut off and
    /// run again: a rerun within 24 hours of the first run replays the emails
    /// that went out
    /// instead of sending them twice. A single send and a batch recipient with
    /// the same key and the same email replay each other. Never reuse a key
    /// for another email. The client never reads an email by its key: send an
    /// [`Unconfirmed`](BatchEmailStatus::Unconfirmed) recipient again with the
    /// same key within 24 hours of the first request that used it, so the
    /// email goes out once.
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Only in a [`TemplateBatch`]: values for this recipient, as a JSON
    /// object, merged over the batch's
    /// [`template_data`](TemplateBatch::template_data). A top-level key set
    /// here replaces the same key there.
    pub fn template_data(mut self, data: Value) -> Self {
        self.template_data = Some(data);
        self
    }
}

/// A batch of an email template made transactional in PostHog, sent by the
/// template's ID to each recipient.
///
/// ```
/// use posthog::{BatchRecipient, TemplateBatch};
/// use serde_json::json;
///
/// let batch = TemplateBatch::new(
///     "0190f6d2-7c1e-7b3a-9f5e-1c2d3e4f5a6b",
///     vec![
///         BatchRecipient::new("ada@example.com").template_data(json!({ "name": "Ada" })),
///         BatchRecipient::new("alan@example.com").template_data(json!({ "name": "Alan" })),
///     ],
/// )
/// .template_data(json!({ "plan": "pro" }));
/// ```
#[derive(Debug, Clone)]
pub struct TemplateBatch {
    pub(crate) template_id: String,
    pub(crate) template_data: Option<Value>,
    pub(crate) recipients: Vec<BatchRecipient>,
    pub(crate) max_retries: Option<u32>,
}

impl TemplateBatch {
    /// The template with this UUID, sent to 1 to 100 recipients in one
    /// request.
    pub fn new(
        template_id: impl Into<String>,
        recipients: impl IntoIterator<Item = BatchRecipient>,
    ) -> Self {
        Self {
            template_id: template_id.into(),
            template_data: None,
            recipients: recipients.into_iter().collect(),
            max_retries: None,
        }
    }

    /// Values for the template's `{{ variables.* }}` placeholders, as a JSON
    /// object, shared by every recipient. Sent as `message_data`.
    pub fn template_data(mut self, data: Value) -> Self {
        self.template_data = Some(data);
        self
    }

    /// Overrides the client's `email_request_max_retries` for the batch's
    /// request. `0` turns retries off.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }
}

/// A batch of email content your code rendered, the same for every
/// recipient.
///
/// It takes what a [`CodeEmail`] takes but `cc`, `bcc`, attachments and
/// `scheduled_at`. A recipient can't carry `template_data`: send personalized
/// content with a [`TemplateBatch`], or with [`Emails::send`](crate::Emails::send).
///
/// ```
/// use posthog::{BatchRecipient, CodeBatch};
///
/// # let rendered_html = String::new();
/// let batch = CodeBatch::new(
///     "launch-news",
///     "We launched",
///     vec![
///         BatchRecipient::new("ada@example.com"),
///         BatchRecipient::new("alan@example.com"),
///     ],
/// )
/// .html(rendered_html)
/// .from("Acme <news@example.com>");
/// ```
#[derive(Debug, Clone)]
pub struct CodeBatch {
    pub(crate) content: CodeContent,
    pub(crate) recipients: Vec<BatchRecipient>,
    pub(crate) max_retries: Option<u32>,
}

impl CodeBatch {
    /// The same content, with a subject, for 1 to 100 recipients in one
    /// request.
    ///
    /// `template_key` names the email, as in [`CodeEmail::new`].
    pub fn new(
        template_key: impl Into<String>,
        subject: impl Into<String>,
        recipients: impl IntoIterator<Item = BatchRecipient>,
    ) -> Self {
        Self {
            content: CodeContent::new(template_key.into(), subject.into()),
            recipients: recipients.into_iter().collect(),
            max_retries: None,
        }
    }

    /// The HTML body.
    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.content.html = Some(html.into());
        self
    }

    /// The plain-text body.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.content.text = Some(text.into());
        self
    }

    /// A verified sender. See [`CodeEmail::from`].
    pub fn from(mut self, from: impl Into<String>) -> Self {
        self.content.from = Some(from.into());
        self
    }

    /// Adds a reply-to address. Call it again to add more.
    pub fn reply_to(mut self, address: impl Into<String>) -> Self {
        self.content.reply_to.push(address.into());
        self
    }

    /// Whether the email carries a login link, a reset token or a code. See
    /// [`CodeEmail::sensitive`].
    pub fn sensitive(mut self, sensitive: bool) -> Self {
        self.content.sensitive = Some(sensitive);
        self
    }

    /// What PostHog tracks for the emails. See [`CodeEmail::tracking`].
    pub fn tracking(mut self, tracking: impl Into<EmailTracking>) -> Self {
        self.content.tracking = Some(tracking.into());
        self
    }

    /// Overrides the client's `email_request_max_retries` for the batch's
    /// request. `0` turns retries off.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }
}

/// A batch for [`Emails::batch`](crate::Emails::batch): a template made in
/// PostHog, or content your code rendered.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SendBatch {
    /// A template made transactional in PostHog.
    Template(TemplateBatch),
    /// Content your code rendered.
    Code(CodeBatch),
}

impl From<TemplateBatch> for SendBatch {
    fn from(batch: TemplateBatch) -> Self {
        SendBatch::Template(batch)
    }
}

impl From<CodeBatch> for SendBatch {
    fn from(batch: CodeBatch) -> Self {
        SendBatch::Code(batch)
    }
}

/// What happened to one recipient of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BatchEmailStatus {
    /// PostHog accepted the email. Read whether it went out with
    /// [`Emails::get`](crate::Emails::get).
    Queued,
    /// PostHog didn't queue the email, and the result's `error` says why, such
    /// as a suppressed address.
    Failed,
    /// The client can't tell whether PostHog queued the email, such as after a
    /// lost answer. It may still go out. Send it again with the same
    /// idempotency key within 24 hours of the first request that used it, so
    /// it goes out once.
    Unconfirmed,
}

impl BatchEmailStatus {
    /// The status as every PostHog SDK spells it, such as `"unconfirmed"`.
    pub fn as_str(self) -> &'static str {
        match self {
            BatchEmailStatus::Queued => "queued",
            BatchEmailStatus::Failed => "failed",
            BatchEmailStatus::Unconfirmed => "unconfirmed",
        }
    }
}

impl fmt::Display for BatchEmailStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What happened to one recipient of [`Emails::batch`](crate::Emails::batch).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BatchEmailResult {
    /// The recipient's position in the batch's recipients.
    pub index: usize,
    /// The recipient's email address.
    pub to: String,
    /// The recipient's idempotency key, given or made by the client. Send an
    /// [`Unconfirmed`](BatchEmailStatus::Unconfirmed) email again with it
    /// within 24 hours of the first request that used it, so it goes out
    /// once: the client doesn't read the email
    /// by its key, so the result never learns more after the batch returns.
    pub idempotency_key: String,
    /// What happened to the email.
    pub status: BatchEmailStatus,
    /// The email's message ID, when PostHog named it. Read its status with
    /// [`Emails::get`](crate::Emails::get).
    pub message_id: Option<String>,
    /// True when PostHog reports the email as a replay of an earlier send
    /// with the same key. PostHog can answer false for a replay that arrives
    /// just after the first send: the same message ID as the first send's is
    /// what shows no second email went out.
    pub replayed: bool,
    /// Why the email is not [`Queued`](BatchEmailStatus::Queued). For an
    /// [`Unconfirmed`](BatchEmailStatus::Unconfirmed) email, the code is
    /// `delivery_unavailable`, `idempotency_key_in_flight` or `api_error`, and
    /// its [`fix`](crate::EmailError::fix) says to send the email again with
    /// the same key.
    pub error: Option<EmailError>,
    /// For an [`Unconfirmed`](BatchEmailStatus::Unconfirmed) email, what a
    /// later retry in the same call answered, which describes only that retry.
    pub later_error: Option<EmailError>,
}

/// The answer to [`Emails::batch`](crate::Emails::batch).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SendBatchResult {
    /// One result per recipient, in the order of the batch's recipients.
    pub results: Vec<BatchEmailResult>,
    /// Warnings PostHog returned about the batch, each once. The client also
    /// logs each one.
    pub warnings: Vec<EmailWarning>,
}
