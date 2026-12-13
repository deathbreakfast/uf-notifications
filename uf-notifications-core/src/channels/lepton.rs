//! Email and text channels over Lepton's delivery services
//! (`lepton-channels` feature).
//!
//! Hosts that already build a `lepton_smtp::EmailDeliveryService` and a
//! `lepton_sms::SmsDeliveryService` for sign-in mail and codes wrap the same
//! services here instead of writing their own [`NotificationChannel`]s.
//!
//! ```rust,no_run
//! # fn demo(
//! #     mail: std::sync::Arc<dyn lepton_smtp::EmailDeliveryService>,
//! #     sms: std::sync::Arc<dyn lepton_sms::SmsDeliveryService>,
//! #     key: Vec<u8>,
//! # ) {
//! use std::sync::Arc;
//! use uf_notifications_core::channels::lepton::{LeptonEmailChannel, LeptonTextChannel};
//! use uf_notifications_core::NotificationChannels;
//!
//! let channels = NotificationChannels::new()
//!     .with(Arc::new(
//!         LeptonEmailChannel::new(mail).with_base_url("https://example.com"),
//!     ))
//!     .with(Arc::new(LeptonTextChannel::new(sms)))
//!     .with_verification_key(key);
//! let builder = NotificationChannels::install(valence::Valence::builder(), channels);
//! # let _ = builder;
//! # }
//! ```
//!
//! The text channel puts the whole message in the SMS body, so give it a
//! Messages-style service. A Twilio Verify service sends its own template and
//! can't carry notifications.

use std::sync::Arc;

use lepton_sms::{SmsDeliveryError, SmsDeliveryService, SmsEnvelope};
use lepton_smtp::{EmailDeliveryError, EmailDeliveryService, EmailEnvelope};

use super::{ChannelError, ChannelKind, Contact, NotificationChannel, OutgoingNotification};

/// Sends notification email through a Lepton [`EmailDeliveryService`].
pub struct LeptonEmailChannel {
    service: Arc<dyn EmailDeliveryService>,
    base_url: Option<String>,
}

impl LeptonEmailChannel {
    /// Wrap `service`. Links stay relative until
    /// [`with_base_url`](Self::with_base_url) is set.
    pub fn new(service: Arc<dyn EmailDeliveryService>) -> Self {
        Self {
            service,
            base_url: None,
        }
    }

    /// Prefix each notification's path with `base_url`, for example
    /// `https://example.com`, so the link in the email opens the app.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into().trim_end_matches('/').to_string());
        self
    }

    fn link(&self, msg: &OutgoingNotification) -> Option<String> {
        let path = msg.url.as_deref()?;
        Some(match &self.base_url {
            Some(base) => format!("{base}{path}"),
            None => path.to_string(),
        })
    }

    fn envelope(&self, to: &str, msg: &OutgoingNotification) -> EmailEnvelope {
        let link = self.link(msg);
        let mut text_body = msg.message.clone();
        let mut html_body = format!("<p>{}</p>", escape_html(&msg.message));
        if let Some(link) = &link {
            text_body.push_str("\n\n");
            text_body.push_str(link);
            let link = escape_html(link);
            html_body.push_str("<p><a href=\"");
            html_body.push_str(&link);
            html_body.push_str("\">");
            html_body.push_str(&link);
            html_body.push_str("</a></p>");
        }
        EmailEnvelope {
            to: to.to_string(),
            subject: msg.title.clone(),
            text_body,
            html_body,
        }
    }
}

#[async_trait::async_trait]
impl NotificationChannel for LeptonEmailChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Email
    }

    async fn deliver(&self, to: &Contact, msg: &OutgoingNotification) -> Result<(), ChannelError> {
        let Contact::Email(address) = to else {
            return Err(ChannelError("email channel needs an email address".into()));
        };
        self.service
            .send(&self.envelope(address, msg))
            .await
            .map(|_| ())
            .map_err(|err| ChannelError(email_error(&err).into()))
    }
}

/// Sends notification texts through a Lepton [`SmsDeliveryService`].
pub struct LeptonTextChannel {
    service: Arc<dyn SmsDeliveryService>,
}

impl LeptonTextChannel {
    /// Wrap `service`.
    pub fn new(service: Arc<dyn SmsDeliveryService>) -> Self {
        Self { service }
    }
}

#[async_trait::async_trait]
impl NotificationChannel for LeptonTextChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Text
    }

    async fn deliver(&self, to: &Contact, msg: &OutgoingNotification) -> Result<(), ChannelError> {
        let Contact::Phone(number) = to else {
            return Err(ChannelError("text channel needs a phone number".into()));
        };
        let body = if msg.title.is_empty() || msg.message.starts_with(&msg.title) {
            msg.message.clone()
        } else {
            format!("{}\n{}", msg.title, msg.message)
        };
        self.service
            .send(&SmsEnvelope {
                to_e164: number.clone(),
                body,
                otp_code: None,
            })
            .await
            .map(|_| ())
            .map_err(|err| ChannelError(sms_error(&err).into()))
    }
}

// Provider error text can echo the recipient, and `ChannelError` is stored on
// the notification row, so keep only the error class.
fn email_error(err: &EmailDeliveryError) -> &'static str {
    match err {
        EmailDeliveryError::ConfigError(_) => "email provider misconfigured",
        EmailDeliveryError::TransportError(_) => "email transport failed",
        EmailDeliveryError::ProviderRejected(_) => "email provider rejected the message",
        EmailDeliveryError::Transient(_) => "email provider temporarily unavailable",
    }
}

fn sms_error(err: &SmsDeliveryError) -> &'static str {
    match err {
        SmsDeliveryError::ConfigError(_) => "text provider misconfigured",
        SmsDeliveryError::TransportError(_) => "text transport failed",
        SmsDeliveryError::Rejected(_) => "text provider rejected the message",
        SmsDeliveryError::Transient(_) => "text provider temporarily unavailable",
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use lepton_sms::SmsDeliveryReceipt;
    use lepton_smtp::{DeliveryReceipt, EmailDriver};

    use super::*;

    #[derive(Default)]
    struct Mail {
        sent: Mutex<Vec<EmailEnvelope>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl EmailDeliveryService for Mail {
        fn driver(&self) -> EmailDriver {
            EmailDriver::Smtp
        }
        async fn send(
            &self,
            envelope: &EmailEnvelope,
        ) -> Result<DeliveryReceipt, EmailDeliveryError> {
            if self.fail {
                return Err(EmailDeliveryError::ProviderRejected(format!(
                    "550 no such mailbox {}",
                    envelope.to
                )));
            }
            self.sent.lock().unwrap().push(envelope.clone());
            Ok(DeliveryReceipt {
                provider: "test".into(),
                message_id: None,
            })
        }
    }

    #[derive(Default)]
    struct Sms {
        sent: Mutex<Vec<SmsEnvelope>>,
    }

    #[async_trait::async_trait]
    impl SmsDeliveryService for Sms {
        fn driver_name(&self) -> &'static str {
            "test"
        }
        async fn send(
            &self,
            envelope: &SmsEnvelope,
        ) -> Result<SmsDeliveryReceipt, SmsDeliveryError> {
            self.sent.lock().unwrap().push(envelope.clone());
            Ok(SmsDeliveryReceipt {
                provider: "test".into(),
                message_id: None,
            })
        }
    }

    fn msg() -> OutgoingNotification {
        OutgoingNotification {
            title: "Assigned".into(),
            message: "Fix <the> build".into(),
            url: Some("/tasks/1".into()),
            kind_id: "t.assigned".into(),
            notification_id: Some("n1".into()),
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    #[test]
    fn email_uses_absolute_link_and_escapes_html() {
        let mail = Arc::new(Mail::default());
        let channel = LeptonEmailChannel::new(mail.clone()).with_base_url("https://x.test/");
        rt().block_on(channel.deliver(&Contact::Email("a@x.test".into()), &msg()))
            .unwrap();
        let sent = mail.sent.lock().unwrap();
        assert_eq!(sent[0].to, "a@x.test");
        assert_eq!(sent[0].subject, "Assigned");
        assert!(sent[0].text_body.ends_with("https://x.test/tasks/1"));
        assert!(sent[0].html_body.contains("Fix &lt;the&gt; build"));
        assert!(sent[0]
            .html_body
            .contains("href=\"https://x.test/tasks/1\""));
    }

    #[test]
    fn email_error_keeps_no_address() {
        let mail = Arc::new(Mail {
            fail: true,
            ..Mail::default()
        });
        let err = rt()
            .block_on(
                LeptonEmailChannel::new(mail).deliver(&Contact::Email("a@x.test".into()), &msg()),
            )
            .unwrap_err();
        assert_eq!(err.0, "email provider rejected the message");
    }

    #[test]
    fn text_sends_title_and_message_to_the_number() {
        let sms = Arc::new(Sms::default());
        let channel = LeptonTextChannel::new(sms.clone());
        rt().block_on(channel.deliver(&Contact::Phone("+15551234567".into()), &msg()))
            .unwrap();
        let sent = sms.sent.lock().unwrap();
        assert_eq!(sent[0].to_e164, "+15551234567");
        assert_eq!(sent[0].body, "Assigned\nFix <the> build");
        assert!(rt()
            .block_on(channel.deliver(&Contact::Email("a@x.test".into()), &msg()))
            .is_err());
    }
}
